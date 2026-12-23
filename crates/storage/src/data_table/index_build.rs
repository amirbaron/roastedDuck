//! Filling a new ART with the rows of a table: `CREATE INDEX`'s scan, sort and sink
//! (DuckDB's `PhysicalCreateIndex` over a `PhysicalOrder`).
//!
//! Every thread scans row groups and sorts the keys of each. The sorted runs are merged, and
//! the tree is built from the result. Keys are only collected up to a share of the memory
//! limit: the rest of the table follows in further batches, whose sorted keys are inserted
//! one by one.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use roastedduck_buffer::{BufferManager, MemoryReservation, MemoryTag};
use roastedduck_common::{ByteString, Error, ErrorKind, Result, STANDARD_VECTOR_SIZE, byte_format};
use roastedduck_types::{DataChunk, LogicalType, Vector};

use super::{DataTable, constraint_error, has_null};
use crate::index::art::builder::{KeyBytes, KeyRow, LongKey, ShortKey, SortedRows};
use crate::index::art::{ArtKeys, ConflictType};
use crate::index::{Art, BuildOptions, IndexKeyExpressions, Workers};
use crate::table::{
    CollectionScanState, ParallelCollectionScanState, RowGroupCollection, ScanFilterInfo, StorageIndex,
    TableScanType,
};
use crate::transaction::{Transaction, TransactionData};

/// The rows that one thread merges at a time.
const MERGE_ROWS: usize = 1 << 17;
/// The rows of a run for every range of the merge that are compared to choose the ranges.
const SAMPLES_PER_RANGE: usize = 8;

/// The scan of the rows an index is built from.
#[derive(Debug)]
struct IndexScan {
    row_groups: Arc<RowGroupCollection>,
    position: ParallelCollectionScanState,
    snapshot: TransactionData,
    /// The scanned columns, sorted, and the row id.
    column_ids: Vec<StorageIndex>,
    types: Vec<LogicalType>,
    /// The table columns that the scanned ones are.
    columns: Vec<usize>,
    table_types: Vec<LogicalType>,
    key_columns: Vec<usize>,
    expressions: IndexKeyExpressions,
    legacy_geometry: bool,
    /// The index that must not have NULL keys.
    not_null: Option<ByteString>,
    buffer_manager: BufferManager,
}

impl IndexScan {
    /// The keys of `chunk`, the scanned columns of some rows.
    fn keys(&self, chunk: &DataChunk, expressions: &IndexKeyExpressions) -> Result<ArtKeys> {
        let column = |column: &usize| {
            let position = self.columns.iter().position(|scanned| scanned == column);
            position
                .and_then(|position| chunk.columns().get(position))
                .cloned()
        };
        let keys = match expressions {
            IndexKeyExpressions::Columns(_) => {
                let columns: Option<Vec<Vector>> = self.key_columns.iter().map(column).collect();
                let columns = columns.ok_or_else(|| Error::internal("index column missing from the scan"))?;
                DataChunk::new(columns, chunk.len())
            }
            IndexKeyExpressions::Custom(executor) => {
                let columns = self.table_types.iter().enumerate();
                let columns = columns
                    .map(|(i, ty)| column(&i).unwrap_or_else(|| Vector::constant_null(ty.clone())))
                    .collect();
                executor.execute(&DataChunk::new(columns, chunk.len()))?
            }
        };
        Art::keys_of(&keys, self.legacy_geometry)
    }

    /// Charges `size` bytes for keys; the second value is false if that exceeds the limit.
    fn reserve(&self, size: u64) -> (MemoryReservation, bool) {
        match self.buffer_manager.reserve_tagged(MemoryTag::OrderBy, size) {
            Ok(reservation) => (reservation, true),
            Err(_) => {
                let mut reservation = self.buffer_manager.track_memory(MemoryTag::OrderBy);
                reservation.resize(size);
                (reservation, false)
            }
        }
    }

    /// Reads and sorts the keys of row groups until the table or the batch ends.
    fn collect<R: KeyRow>(&self, batch: &Batch, options: &BuildOptions) -> Result<Vec<Run<R>>> {
        let expressions = self.expressions.for_thread();
        let mut chunk = DataChunk::with_types(&self.types, STANDARD_VECTOR_SIZE);
        let row_id_column = self.columns.len();
        let mut runs = Vec::new();
        while !batch.is_full.load(Ordering::Relaxed) {
            let mut state = CollectionScanState::default();
            let mut filters = ScanFilterInfo::default();
            if !self.row_groups.next_parallel_scan(
                &self.position,
                &mut state,
                &self.column_ids,
                &mut filters,
            )? {
                batch.is_last.store(true, Ordering::Relaxed);
                break;
            }
            let count = state
                .row_group
                .as_ref()
                .map_or(0, |(_, group)| group.node.count());
            let mut rows: Vec<R> = Vec::with_capacity(usize::try_from(count).unwrap_or(0));
            let mut bytes = Vec::new();
            while self.row_groups.scan_all(
                TableScanType::OmitPermanentlyDeleted,
                self.snapshot,
                &mut state,
                &self.column_ids,
                &mut filters,
                &mut chunk,
            )? {
                options.check_interrupt()?;
                if let Some(name) = &self.not_null
                    && chunk.columns()[..row_id_column]
                        .iter()
                        .any(|column| has_null(column, chunk.len()))
                {
                    return Err(constraint_error(byte_format!(
                        "NOT NULL constraint failed: {}",
                        name
                    )));
                }
                let row_ids = chunk.column(row_id_column).flattened(chunk.len());
                let keys = self.keys(&chunk, &expressions)?;
                for (key, &row_id) in keys.iter().zip(row_ids.values::<i64>()) {
                    if let Some(key) = key {
                        rows.push(R::new(key, row_id, &mut bytes)?);
                    }
                }
            }
            runs.push(self.finish_run(batch, rows, bytes));
        }
        Ok(runs)
    }

    fn finish_run<R: KeyRow>(&self, batch: &Batch, mut rows: Vec<R>, bytes: Vec<u8>) -> Run<R> {
        let position = batch.runs.fetch_add(1, Ordering::Relaxed);
        let mut keys = KeyBytes {
            short_size: batch.short_size,
            runs: vec![bytes],
        };
        rows.sort_unstable_by(|a, b| a.compare(b, &keys));
        for row in &mut rows {
            row.set_run(position);
        }
        let bytes = keys.runs.pop().unwrap_or_default();
        let bytes_memory = self.reserve(bytes.capacity() as u64);
        let rows_memory = self.reserve((rows.capacity() * size_of::<R>()) as u64);
        let size = bytes_memory.0.size() + rows_memory.0.size();
        let used = batch.used.fetch_add(size, Ordering::Relaxed) + size;
        if used > batch.budget || !bytes_memory.1 || !rows_memory.1 {
            batch.is_full.store(true, Ordering::Relaxed);
        }
        Run {
            position,
            rows,
            bytes,
            rows_memory: rows_memory.0,
            bytes_memory: bytes_memory.0,
        }
    }
}

/// The part of a table whose keys are sorted at once.
#[derive(Debug)]
struct Batch {
    /// The memory from which on no more row groups are read.
    budget: u64,
    used: AtomicU64,
    is_full: AtomicBool,
    /// No row group is left.
    is_last: AtomicBool,
    runs: AtomicU32,
    short_size: usize,
}

/// The sorted keys of a row group.
#[derive(Debug)]
struct Run<R> {
    position: u32,
    rows: Vec<R>,
    bytes: Vec<u8>,
    rows_memory: MemoryReservation,
    bytes_memory: MemoryReservation,
}

/// Merges sorted `runs` into parts that follow each other.
fn merge<R: KeyRow>(runs: Vec<Vec<R>>, bytes: &Arc<KeyBytes>, workers: &Workers) -> Result<Vec<Vec<R>>> {
    let count: usize = runs.iter().map(Vec::len).sum();
    let ranges = count / MERGE_ROWS + 1;
    // Every run is sampled in proportion to its rows, so the ranges have about the same size.
    let step = (count / (ranges * SAMPLES_PER_RANGE)).max(1);
    let mut samples: Vec<R> = runs
        .iter()
        .flat_map(|run| run.iter().skip(step / 2).step_by(step))
        .copied()
        .collect();
    samples.sort_unstable_by(|a, b| a.compare(b, bytes));
    let splitters: Vec<R> = (1..ranges)
        .filter_map(|range| samples.get(range * samples.len() / ranges))
        .copied()
        .collect();
    let next = AtomicUsize::new(0);
    let bytes = Arc::clone(bytes);
    let merged = workers.at_most(ranges).run(move |options| {
        let begin = |run: &Vec<R>, splitter: Option<&R>, otherwise: usize| {
            splitter.map_or(otherwise, |splitter| {
                run.partition_point(|row| row.compare(splitter, &bytes).is_lt())
            })
        };
        let mut merged = Vec::new();
        loop {
            let range = next.fetch_add(1, Ordering::Relaxed);
            if range > splitters.len() {
                return Ok(merged);
            }
            options.check_interrupt()?;
            let first = range.checked_sub(1).and_then(|range| splitters.get(range));
            let slices: Vec<&[R]> = runs
                .iter()
                .map(|run| &run[begin(run, first, 0)..begin(run, splitters.get(range), run.len())])
                .collect();
            let mut rows = slices.concat();
            // This sort finds the runs that are in order already and merges them.
            rows.sort_by(|a, b| a.compare(b, &bytes));
            merged.push((range, rows));
        }
    })?;
    let mut merged: Vec<(usize, Vec<R>)> = merged.into_iter().flatten().collect();
    merged.sort_unstable_by_key(|&(range, _)| range);
    Ok(merged.into_iter().map(|(_, rows)| rows).collect())
}

/// Inserts the rows of `runs` into `art`.
fn insert_runs<R: KeyRow>(
    art: &mut Art,
    scan: &IndexScan,
    short_size: usize,
    mut runs: Vec<Run<R>>,
    workers: &Workers,
) -> Result<()> {
    runs.sort_unstable_by_key(|run| run.position);
    let mut key_bytes = Vec::with_capacity(runs.len());
    let mut parts = Vec::with_capacity(runs.len());
    let mut bytes_memory = Vec::with_capacity(runs.len());
    let mut rows_memory = Vec::with_capacity(runs.len());
    for run in runs {
        key_bytes.push(run.bytes);
        bytes_memory.push(run.bytes_memory);
        if !run.rows.is_empty() {
            parts.push(run.rows);
            rows_memory.push(run.rows_memory);
        }
    }
    let bytes = Arc::new(KeyBytes {
        short_size,
        runs: key_bytes,
    });
    parts.sort_unstable_by(|a, b| a[0].compare(&b[0], &bytes));
    // The keys of a table are often in order.
    let is_sorted = parts
        .windows(2)
        .all(|pair| match (pair[0].last(), pair[1].first()) {
            (Some(last), Some(next)) => last.compare(next, &bytes).is_lt(),
            _ => false,
        });
    if !is_sorted {
        let count: usize = parts.iter().map(Vec::len).sum();
        let (merged_memory, _) = scan.reserve((count * size_of::<R>()) as u64);
        parts = merge(parts, &bytes, workers)?;
        parts.retain(|part| !part.is_empty());
        rows_memory = vec![merged_memory];
    }
    let conflict = art.insert_sorted(SortedRows::new(bytes, parts), workers)?;
    drop((rows_memory, bytes_memory));
    if conflict == ConflictType::Constraint {
        return Err(Error::new(
            ErrorKind::Constraint,
            "Data contains duplicates on indexed column(s)",
        ));
    }
    Ok(())
}

fn build<R: KeyRow>(
    art: &mut Art,
    scan: &Arc<IndexScan>,
    short_size: usize,
    workers: &Workers,
) -> Result<()> {
    loop {
        // The index needs memory, too, and merging copies the rows.
        let index_memory = art.in_memory_size() as u64;
        let batch = Arc::new(Batch {
            budget: scan.buffer_manager.max_memory().saturating_sub(index_memory) / 8,
            used: AtomicU64::new(0),
            is_full: AtomicBool::new(false),
            is_last: AtomicBool::new(false),
            runs: AtomicU32::new(0),
            short_size,
        });
        let (worker_scan, worker_batch) = (Arc::clone(scan), Arc::clone(&batch));
        let runs = workers.run(move |options| worker_scan.collect::<R>(&worker_batch, options))?;
        insert_runs(
            art,
            scan,
            short_size,
            runs.into_iter().flatten().collect(),
            workers,
        )?;
        if batch.is_last.load(Ordering::Relaxed) {
            return Ok(());
        }
    }
}

impl DataTable {
    /// Inserts the table's committed rows into the empty index `art`; with `reject_nulls`, a
    /// NULL in its columns is an error that names it.
    pub(super) fn fill_art(
        &self,
        transaction: &Transaction,
        art: &mut Art,
        reject_nulls: bool,
        options: &BuildOptions,
    ) -> Result<()> {
        let columns = Self::index_columns(art.column_ids());
        let table_types: Vec<LogicalType> = self.columns.iter().map(|column| column.ty.clone()).collect();
        let types = columns.iter().map(|&column| table_types[column].clone());
        let scan = Arc::new(IndexScan {
            row_groups: Arc::clone(&self.row_groups),
            position: ParallelCollectionScanState::default(),
            snapshot: transaction.oldest_active_snapshot(),
            column_ids: columns
                .iter()
                .map(|&column| StorageIndex::from(column))
                .chain(std::iter::once(StorageIndex::row_id()))
                .collect(),
            types: types.chain(std::iter::once(LogicalType::BIGINT)).collect(),
            columns,
            table_types,
            key_columns: art.column_ids().to_vec(),
            expressions: art.expressions().clone(),
            legacy_geometry: art.has_legacy_geometry_keys(),
            not_null: reject_nulls.then(|| art.name().clone()),
            buffer_manager: art.buffer_manager().clone(),
        });
        self.row_groups.initialize_parallel_scan(&scan.position, None)?;
        let workers = options.workers().at_most(self.max_threads());
        match art.fixed_key_size() {
            Some(size) if size <= size_of::<u64>() => build::<ShortKey>(art, &scan, size, &workers),
            _ => build::<LongKey>(art, &scan, 0, &workers),
        }
    }
}
