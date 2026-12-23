//! Dictionaries on both sides of a join.
//!
//! A small build side that many probe rows match comes out as dictionary vectors, so that operators
//! above the join work on every build row once (DuckDB's `BuildDictionaryArrays` and
//! `EmitDictVectors`). A dictionary or constant probe key is looked up once per entry
//! (`TryProbeDictionary` and `TryProbeConstant`).

use super::{
    Arc, ChunkIterator, DataChunk, Error, JoinHashTable, JoinType, LogicalType, PhysicalType, PinProperties,
    ProbeState, Result, RowPtr, ScanStructure, Vector, VectorKind, load_pointer,
};
use roastedduck_types::{DictionaryInfo, SelectionVector};

/// The fewest estimated probe rows that pay for the dictionaries (`MIN_PROBE_ROWS`).
const MIN_PROBE_ROWS: u64 = 262_144;
/// The fewest estimated probe rows per build row (`PROBE_BUILD_RATIO`).
const PROBE_BUILD_RATIO: u64 = 100;
/// The largest dictionaries, without their strings, which stay in the table
/// (`MAX_BUILD_PAYLOAD_BYTES`).
const MAX_BUILD_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;
/// Dictionaries of this many entries and more are probed row by row
/// (`MAX_DICTIONARY_SIZE_THRESHOLD`).
const MAX_PROBE_DICTIONARY_SIZE: usize = 20_000;

/// The build rows as dictionaries, one per output column. The number of a row, its entry in all of
/// them, replaces the pointer to the next row of its chain in the table.
#[derive(Debug)]
pub(super) struct OutputDictionaries {
    columns: Vec<(Arc<Vector>, Arc<DictionaryInfo>)>,
    /// The next row of the chain by row number; empty if every key has one row (`aux_next_ptrs`).
    next: Vec<RowPtr>,
}

impl OutputDictionaries {
    /// The next row in the chain of row `number`, null at its end.
    pub(super) fn next(&self, number: u32) -> RowPtr {
        self.next.get(number as usize).copied().unwrap_or(RowPtr::NULL)
    }
}

/// Reads the number of a build row that has output dictionaries.
///
/// # Safety
/// `row + offset` must be the pointer slot of a row whose table has output dictionaries.
#[inline]
pub(super) unsafe fn load_row_number(row: RowPtr, offset: usize) -> u32 {
    // SAFETY: guaranteed by the caller.
    unsafe { row.as_ptr().add(offset).cast::<u32>().read_unaligned() }
}

/// Writes the number of a build row into its pointer slot.
///
/// # Safety
/// `row + offset` must be the pointer slot of a pinned row that nothing reads concurrently.
unsafe fn store_row_number(number: u32, row: RowPtr, offset: usize) {
    // SAFETY: guaranteed by the caller.
    unsafe { row.as_ptr().add(offset).cast::<u32>().write_unaligned(number) };
}

impl JoinHashTable {
    /// Makes the output dictionaries if `probe_rows`, the estimated size of the probe side, are
    /// enough to pay for them (`CanUseDictionaryEmission`). `output_types` are the types of the
    /// build side's output columns. The table must be complete and stay in memory.
    pub(crate) fn prepare_output_dictionaries(
        &mut self,
        output_types: &[LogicalType],
        probe_rows: u64,
    ) -> Result<()> {
        let count = self.count();
        let nested = |ty: &LogicalType| {
            matches!(
                ty.physical_type(),
                PhysicalType::Struct | PhysicalType::List | PhysicalType::Array
            )
        };
        let row_bytes: usize = output_types.iter().map(|ty| ty.physical_type().size()).sum();
        if count == 0
            || output_types.is_empty()
            // SINGLE joins have NULL in place of a match, which a dictionary cannot express;
            // the others do not return build rows while they probe.
            || !matches!(
                self.join_type,
                JoinType::Inner | JoinType::Left | JoinType::Right | JoinType::Outer
            )
            || probe_rows < MIN_PROBE_ROWS
            || probe_rows / PROBE_BUILD_RATIO < count as u64
            || output_types.iter().any(nested)
            || count.saturating_mul(row_bytes) > MAX_BUILD_PAYLOAD_BYTES
        {
            return Ok(());
        }
        let mut rows = Vec::with_capacity(count);
        let mut iterator =
            ChunkIterator::new(&self.data_collection, PinProperties::KeepEverythingPinned, false)?;
        loop {
            rows.extend_from_slice(&iterator.row_locations()[..iterator.current_chunk_count()]);
            if !iterator.next_chunk()? {
                break;
            }
        }
        drop(iterator);
        if rows.len() != count {
            return Err(Error::internal("the hash table has another number of rows"));
        }
        let entries: Vec<u32> = (0..count as u32).collect();
        let mut columns = Vec::with_capacity(output_types.len());
        for (index, ty) in output_types.iter().enumerate() {
            let mut vector = Vector::flat(ty.clone(), count);
            // SAFETY: the rows were just scanned from this table, whose blocks stay pinned.
            unsafe { self.gather_output_column(&rows, count, index, &mut vector, &entries)? };
            columns.push((Arc::new(vector), Arc::new(DictionaryInfo::new(count))));
        }
        let mut next = Vec::new();
        if self.chains_longer_than_one {
            next.reserve_exact(count);
            // SAFETY: finalizing gave every pinned row a next pointer.
            next.extend(
                rows.iter()
                    .map(|&row| unsafe { load_pointer(row, self.pointer_offset) }),
            );
        }
        for (&row, number) in rows.iter().zip(entries) {
            // SAFETY: the rows are pinned, and `&mut self` excludes probes.
            unsafe { store_row_number(number, row, self.pointer_offset) };
        }
        // The row that ends chains has no successor.
        let dead_end = RowPtr::from_ptr(self.dead_end.as_mut_ptr().cast::<u8>());
        // SAFETY: the dead end is as wide as a row of the table.
        unsafe { store_row_number(count as u32, dead_end, self.pointer_offset) };
        self.output_dictionaries = Some(OutputDictionaries { columns, next });
        Ok(())
    }

    /// The build output columns of `count` of `rows`, those `scan_sel` selects, as dictionary
    /// vectors; `None` if the table has no output dictionaries.
    ///
    /// # Safety
    /// The selected rows must be pinned rows of this table.
    pub(super) unsafe fn dictionary_output(
        &self,
        rows: &[RowPtr],
        scan_sel: Option<&[u32]>,
        count: usize,
    ) -> Option<impl Iterator<Item = Vector>> {
        let dictionaries = self.output_dictionaries.as_ref()?;
        // SAFETY: forwarded from the caller.
        let number = |row: RowPtr| unsafe { load_row_number(row, self.pointer_offset) };
        let numbers: Vec<u32> = match scan_sel {
            Some(sel) => sel[..count]
                .iter()
                .map(|&row| number(rows[row as usize]))
                .collect(),
            None => rows[..count].iter().map(|&row| number(row)).collect(),
        };
        let sel = SelectionVector::new(numbers);
        Some(dictionaries.columns.iter().map(move |(entries, info)| {
            Vector::storage_dictionary(Arc::clone(entries), sel.clone(), Arc::clone(info))
        }))
    }

    /// Finds the rows for a dictionary or constant key by looking up each of its values once.
    /// Returns whether it did; if not, nothing changed.
    pub(super) fn probe_distinct_keys(
        &self,
        scan: &mut ScanStructure,
        keys: &DataChunk,
        state: &mut ProbeState,
    ) -> Result<bool> {
        if self.condition_types.len() != 1 || keys.len() <= 1 {
            return Ok(false);
        }
        let key = keys.column(0);
        if key.logical_type().physical_type() == PhysicalType::Struct {
            return Ok(false);
        }
        if key.kind() == VectorKind::Constant {
            let mut found = state.distinct.take().unwrap_or_default();
            let single = DataChunk::new(vec![key.clone()], 1);
            let result = self.probe_rows(&mut found.scan, &single, state, None);
            let row = (found.scan.count > 0).then(|| found.scan.pointers[0]);
            state.distinct = Some(found);
            result?;
            self.scan_found_rows(scan, keys, |_| row.unwrap_or(RowPtr::NULL));
            return Ok(true);
        }
        let Some((entries, sel, info)) = key.storage_dictionary_parts() else {
            return Ok(false);
        };
        if info.size() == 0 || info.size() >= MAX_PROBE_DICTIONARY_SIZE {
            return Ok(false);
        }
        let mut found = state.distinct.take().unwrap_or_default();
        let result = found.resolve(self, entries, sel, info, keys.len(), state);
        if result.is_ok() {
            self.scan_found_rows(scan, keys, |row| found.rows[sel.get(row)]);
        }
        state.distinct = Some(found);
        result.map(|()| true)
    }

    /// Sets up `scan` for `keys` whose build rows are known: `found` gives that of a probe row,
    /// null if there is none.
    fn scan_found_rows(&self, scan: &mut ScanStructure, keys: &DataChunk, found: impl Fn(usize) -> RowPtr) {
        let candidates = self.initialize_scan_structure(scan, keys);
        let count = scan.count;
        if scan.pointers.len() < keys.len() {
            scan.pointers.resize(keys.len(), RowPtr::NULL);
        }
        scan.sel_vector.clear();
        for i in 0..count {
            let row = candidates.as_ref().map_or(i, |sel| sel[i] as usize);
            let pointer = found(row);
            if !pointer.is_null() {
                scan.pointers[row] = pointer;
                scan.sel_vector.push(row as u32);
            }
        }
        scan.count = scan.sel_vector.len();
    }
}

/// What the entries of the last probe dictionary were found to match (`ProbeDictionaryState`).
#[derive(Debug, Default)]
pub(super) struct DistinctKeys {
    dictionary: Option<Arc<DictionaryInfo>>,
    /// The first build row of each entry, null if there is none.
    rows: Vec<RowPtr>,
    /// Whether an entry was looked up.
    known: Vec<bool>,
    known_count: usize,
    /// For the lookups of the entries themselves.
    scan: ScanStructure,
}

impl DistinctKeys {
    /// Looks up the entries that the `count` rows of `sel` use and that are not known yet.
    fn resolve(
        &mut self,
        table: &JoinHashTable,
        entries: &Arc<Vector>,
        sel: &SelectionVector,
        info: &Arc<DictionaryInfo>,
        count: usize,
        state: &mut ProbeState,
    ) -> Result<()> {
        if !self
            .dictionary
            .as_ref()
            .is_some_and(|known| Arc::ptr_eq(known, info))
        {
            // Unknown until every lookup of this chunk succeeded.
            self.dictionary = None;
            self.rows.clear();
            self.rows.resize(info.size(), RowPtr::NULL);
            self.known.clear();
            self.known.resize(info.size(), false);
            self.known_count = 0;
        }
        if self.known_count == info.size() {
            return Ok(());
        }
        let mut new = Vec::new();
        for &entry in &sel.as_slice()[..count] {
            if !std::mem::replace(&mut self.known[entry as usize], true) {
                new.push(entry);
            }
        }
        if !new.is_empty() {
            self.known_count += new.len();
            let new = SelectionVector::new(new);
            let values = DataChunk::new(vec![entries.slice(&new)], new.len());
            self.dictionary = None;
            table.probe_rows(&mut self.scan, &values, state, None)?;
            for &position in &self.scan.sel_vector[..self.scan.count] {
                self.rows[new.get(position as usize)] = self.scan.pointers[position as usize];
            }
        }
        self.dictionary = Some(Arc::clone(info));
        Ok(())
    }
}
