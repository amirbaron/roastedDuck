//! Transaction-local storage (DuckDB's `LocalStorage` and `LocalTableStorage`).
//!
//! Rows a transaction inserts are kept in a private row group collection per table, with
//! row ids starting at [`MAX_ROW_ID`]. Deletes and updates of those rows apply directly.
//! Complete row groups of large appends are written to the database file while the
//! transaction runs (see [`crate::optimistic_data_writer`]). At commit the rows are
//! appended to the table, or, for bulk loads, their row groups are moved over without
//! copying.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_types::DataChunk;

use super::{Transaction, TransactionData};
use crate::MAX_ROW_ID;
use crate::checkpoint::table_writer::AppendBlocks;
use crate::data_table::DataTable;
use crate::index::{IndexAppendMode, TableIndexList};
use crate::optimistic_data_writer::{OptimisticDataWriter, OptimisticWriteCollection};
use crate::table::{CollectionScanState, RowGroupCollection, ScanFilterInfo, ScanOptions, StorageIndex};
use crate::wal::StorageCommitState;

/// A failed flush is recoverable only if it left the shared storage
/// intact. An unexpected failure during transfer can leave partial keys.
enum FlushFailure {
    Restored(Error),
    Incomplete(Error),
}

impl From<Error> for FlushFailure {
    fn from(error: Error) -> Self {
        Self::Incomplete(error)
    }
}

/// The uncommitted inserts of one transaction into one table.
#[derive(Debug)]
pub struct LocalTableStorage {
    table: Mutex<Arc<DataTable>>,
    /// The local rows, with the row groups that are complete and not written yet
    /// (`row_groups`).
    row_groups: Mutex<OptimisticWriteCollection>,
    /// Writes the row groups the transaction's serial appends complete
    /// (`optimistic_writer`).
    optimistic_writer: Mutex<OptimisticDataWriter>,
    /// The blocks the transaction's optimistic writes add to the database file for the
    /// table; `None` when the table is not stored in one.
    append_blocks: Option<Arc<AppendBlocks>>,
    deleted_rows: AtomicU64,
    dropped: AtomicBool,
    /// Copies of the table's constraint indexes holding the local rows (`append_indexes`).
    pub(crate) append_indexes: TableIndexList,
    /// Committed rows this transaction deleted, per unique index, so that their keys can be
    /// inserted again (`delete_indexes`).
    pub(crate) delete_indexes: TableIndexList,
    index_append_mode: Mutex<IndexAppendMode>,
}

impl LocalTableStorage {
    fn new(table: &Arc<DataTable>) -> Result<Self> {
        let collection = RowGroupCollection::new(Arc::clone(table.io()), table.types(), MAX_ROW_ID);
        let append_blocks = table
            .io()
            .file_block_manager()
            .map(|manager| Arc::new(AppendBlocks::new(Arc::clone(table.io()), Arc::clone(manager))));
        Ok(Self {
            table: Mutex::new(Arc::clone(table)),
            row_groups: Mutex::new(OptimisticWriteCollection::new(Arc::new(collection))),
            optimistic_writer: Mutex::new(OptimisticDataWriter::new(
                Arc::clone(table),
                append_blocks.clone(),
            )),
            append_blocks,
            deleted_rows: AtomicU64::new(0),
            dropped: AtomicBool::new(false),
            append_indexes: table.indexes().delta_list()?,
            delete_indexes: table.indexes().delta_list()?,
            index_append_mode: Mutex::new(IndexAppendMode::Default),
        })
    }

    /// How the rows are appended to the table's indexes at commit (`index_append_mode`).
    pub fn index_append_mode(&self) -> IndexAppendMode {
        *self
            .index_append_mode
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Sets the index append mode; WAL replay inserts duplicates.
    pub fn set_index_append_mode(&self, mode: IndexAppendMode) {
        *self
            .index_append_mode
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = mode;
    }

    /// The local copies of the table's constraint indexes.
    pub fn append_indexes(&self) -> &TableIndexList {
        &self.append_indexes
    }

    /// The indexes of committed rows deleted by the transaction.
    pub fn delete_indexes(&self) -> &TableIndexList {
        &self.delete_indexes
    }

    /// The table the rows belong to.
    pub fn table(&self) -> Arc<DataTable> {
        Arc::clone(&self.table.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn row_groups(&self) -> MutexGuard<'_, OptimisticWriteCollection> {
        self.row_groups.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn optimistic_writer(&self) -> MutexGuard<'_, OptimisticDataWriter> {
        self.optimistic_writer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The local rows.
    pub fn collection(&self) -> Arc<RowGroupCollection> {
        Arc::clone(self.row_groups().collection())
    }

    /// Replaces the local rows (after ALTER TABLE rewrote them).
    pub fn set_collection(&self, collection: Arc<RowGroupCollection>) {
        self.row_groups().set_collection(collection);
    }

    fn set_table(&self, table: Arc<DataTable>) {
        self.optimistic_writer().set_table(Arc::clone(&table));
        *self.table.lock().unwrap_or_else(PoisonError::into_inner) = table;
    }

    /// Local rows deleted again.
    pub fn deleted_rows(&self) -> u64 {
        self.deleted_rows.load(Ordering::Acquire)
    }

    /// Inserted rows that are not deleted.
    pub fn added_rows(&self) -> u64 {
        self.collection().total_rows() - self.deleted_rows()
    }

    /// The estimated size of the local rows (`LocalTableStorage::EstimatedSize`): rows
    /// filling a row group without deletes are written optimistically, so only the data
    /// pointers of their row groups count; otherwise the fixed-size values of every row.
    /// The memory of the indexes over the rows is added.
    pub fn estimated_size(&self) -> u64 {
        /// `sizeof` of DuckDB's `PersistentRowGroupData`, `PersistentColumnData` and
        /// `DataPointer`.
        const ROW_GROUP_DATA_SIZE: u64 = 64;
        const COLUMN_DATA_SIZE: u64 = 88;
        const DATA_POINTER_SIZE: u64 = 176;
        let (collection, complete_row_groups) = {
            let row_groups = self.row_groups();
            (
                Arc::clone(row_groups.collection()),
                row_groups.complete_row_groups(),
            )
        };
        let types = collection.types();
        let data_size = if collection.total_rows() >= collection.row_group_size() && self.deleted_rows() == 0
        {
            let row_group_count = complete_row_groups as u64 + 1;
            row_group_count
                * (ROW_GROUP_DATA_SIZE + types.len() as u64 * (COLUMN_DATA_SIZE + DATA_POINTER_SIZE))
        } else {
            let row_size: u64 = types.iter().map(|ty| ty.physical_type().size() as u64).sum();
            self.added_rows() * row_size
        };
        data_size + self.index_memory_size() as u64
    }

    /// The memory of the indexes over the local rows (the index sizes of
    /// `LocalTableStorage::EstimatedSize`).
    fn index_memory_size(&self) -> usize {
        self.append_indexes
            .entries()
            .iter()
            .map(|entry| entry.lock().index.in_memory_size())
            .sum()
    }

    /// Hands a row group a serial append completed to the optimistic writer, unless rows
    /// were deleted, which keeps the row groups from moving to the table as they are
    /// (`WriteNewRowGroup`).
    pub(crate) fn write_new_row_group(&self) -> Result<()> {
        if self.deleted_rows() != 0 {
            return Ok(());
        }
        let mut row_groups = self.row_groups();
        self.optimistic_writer().write_new_row_group(&mut row_groups)
    }

    /// Writes the row groups not written yet, if the rows fill a row group, and the
    /// partially filled blocks (`FlushBlocks`); blocks of writers that were dropped
    /// without writing theirs are written too.
    fn flush_blocks(&self) -> Result<()> {
        let mut row_groups = self.row_groups();
        let mut writer = self.optimistic_writer();
        let collection = Arc::clone(row_groups.collection());
        if collection.total_rows() >= collection.row_group_size() {
            writer.write_unflushed_row_groups(&mut row_groups)?;
        }
        writer.final_flush()?;
        match &self.append_blocks {
            Some(blocks) => blocks.flush(),
            None => Ok(()),
        }
    }

    /// A writer for the row groups one thread of a parallel insert completes
    /// (`OptimisticDataWriter(context, table)`); it records its blocks in the
    /// transaction's.
    pub(crate) fn create_optimistic_writer(&self) -> OptimisticDataWriter {
        OptimisticDataWriter::new(self.table(), self.append_blocks.clone())
    }

    /// The blocks the transaction's optimistic writes add for the table.
    pub(crate) fn append_blocks(&self) -> Option<&Arc<AppendBlocks>> {
        self.append_blocks.as_ref()
    }

    /// Moves the partially filled blocks of a thread's writer into the storage's writer.
    pub(crate) fn merge_optimistic_writer(&self, writer: &mut OptimisticDataWriter) -> Result<()> {
        self.optimistic_writer().merge(writer)
    }

    /// Writes the partially filled blocks of the storage's writer (`FinalFlush`).
    pub(crate) fn final_flush_optimistic_writer(&self) -> Result<()> {
        self.optimistic_writer().final_flush()
    }

    /// Moves the row groups of a thread's collection to the end of the local rows and adds
    /// the rows to the local indexes (`LocalStorage::LocalMerge`).
    pub(crate) fn local_merge(
        &self,
        transaction: TransactionData,
        collection: &OptimisticWriteCollection,
    ) -> Result<()> {
        let mut row_groups = self.row_groups();
        if !self.append_indexes.is_empty() {
            let table = self.table();
            let columns = self.append_indexes.required_columns();
            let mode = self.index_append_mode();
            let mut row_id = (MAX_ROW_ID + row_groups.collection().next_row_id()) as i64;
            Self::scan_columns(transaction, collection.collection(), &columns, |chunk| {
                DataTable::append_to_indexes(
                    &self.append_indexes,
                    Some(&self.delete_indexes),
                    &table.index_table_chunk(&columns, chunk),
                    row_id,
                    mode,
                )?;
                row_id += chunk.len() as i64;
                Ok(())
            })?;
        }
        row_groups.merge_storage(collection)
    }

    /// Discards what optimistic writes stored for the local rows: the partially filled
    /// blocks and every written block (`LocalTableStorage::Rollback`).
    fn rollback(&self) -> Result<()> {
        self.optimistic_writer().rollback();
        match &self.append_blocks {
            Some(blocks) => blocks.rollback(),
            None => Ok(()),
        }
    }

    /// Appends the local rows to the table and registers the append in the undo log
    /// (`LocalStorage::Flush`). Rows that fill a row group without deletes move to the
    /// table as they are, the written row groups recorded in `commit_state` for the WAL;
    /// otherwise the rows are appended one by one and the written blocks freed.
    fn flush(
        &self,
        transaction: &Transaction,
        commit_state: Option<&mut StorageCommitState>,
        force_failure: bool,
    ) -> std::result::Result<(), FlushFailure> {
        if self.dropped.load(Ordering::Acquire) {
            return self.rollback().map_err(FlushFailure::Restored);
        }
        let collection = self.collection();
        let deleted = self.deleted_rows();
        if collection.total_rows() <= deleted {
            return self.rollback().map_err(FlushFailure::Restored);
        }
        let append_count = collection.total_rows() - deleted;
        let table = self.table();
        // A checkpoint writing the table finishes first (`SharedLockTable`).
        let table_lock = table.info().checkpoint_lock().shared();
        let append_lock = table.append_lock();
        table
            .check_main_table("insert into")
            .map_err(FlushFailure::Restored)?;
        // The rows go after the table's last row id, row-id gaps included (`AppendLock`).
        let row_start = table.next_row_id();
        // A running checkpoint writes the row groups the table has now; the appended rows
        // go to new ones, which the checkpoint WAL logs.
        if table.info().append_requires_new_row_group(
            table.row_groups().row_group_count(),
            table.io().active_checkpoint(),
        ) {
            table
                .row_groups()
                .set_append_mode(crate::table::RowGroupAppendMode::RequireNew);
        }
        let bulk = deleted == 0
            && (collection.total_rows() >= collection.row_group_size()
                || (row_start == 0 && self.append_blocks.is_none()));
        if bulk {
            self.flush_blocks()?;
            if table.has_indexes() {
                self.append_to_indexes(
                    transaction.snapshot(table.database()),
                    &table,
                    &collection,
                    row_start,
                )?;
            }
            let written = match &commit_state {
                Some(_) => table.row_groups().optimistically_written(&collection)?,
                None => None,
            };
            table.row_groups().merge_storage(&collection)?;
            // The table owns the written blocks now.
            if let Some(blocks) = &self.append_blocks {
                blocks.hand_over();
            }
            if let (Some(commit_state), Some((start, count, data))) = (commit_state, written) {
                commit_state.add_row_group_data(&table, start, count, data);
            }
        } else {
            if table.has_indexes() {
                self.append_to_indexes(
                    transaction.snapshot(table.database()),
                    &table,
                    &collection,
                    row_start,
                )?;
            }
            // Only publish counts and versions once every column has
            // succeeded. Drop append states before rescanning to free pins.
            let copied = (|| -> Result<()> {
                let mut append = table.row_groups().initialize_append_with_indexes(
                    transaction.snapshot(table.database()),
                    table.vacuum_index_strategy() == crate::data_table::VacuumIndexStrategy::KeepRowIds,
                )?;
                Self::scan_visible(transaction.snapshot(table.database()), &collection, |chunk| {
                    table.row_groups().append(chunk, &mut append).map(|_| ())
                })?;
                table
                    .row_groups()
                    .finalize_append(transaction.snapshot(table.database()), &mut append)?;
                Ok(())
            })();
            if let Err(error) = copied {
                table.row_groups().revert_failed_append(row_start)?;
                if table.has_indexes() {
                    Self::revert_index_rows(
                        transaction.snapshot(table.database()),
                        &table,
                        &collection,
                        row_start,
                        row_start + append_count,
                    )?;
                }
                return Err(FlushFailure::Restored(error));
            }
            // The rows were copied: what optimistic writes stored is not needed. The
            // blocks are only freed now, as the copy read them.
            self.rollback()?;
        }
        drop(append_lock);
        drop(table_lock);
        transaction.push_append(Arc::clone(&table), row_start, append_count);
        if force_failure && !table.io().temporary {
            return Err(Error::new(
                ErrorKind::Io,
                "Forced flush append failure (debug_force_flush_append_failure)",
            )
            .into());
        }
        Ok(())
    }

    /// Appends the visible local rows to the table's indexes with the row ids they get in
    /// the table, starting at `row_start`; on a violation the rows already appended are
    /// removed again (`LocalTableStorage::AppendToIndexes`).
    fn append_to_indexes(
        &self,
        transaction: TransactionData,
        table: &Arc<DataTable>,
        collection: &RowGroupCollection,
        row_start: u64,
    ) -> std::result::Result<(), FlushFailure> {
        let indexes = table.indexes();
        let columns = indexes.required_columns();
        let mode = self.index_append_mode();
        let mut current_row = row_start;
        let result = Self::scan_columns(transaction, collection, &columns, |chunk| {
            let table_chunk = table.index_table_chunk(&columns, chunk);
            DataTable::append_to_indexes(
                indexes,
                Some(&self.delete_indexes),
                &table_chunk,
                current_row as i64,
                mode,
            )?;
            current_row += chunk.len() as u64;
            Ok(())
        });
        let Err(error) = result else {
            return Ok(());
        };
        // ART compensates a duplicate-key violation within the failing
        // chunk. An allocation or I/O failure can interrupt a key insertion.
        if matches!(
            error.kind(),
            ErrorKind::OutOfMemory | ErrorKind::Io | ErrorKind::Fatal | ErrorKind::Internal
        ) {
            return Err(FlushFailure::Incomplete(error));
        }
        Self::revert_index_rows(transaction, table, collection, row_start, current_row)?;
        Err(FlushFailure::Restored(error))
    }

    fn revert_index_rows(
        transaction: TransactionData,
        table: &DataTable,
        collection: &RowGroupCollection,
        row_start: u64,
        current_row: u64,
    ) -> Result<()> {
        if row_start == current_row {
            return Ok(());
        }
        let indexes = table.indexes();
        let columns = indexes.required_columns();
        let mut reverted = row_start;
        Self::scan_columns(transaction, collection, &columns, |chunk| {
            if reverted >= current_row {
                return Ok(());
            }
            let table_chunk = table.index_table_chunk(&columns, chunk);
            let row_ids: Vec<i64> = (0..chunk.len() as i64).map(|i| reverted as i64 + i).collect();
            for entry in indexes.entries() {
                entry.lock().index.try_delete(&table_chunk, &row_ids)?;
            }
            reverted += chunk.len() as u64;
            Ok(())
        })
    }

    /// Scans every local row visible to the transaction (`Chunks`).
    fn scan_visible(
        transaction: TransactionData,
        collection: &RowGroupCollection,
        f: impl FnMut(&DataChunk) -> Result<()>,
    ) -> Result<()> {
        let columns: Vec<usize> = (0..collection.types().len()).collect();
        Self::scan_columns(transaction, collection, &columns, f)
    }

    /// Scans columns `columns` of every local row visible to the transaction.
    fn scan_columns(
        transaction: TransactionData,
        collection: &RowGroupCollection,
        columns: &[usize],
        mut f: impl FnMut(&DataChunk) -> Result<()>,
    ) -> Result<()> {
        let column_ids: Vec<StorageIndex> = columns.iter().map(|&c| StorageIndex::from(c)).collect();
        let types: Vec<_> = columns.iter().map(|&c| collection.types()[c].clone()).collect();
        let mut filters = ScanFilterInfo::default();
        let mut state = CollectionScanState::default();
        collection.initialize_scan(&mut state, &column_ids, &mut filters)?;
        let mut chunk = DataChunk::with_types(&types, roastedduck_common::STANDARD_VECTOR_SIZE);
        while RowGroupCollection::scan(
            ScanOptions::new(transaction),
            &mut state,
            &column_ids,
            &mut filters,
            &mut chunk,
        )? {
            f(&chunk)?;
        }
        Ok(())
    }
}

/// The transaction-local storage of every table a transaction inserted into.
#[derive(Debug, Default)]
pub struct LocalStorage {
    tables: Mutex<Vec<Arc<LocalTableStorage>>>,
}

impl LocalStorage {
    fn tables(&self) -> MutexGuard<'_, Vec<Arc<LocalTableStorage>>> {
        self.tables.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The local storage of `table`, if the transaction inserted into it.
    pub fn storage(&self, table: &Arc<DataTable>) -> Option<Arc<LocalTableStorage>> {
        self.tables()
            .iter()
            .find(|storage| Arc::ptr_eq(&storage.table(), table))
            .cloned()
    }

    /// The local storage of `table`, created on first use.
    pub fn get_or_create(&self, table: &Arc<DataTable>) -> Result<Arc<LocalTableStorage>> {
        let mut tables = self.tables();
        if let Some(storage) = tables.iter().find(|storage| Arc::ptr_eq(&storage.table(), table)) {
            return Ok(Arc::clone(storage));
        }
        let storage = Arc::new(LocalTableStorage::new(table)?);
        tables.push(Arc::clone(&storage));
        Ok(storage)
    }

    /// Whether any table has local data (`ChangesMade`).
    pub fn changes_made(&self) -> bool {
        !self.tables().is_empty()
    }

    /// The estimated size of the local rows of every table (`LocalStorage::EstimatedSize`).
    pub fn estimated_size(&self) -> u64 {
        self.tables().iter().map(|storage| storage.estimated_size()).sum()
    }

    pub(super) fn add_estimates(&self, properties: &mut super::UndoProperties) {
        for storage in self.tables().iter() {
            if storage.table().io().temporary {
                properties.temporary_size += storage.estimated_size();
            } else {
                properties.estimated_size += storage.estimated_size();
            }
        }
    }

    /// Rows the transaction inserted into `table` and did not delete (`AddedRows`).
    pub fn added_rows(&self, table: &Arc<DataTable>) -> u64 {
        self.storage(table).map_or(0, |storage| storage.added_rows())
    }

    /// Deletes local rows (`LocalStorage::Delete`); `ids` are local row ids.
    pub fn delete(&self, table: &Arc<DataTable>, ids: &[i64]) -> Result<u64> {
        let Some(storage) = self.storage(table) else {
            return Ok(0);
        };
        if !storage.append_indexes.is_empty() {
            // Remove the rows from the local indexes (`RemoveFromIndexes`).
            let collection = storage.collection();
            let columns = storage.append_indexes.required_columns();
            let mut unique_ids = ids.to_vec();
            unique_ids.sort_unstable();
            unique_ids.dedup();
            let fetched = table.fetch_columns(&collection, &columns, &unique_ids)?;
            let table_chunk = table.index_table_chunk(&columns, &fetched);
            for entry in storage.append_indexes.entries() {
                entry.lock().index.try_delete(&table_chunk, &unique_ids)?;
            }
        }
        let count = storage
            .collection()
            .delete(TransactionData::local(), ids, &mut Vec::new())?;
        storage.deleted_rows.fetch_add(count, Ordering::AcqRel);
        Ok(count)
    }

    /// Updates local rows (`LocalStorage::Update`).
    pub fn update(
        &self,
        table: &Arc<DataTable>,
        ids: &[i64],
        column_ids: &[usize],
        updates: &DataChunk,
    ) -> Result<()> {
        let Some(storage) = self.storage(table) else {
            return Ok(());
        };
        storage.collection().update(
            TransactionData::local(),
            ids,
            column_ids,
            updates,
            &mut Vec::new(),
        )?;
        Ok(())
    }

    /// Marks the local data of a dropped table as discarded (`DropTable`).
    pub fn drop_table(&self, table: &Arc<DataTable>) {
        if let Some(storage) = self.storage(table) {
            storage.dropped.store(true, Ordering::Release);
        }
    }

    /// Moves the local data of `old` to `new` after an ALTER TABLE (`MoveStorage`).
    pub fn move_storage(&self, old: &Arc<DataTable>, new: &Arc<DataTable>) {
        if let Some(storage) = self.storage(old) {
            storage.set_table(Arc::clone(new));
        }
    }

    /// Rewrites the local data of `old` with `alter` and moves it to `new` (the local part
    /// of ALTER TABLE: `AddColumn`, `DropColumn`, `ChangeType`).
    pub fn alter(
        &self,
        old: &Arc<DataTable>,
        new: &Arc<DataTable>,
        alter: impl FnOnce(&RowGroupCollection) -> Result<RowGroupCollection>,
    ) -> Result<()> {
        let Some(storage) = self.storage(old) else {
            return Ok(());
        };
        let altered = alter(&storage.collection())?;
        storage.set_collection(Arc::new(altered));
        storage.set_table(Arc::clone(new));
        Ok(())
    }

    /// Flushes every table's local data into the table (`LocalStorage::Commit`); the row
    /// groups optimistic writes stored that move to a table are recorded in
    /// `commit_state` for the WAL. When a table fails, what optimistic writes stored for
    /// it and the tables after it is freed.
    pub(crate) fn commit(
        &self,
        transaction: &Transaction,
        mut commit_state: Option<&mut StorageCommitState>,
        validity: &super::ValidChecker,
        force_failure: bool,
    ) -> Result<()> {
        let tables = std::mem::take(&mut *self.tables());
        for (index, storage) in tables.iter().enumerate() {
            let flushed = roastedduck_common::stack::grow_to(storage.table().stack_size(), || {
                storage.flush(transaction, commit_state.as_deref_mut(), force_failure)
            });
            if let Err(failure) = flushed {
                let error = match failure {
                    FlushFailure::Restored(error) => error,
                    FlushFailure::Incomplete(error) => {
                        validity.invalidate(roastedduck_common::byte_format!(
                            "Failed to flush table {} during commit: {}",
                            storage.table().name(),
                            error.raw_message_bytes()
                        ));
                        error
                    }
                };
                for storage in &tables[index..] {
                    storage.rollback()?;
                }
                return Err(error);
            }
        }
        Ok(())
    }

    /// Discards all local data and frees what optimistic writes stored for it
    /// (`LocalStorage::Rollback`).
    pub(crate) fn rollback(&self) -> Result<()> {
        let tables = std::mem::take(&mut *self.tables());
        for storage in tables {
            storage.rollback()?;
        }
        Ok(())
    }
}
