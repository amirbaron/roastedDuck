//! The rows a search may return (`HNSWFilterBitmap`).

use std::collections::HashSet;
use std::sync::Arc;

use roastedduck_common::Result;
use roastedduck_planner::ClientContext;
use roastedduck_row::hash::hash_vector;
use roastedduck_storage::table::{StorageIndex, TableScanState};
use roastedduck_storage::{DataTable, MAX_ROW_ID, TableFilterSet};
use roastedduck_types::{DataChunk, LogicalType, Vector};

/// A column of a scan and the hashes of the values it may have. The join that the values come
/// from compares them again, so that a hash is enough here.
#[derive(Debug)]
pub(super) struct AllowedValues<'a> {
    pub column: usize,
    pub hashes: &'a HashSet<u64>,
}

/// A bitmap over the rows of a table, and one over those that the transaction added.
#[derive(Debug, Default)]
pub(super) struct RowSet {
    table: Vec<u64>,
    added: Vec<u64>,
}

impl RowSet {
    /// The rows that the transaction sees and the conditions on `columns` accept.
    pub fn scan(
        context: &ClientContext,
        table: &Arc<DataTable>,
        columns: &[StorageIndex],
        filters: Option<&TableFilterSet>,
        allowed: Option<AllowedValues<'_>>,
    ) -> Result<Self> {
        // Only the columns with conditions are read: the vectors are most of a table.
        let mut scanned = vec![StorageIndex::row_id()];
        let mut conditions = TableFilterSet::default();
        for (&column, filter) in filters.iter().flat_map(|filters| &filters.filters) {
            conditions.filters.insert(scanned.len(), filter.clone());
            scanned.push(columns[column].clone());
        }
        let mut output = vec![0];
        let allowed = allowed.map(|allowed| {
            let position = scanned.len();
            scanned.push(columns[allowed.column].clone());
            output.push(position);
            (position, allowed.hashes)
        });
        let mut state = TableScanState::default();
        table.initialize_scan(&context.transaction, &mut state, scanned, Some(&conditions))?;
        state.set_projection(&output);
        let mut rows = Self::default();
        let mut chunk = DataChunk::default();
        loop {
            table.scan(&context.transaction, &mut chunk, &mut state)?;
            if chunk.is_empty() {
                return Ok(rows);
            }
            let ids = chunk.column(0).flattened(chunk.len());
            let ids = &ids.values::<i64>()[..chunk.len()];
            let Some((column, allowed)) = allowed else {
                for &id in ids {
                    rows.insert(id);
                }
                continue;
            };
            let mut hashes = Vector::flat(LogicalType::UBIGINT, chunk.len());
            hash_vector(chunk.column(column), chunk.len(), &mut hashes)?;
            let hashes = hashes.flattened(chunk.len());
            for (&id, hash) in ids.iter().zip(hashes.values::<u64>()) {
                if allowed.contains(hash) {
                    rows.insert(id);
                }
            }
        }
    }

    fn insert(&mut self, row: i64) {
        let row = row as u64;
        let (words, position) = match row.checked_sub(MAX_ROW_ID) {
            Some(position) => (&mut self.added, position as usize),
            None => (&mut self.table, row as usize),
        };
        let word = position / 64;
        if word >= words.len() {
            words.resize(word + 1, 0);
        }
        words[word] |= 1 << (position % 64);
    }

    pub fn contains(&self, row: i64) -> bool {
        let row = row as u64;
        let (words, position) = match row.checked_sub(MAX_ROW_ID) {
            Some(position) => (&self.added, position as usize),
            None => (&self.table, row as usize),
        };
        words
            .get(position / 64)
            .is_some_and(|word| word & (1 << (position % 64)) != 0)
    }
}
