//! Build columns kept as indices into a dictionary (DuckDB 2.0.1's `DictSurvivingInfo`).
//!
//! A join whose build side is the output of another join gets the columns of that join's build
//! side as dictionary vectors over all of its rows. Copying the values into the rows of this
//! table would repeat them for every row, so the rows store the number of the dictionary entry
//! and the column comes out as a dictionary vector again.
//!
//! The first chunk decides which columns are kept this way. DuckDB fails when a later chunk has a
//! value that is not in the dictionary; here such values are added to it.
//!
//! The entries cannot be written to disk like the rows of the table. They are charged to the
//! memory limit, and columns whose entries would take a large share of it are stored in the rows.

use std::sync::{Mutex, OnceLock, PoisonError};

use roastedduck_buffer::{BufferManager, MemoryReservation, MemoryTag};
use roastedduck_common::{Error, Result};
use roastedduck_types::kernels::scatter;
use roastedduck_types::{DictionaryInfo, LogicalType, PhysicalType, SelectionVector, StringT, Vector};

use super::Arc;

/// The type of the row slots that hold entry numbers.
pub(super) const INDEX_TYPE: LogicalType = LogicalType::UINTEGER;

/// The share of the memory limit the entries of a join may take.
const MEMORY_SHARE: u64 = 16;

/// The payload columns of a join's build side that are kept as dictionary indices.
#[derive(Debug)]
pub(crate) struct BuildDictionaries {
    /// By payload column; `None` for a column whose values are stored.
    columns: Vec<Option<BuildDictionary>>,
}

/// The dictionary of one build column.
#[derive(Debug)]
pub(super) struct BuildDictionary {
    buffer_manager: BufferManager,
    /// Identifies the dictionary of the arriving vectors.
    source: Arc<DictionaryInfo>,
    /// The entries of that dictionary, with strings of their own, and NULL.
    entries: Arc<Vector>,
    /// The number of `entries`.
    count: usize,
    /// The charge for `entries`.
    memory: MemoryReservation,
    /// Values that are not from the dictionary, whose entries follow `entries`.
    added: Mutex<AddedEntries>,
    /// All entries, once the build side is complete.
    complete: OnceLock<CompleteEntries>,
}

#[derive(Debug)]
struct CompleteEntries {
    entries: Arc<Vector>,
    info: Arc<DictionaryInfo>,
    /// The charge for `entries` if they are not those of [`BuildDictionary::entries`].
    _memory: Option<MemoryReservation>,
}

#[derive(Debug, Default)]
struct AddedEntries {
    chunks: Vec<(Vector, usize, MemoryReservation)>,
    count: usize,
}

impl BuildDictionaries {
    /// The dictionaries for a build side of about `rows` rows whose first chunk has the payload
    /// `columns`. `eligible` tells which columns may arrive as one dictionary in every chunk.
    pub(crate) fn new(
        buffer_manager: &BufferManager,
        columns: &[Vector],
        rows: u64,
        eligible: impl Fn(usize) -> bool,
    ) -> Result<Option<Arc<Self>>> {
        let mut budget = buffer_manager.max_memory() / MEMORY_SHARE;
        let columns = columns
            .iter()
            .enumerate()
            .map(|(index, column)| {
                let Some((entries, _, info)) = column.storage_dictionary_parts() else {
                    return Ok(None);
                };
                let ty = column.logical_type().physical_type();
                let nested = matches!(
                    ty,
                    PhysicalType::Struct | PhysicalType::List | PhysicalType::Array
                );
                if nested
                    || ty.size() <= INDEX_TYPE.physical_type().size()
                    // The entries are copied, which has to pay off.
                    || info.size() as u64 > rows
                    || info.size() >= u32::MAX as usize
                    || !eligible(index)
                {
                    return Ok(None);
                }
                let bytes = copied_bytes(entries, info.size(), info.size() + 1);
                if bytes > budget {
                    return Ok(None);
                }
                // Rows can go to disk if there is no memory left.
                let Ok(memory) = buffer_manager.reserve_tagged(MemoryTag::HashTable, bytes) else {
                    return Ok(None);
                };
                budget -= bytes;
                BuildDictionary::new(buffer_manager, entries, info, memory).map(Some)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(columns
            .iter()
            .any(Option::is_some)
            .then(|| Arc::new(Self { columns })))
    }

    pub(super) fn column(&self, index: usize) -> Option<&BuildDictionary> {
        self.columns.get(index)?.as_ref()
    }
}

impl BuildDictionary {
    fn new(
        buffer_manager: &BufferManager,
        source: &Arc<Vector>,
        info: &Arc<DictionaryInfo>,
        memory: MemoryReservation,
    ) -> Result<Self> {
        let size = info.size();
        // The strings are in the rows of the table they come from, which goes away.
        let mut entries = copied(source, size, size + 1)?;
        entries.set_null(size);
        Ok(Self {
            buffer_manager: buffer_manager.clone(),
            source: Arc::clone(info),
            entries: Arc::new(entries),
            count: size + 1,
            memory,
            added: Mutex::default(),
            complete: OnceLock::new(),
        })
    }

    /// The entry numbers of the first `count` rows of `column`.
    pub(super) fn encode(&self, column: &Vector, count: usize) -> Result<Vector> {
        let mut numbers = Vector::flat(INDEX_TYPE, count);
        let slots = &mut numbers.values_mut::<u32>()[..count];
        if let Some((_, sel, info)) = column.storage_dictionary_parts()
            && Arc::ptr_eq(info, &self.source)
        {
            slots.copy_from_slice(&sel.as_slice()[..count]);
            return Ok(numbers);
        }
        let null = self.count as u32 - 1;
        let values: Vec<u32> = (0..count as u32)
            .filter(|&row| !column.is_null(row as usize))
            .collect();
        slots.fill(null);
        if values.is_empty() {
            // The unmatched rows of an outer join below.
            return Ok(numbers);
        }
        let rows = SelectionVector::new(values);
        let column = column.slice(&rows);
        let bytes = copied_bytes(&column, rows.len(), rows.len());
        let memory = self.buffer_manager.reserve_tagged(MemoryTag::HashTable, bytes)?;
        let chunk = copied(&column, rows.len(), rows.len())?;
        let mut added = self.added.lock().unwrap_or_else(PoisonError::into_inner);
        let first = self.count + added.count;
        if first + rows.len() > u32::MAX as usize {
            return Err(Error::out_of_range("too many rows in the build side of a join"));
        }
        for (entry, &row) in (first as u32..).zip(rows.as_slice()) {
            slots[row as usize] = entry;
        }
        added.count += rows.len();
        added.chunks.push((chunk, rows.len(), memory));
        Ok(numbers)
    }

    /// The entries with `numbers` as a dictionary vector. No row is encoded any more.
    pub(super) fn decode(&self, numbers: Vec<u32>) -> Result<Vector> {
        let complete = match self.complete.get() {
            Some(complete) => complete,
            None => {
                let complete = self.all_entries()?;
                self.complete.get_or_init(|| complete)
            }
        };
        Ok(Vector::storage_dictionary(
            Arc::clone(&complete.entries),
            SelectionVector::new(numbers),
            Arc::clone(&complete.info),
        ))
    }

    fn all_entries(&self) -> Result<CompleteEntries> {
        let added = self.added.lock().unwrap_or_else(PoisonError::into_inner);
        let size = self.count + added.count;
        let info = Arc::new(DictionaryInfo::new(size));
        if added.count == 0 {
            return Ok(CompleteEntries {
                entries: Arc::clone(&self.entries),
                info,
                _memory: None,
            });
        }
        let bytes = added
            .chunks
            .iter()
            .map(|(_, _, memory)| memory.size())
            .sum::<u64>()
            + self.memory.size();
        let memory = self.buffer_manager.reserve_tagged(MemoryTag::HashTable, bytes)?;
        let mut entries = Vector::flat(self.entries.logical_type().clone(), size);
        let mut start = 0;
        let known = (self.entries.as_ref(), self.count);
        for (chunk, count) in
            std::iter::once(known).chain(added.chunks.iter().map(|(chunk, count, _)| (chunk, *count)))
        {
            let positions: Vec<u32> = (start as u32..(start + count) as u32).collect();
            scatter(chunk, &mut entries, &positions)?;
            start += count;
        }
        Ok(CompleteEntries {
            entries: Arc::new(entries),
            info,
            _memory: Some(memory),
        })
    }
}

/// The memory [`copied`] needs.
fn copied_bytes(source: &Vector, count: usize, capacity: usize) -> u64 {
    let mut bytes = Vector::flat_buffer_bytes(source.logical_type(), capacity);
    if source.logical_type().physical_type() == PhysicalType::Varchar {
        let strings = source.unified::<StringT>();
        bytes += (0..count)
            .filter_map(|row| strings.get(row))
            .map(|string| string.len())
            .filter(|&length| length > StringT::INLINE_LENGTH)
            .sum::<usize>();
    }
    bytes as u64
}

/// The first `count` rows of `source` in a flat vector with room for `capacity` rows, which has
/// its own copy of the strings.
fn copied(source: &Vector, count: usize, capacity: usize) -> Result<Vector> {
    let mut target = Vector::flat(source.logical_type().clone(), capacity);
    if source.logical_type().physical_type() != PhysicalType::Varchar {
        let positions: Vec<u32> = (0..count as u32).collect();
        scatter(source, &mut target, &positions)?;
        return Ok(target);
    }
    let strings = source.unified::<StringT>();
    for row in 0..count {
        match strings.get(row) {
            Some(string) => {
                let string = target.add_string(source.string_value(&string));
                target.values_mut::<StringT>()[row] = string;
            }
            None => target.set_null(row),
        }
    }
    Ok(target)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use roastedduck_buffer::BufferManagerConfig;
    use roastedduck_types::Value;

    fn strings(values: &[Option<&str>]) -> Vector {
        let mut vector = Vector::flat(LogicalType::VARCHAR, values.len());
        for (row, value) in values.iter().enumerate() {
            let value = value.map_or(Value::null(LogicalType::VARCHAR), Value::varchar);
            vector.set_value(row, &value).unwrap();
        }
        vector
    }

    fn memory_limit(memory_limit: u64) -> BufferManager {
        BufferManager::new(BufferManagerConfig {
            memory_limit: Some(memory_limit),
            ..BufferManagerConfig::default()
        })
        .unwrap()
    }

    #[test]
    fn rows_come_back_from_their_entry_numbers() {
        let long = "a string that is not stored inline";
        let entries = Arc::new(strings(&[Some("a"), None, Some(long)]));
        let info = Arc::new(DictionaryInfo::new(3));
        let arriving = |rows: Vec<u32>| {
            Vector::storage_dictionary(
                Arc::clone(&entries),
                SelectionVector::new(rows),
                Arc::clone(&info),
            )
        };
        let first = arriving(vec![2, 0]);
        let manager = memory_limit(1 << 20);
        assert!(
            BuildDictionaries::new(&manager, &[first.clone()], 2, |_| true)
                .unwrap()
                .is_none()
        );
        assert!(
            BuildDictionaries::new(&manager, &[first.clone()], 3, |_| false)
                .unwrap()
                .is_none()
        );
        let limited = memory_limit(50 * MEMORY_SHARE);
        assert!(
            BuildDictionaries::new(&limited, &[first.clone()], 3, |_| true)
                .unwrap()
                .is_none()
        );
        let dictionaries = BuildDictionaries::new(&manager, &[first.clone()], 3, |_| true)
            .unwrap()
            .unwrap();
        let column = dictionaries.column(0).unwrap();

        let mut numbers = Vec::new();
        let mut expected = Vec::new();
        for (chunk, count) in [
            (first, 2),
            (arriving(vec![1, 1, 2]), 3),
            (Vector::constant_null(LogicalType::VARCHAR), 2),
            // Values that are not in the dictionary, as an operator may return them.
            (
                strings(&[
                    Some("new"),
                    None,
                    Some("another string that is not inline"),
                    Some("a"),
                ]),
                4,
            ),
        ] {
            let encoded = column.encode(&chunk, count).unwrap();
            numbers.extend_from_slice(&encoded.values::<u32>()[..count]);
            expected.extend((0..count).map(|row| chunk.get_value(row)));
        }
        drop((entries, info));
        assert!(manager.used_memory() > 0);
        let decoded = column.decode(numbers).unwrap();
        let values: Vec<_> = (0..expected.len()).map(|row| decoded.get_value(row)).collect();
        assert_eq!(values, expected);
        drop(dictionaries);
        assert_eq!(manager.used_memory(), 0);
    }
}
