//! The undo log of a transaction (DuckDB's `UndoBuffer` with its `CommitState`,
//! `RollbackState` and `CleanupState`).

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use roastedduck_common::{Result, STANDARD_VECTOR_SIZE};

use crate::data_table::DataTable;
use crate::index::IndexRemovalType;
use crate::table::{DeleteRecord, DeletedRows, UpdateRegistration};
use crate::transaction::{DatabaseId, NOT_DELETED_ID, Transaction};
use crate::wal::{StorageCommitState, WalBatch};

/// A catalog change in the undo log; implemented by the catalog for its version records
/// (DuckDB's `CATALOG_ENTRY` undo entries).
pub trait CatalogUndo: Send + Sync + fmt::Debug {
    /// Whether the owning catalog belongs to this connection alone.
    fn is_temporary(&self) -> bool {
        false
    }

    /// Whether it changes the catalog of the database the transaction writes to: not that of
    /// temporary objects, the secrets, or nothing at all.
    fn changes_database(&self) -> bool {
        !self.is_temporary()
    }

    /// The database whose versions it changes, which the transactions that run there may need
    /// until [`CatalogUndo::cleanup`]; `None` if it changes nothing.
    fn database(&self) -> Option<DatabaseId>;

    /// Marks the change as committed at `commit_id`.
    fn commit(&self, commit_id: u64);

    /// Release discarded storage only after commit can no longer be rolled back.
    fn finalize_commit(&self, _commit_id: u64) {}

    /// Undoes a commit that failed later on, restoring the transaction id.
    fn revert_commit(&self, transaction_id: u64) {
        let _ = transaction_id;
    }

    /// Fails the commit of `transaction` if the change conflicts with what other
    /// transactions committed since (DuckDB's `DependencyManager::VerifyCommitDrop` /
    /// `VerifyExistence`).
    fn verify_commit(&self, transaction: &Transaction) -> Result<()> {
        let _ = transaction;
        Ok(())
    }

    /// Discards the uncommitted change.
    fn rollback(&self);

    /// Releases versions no transaction can see any more.
    fn cleanup(&self) {}

    /// Whether the change drops an entry (affects checkpoint decisions).
    fn is_drop(&self) -> bool {
        false
    }

    /// What the change adds to the estimated size of the transaction's changes: the
    /// in-memory size of a created index (`DuckIndexEntry::initial_index_size`).
    fn estimated_size(&self) -> u64 {
        0
    }

    /// Logs the change (`WALWriteState::WriteCatalogEntry`).
    fn write_to_wal(&self, batch: &mut WalBatch) -> Result<()> {
        let _ = batch;
        Ok(())
    }
}

/// The state of a sequence after a transaction used it (DuckDB's `SequenceValue`).
#[derive(Debug)]
pub(crate) struct SequenceValue {
    pub schema: roastedduck_ast::SchemaKey,
    pub name: roastedduck_common::ByteString,
    pub usage_count: u64,
    pub counter: i64,
    /// The value `currval` returns (`has_last_value`, `last_value`).
    pub last_value: Option<i64>,
}

/// One entry of the undo log (DuckDB's `UndoFlags` + payload).
#[derive(Debug)]
pub(crate) enum UndoEntry {
    Catalog(Box<dyn CatalogUndo>),
    /// Rows `start_row..start_row + count` appended to `table` at commit.
    Append {
        table: Arc<DataTable>,
        start_row: u64,
        count: u64,
    },
    Delete {
        table: Arc<DataTable>,
        record: DeleteRecord,
    },
    Update {
        table: Arc<DataTable>,
        /// The updated top-level column.
        column_index: usize,
        registration: UpdateRegistration,
    },
    /// The last values a sequence handed out in the transaction; logged, never undone.
    Sequence(SequenceValue),
}

impl UndoEntry {
    fn is_temporary(&self) -> bool {
        match self {
            Self::Catalog(change) => change.is_temporary(),
            Self::Append { table, .. } | Self::Delete { table, .. } | Self::Update { table, .. } => {
                table.io().temporary
            }
            Self::Sequence(_) => false,
        }
    }

    /// The database with the versions that [`UndoBuffer::cleanup`] releases.
    fn database(&self) -> Option<DatabaseId> {
        match self {
            Self::Catalog(change) => change.database(),
            Self::Append { table, .. } | Self::Delete { table, .. } | Self::Update { table, .. } => {
                Some(table.database())
            }
            Self::Sequence(_) => None,
        }
    }
}

/// What the undo log contains, for commit decisions (DuckDB's `UndoBufferProperties`).
#[allow(clippy::struct_excessive_bools, reason = "independent flags, as in DuckDB")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UndoProperties {
    /// The estimated size of the changes in bytes: what DuckDB's undo buffer holds for
    /// them, plus the rows of consecutive deletes and the transaction-local rows.
    pub estimated_size: u64,
    /// Connection-local changes have a separate checkpoint threshold.
    pub temporary_size: u64,
    /// Whether rows of temporary tables were updated or the temporary catalog changed. The
    /// other flags leave temporary changes out: DuckDB's temporary database has
    /// transactions of its own.
    pub has_temporary_changes: bool,
    pub has_updates: bool,
    pub has_deletes: bool,
    /// Whether rows of tables with indexes were deleted.
    pub has_index_deletes: bool,
    pub has_catalog_changes: bool,
    pub has_dropped_entries: bool,
}

/// The flags and length in front of every entry of DuckDB's undo buffer
/// (`UNDO_ENTRY_HEADER_SIZE`).
const UNDO_ENTRY_HEADER_SIZE: u64 = 8;
/// The sizes of the payloads of DuckDB's undo entries: a `CatalogEntry *`, a
/// `DeleteInfo`, an `AppendInfo`, an `UpdateInfo` and a `SequenceValue`.
const CATALOG_ENTRY_SIZE: u64 = 8;
const DELETE_INFO_SIZE: u64 = 48;
const APPEND_INFO_SIZE: u64 = 24;
const UPDATE_INFO_SIZE: u64 = 88;
const SEQUENCE_VALUE_SIZE: u64 = 24;

/// The space an undo entry with a payload of `size` bytes takes (`UndoBuffer::CreateEntry`).
const fn undo_entry_size(size: u64) -> u64 {
    (size + UNDO_ENTRY_HEADER_SIZE).next_multiple_of(8)
}

pub(crate) fn update_info_size(type_size: usize, capacity: usize) -> u64 {
    (UPDATE_INFO_SIZE + (4 + type_size as u64) * capacity as u64).next_multiple_of(8)
}

/// The ordered undo log of a transaction.
#[derive(Debug, Default)]
pub(crate) struct UndoBuffer {
    entries: Vec<UndoEntry>,
    update_pages: crate::table::update_segment::UpdatePages,
    /// Only the successfully stamped prefix needs commit compensation.
    applied: usize,
    /// The entry of each sequence the transaction used, by sequence identity
    /// (`DuckTransaction::sequence_usage`).
    sequences: HashMap<usize, usize>,
}

impl UndoBuffer {
    pub(super) fn reserve_update(
        &mut self,
        manager: &roastedduck_buffer::BufferManager,
        type_size: usize,
    ) -> Result<crate::table::update_segment::UpdatePin> {
        let size = update_info_size(type_size, STANDARD_VECTOR_SIZE);
        self.update_pages.reserve(manager, undo_entry_size(size))
    }

    pub fn push(&mut self, entry: UndoEntry) {
        self.entries.push(entry);
    }

    /// Records the state of the sequence identified by `key` after the transaction took
    /// a value from it (`PushSequenceUsage`): one entry per sequence, holding the last
    /// state, which the WAL logs (`last_value` included, from v2.0.0).
    pub fn push_sequence_value(&mut self, key: usize, value: SequenceValue) {
        if let Some(&index) = self.sequences.get(&key)
            && let Some(UndoEntry::Sequence(existing)) = self.entries.get_mut(index)
        {
            existing.usage_count = value.usage_count;
            existing.counter = value.counter;
            existing.last_value = value.last_value;
            return;
        }
        self.sequences.insert(key, self.entries.len());
        self.entries.push(UndoEntry::Sequence(value));
    }

    /// Logs every change in order (`UndoBuffer::WriteToWAL`): catalog changes, appended
    /// rows, deletes, the current values of updated rows and sequence states. Appended
    /// row groups an optimistic write stored (`commit_state`) are logged by where they
    /// are.
    pub fn write_to_wal(
        &self,
        batch: &mut WalBatch,
        transaction: &Transaction,
        commit_state: &StorageCommitState,
    ) -> Result<()> {
        for entry in &self.entries {
            if entry.is_temporary() {
                continue;
            }
            match entry {
                UndoEntry::Catalog(change) => change.write_to_wal(batch)?,
                UndoEntry::Append {
                    table,
                    start_row,
                    count,
                } => roastedduck_common::stack::grow_to(table.stack_size(), || {
                    Self::write_append(batch, transaction, commit_state, table, *start_row, *count)
                })?,
                UndoEntry::Delete { table, record } => {
                    batch.switch_table(table.info())?;
                    batch.delete(&record.row_ids())?;
                }
                UndoEntry::Update {
                    table,
                    column_index,
                    registration,
                } => {
                    let Some(chunk) = registration.segment.wal_update(
                        registration.vector_index,
                        &registration.version,
                        registration.row_group_start,
                    )?
                    else {
                        continue;
                    };
                    batch.switch_table(table.info())?;
                    let path: Vec<u64> = std::iter::once(*column_index)
                        .chain(registration.column_path.iter().copied())
                        .map(|index| index as u64)
                        .collect();
                    batch.update(&path, &chunk)?;
                }
                UndoEntry::Sequence(value) => {
                    batch.sequence_value(
                        &value.schema,
                        &value.name,
                        value.usage_count,
                        value.counter,
                        value.last_value,
                    )?;
                }
            }
        }
        Ok(())
    }

    /// Logs the rows `start_row..start_row + count` appended to `table`
    /// (`DataTable::WriteToLog`): first the row groups an optimistic write stored, whose
    /// blocks the WAL refers to from now on, then the other rows.
    fn write_append(
        batch: &mut WalBatch,
        transaction: &Transaction,
        commit_state: &StorageCommitState,
        table: &Arc<DataTable>,
        mut start_row: u64,
        mut count: u64,
    ) -> Result<()> {
        batch.use_table(table.info())?;
        if let Some((written, data)) = commit_state.row_group_data(table, start_row) {
            batch.row_group_data(data)?;
            if let Some(manager) = table.io().file_block_manager() {
                for block in data.block_ids() {
                    manager.mark_block_as_checkpointed(block);
                }
            }
            if written > count {
                return Err(roastedduck_common::Error::internal(format!(
                    "Optimistically written count cannot exceed actual count (got {written}, but expected count is {count})"
                )));
            }
            start_row += written;
            count -= written;
        }
        if count == 0 {
            return Ok(());
        }
        table.scan_table_segment(
            transaction.snapshot(table.database()),
            start_row,
            count,
            |chunk| batch.insert(chunk),
        )
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// What a committed log changed in each database, for [`UndoBuffer::cleanup`]: a DuckDB
    /// transaction has an undo buffer per database. Changes with nothing to clean up are left
    /// out.
    pub fn split_by_database(self) -> Vec<(DatabaseId, Self)> {
        let mut parts: Vec<(DatabaseId, Self)> = Vec::new();
        for entry in self.entries {
            let Some(database) = entry.database() else {
                continue;
            };
            match parts.iter_mut().find(|(other, _)| *other == database) {
                Some((_, part)) => part.push(entry),
                None => parts.push((
                    database,
                    Self {
                        entries: vec![entry],
                        ..Self::default()
                    },
                )),
            }
        }
        parts
    }

    /// `UndoBuffer::GetProperties`.
    pub fn properties(&self) -> UndoProperties {
        let mut properties = UndoProperties::default();
        for entry in &self.entries {
            let temporary = entry.is_temporary();
            let size = if temporary {
                &mut properties.temporary_size
            } else {
                &mut properties.estimated_size
            };
            let payload = match entry {
                UndoEntry::Catalog(change) => {
                    properties.has_temporary_changes |= temporary;
                    let changes_database = change.changes_database();
                    properties.has_catalog_changes |= changes_database;
                    properties.has_dropped_entries |= changes_database && change.is_drop();
                    *size += change.estimated_size();
                    CATALOG_ENTRY_SIZE
                }
                UndoEntry::Delete { table, record, .. } => {
                    properties.has_deletes |= !temporary;
                    properties.has_index_deletes |= !temporary && table.has_indexes();
                    match &record.rows {
                        // Consecutive deletes store no rows, but log a row id each.
                        DeletedRows::Consecutive(count) => {
                            *size += 8 * *count as u64;
                            DELETE_INFO_SIZE
                        }
                        DeletedRows::Rows(rows) => DELETE_INFO_SIZE + 2 * rows.len() as u64,
                    }
                }
                UndoEntry::Update { registration, .. } => {
                    properties.has_temporary_changes |= temporary;
                    properties.has_updates |= !temporary;
                    // `UpdateInfo::GetAllocSize`: a `sel_t` and a value per row of a vector.
                    update_info_size(registration.segment.type_size(), STANDARD_VECTOR_SIZE)
                }
                UndoEntry::Append { .. } => APPEND_INFO_SIZE,
                UndoEntry::Sequence(_) => SEQUENCE_VALUE_SIZE,
            };
            *size += undo_entry_size(payload);
        }
        properties
    }

    /// Checks every catalog change before anything is committed (see
    /// [`CatalogUndo::verify_commit`]).
    pub fn verify_commit(&self, transaction: &Transaction) -> Result<()> {
        for entry in &self.entries {
            if let UndoEntry::Catalog(change) = entry {
                change.verify_commit(transaction)?;
            }
        }
        Ok(())
    }

    /// Remember how far the commit ran, including when it succeeds but
    /// the subsequent WAL flush fails.
    pub fn commit(&mut self, commit_id: u64, transaction: &Transaction, others_active: bool) -> Result<()> {
        let removal = if others_active {
            IndexRemovalType::MainIndex
        } else {
            IndexRemovalType::MainIndexOnly
        };
        for entry in &self.entries {
            Self::commit_entry(entry, commit_id, transaction, removal)?;
            self.applied += 1;
        }
        Ok(())
    }

    pub fn finalize_commit(&self, commit_id: u64) {
        for entry in &self.entries {
            if let UndoEntry::Catalog(change) = entry {
                change.finalize_commit(commit_id);
            }
        }
    }

    fn commit_entry(
        entry: &UndoEntry,
        commit_id: u64,
        transaction: &Transaction,
        removal: IndexRemovalType,
    ) -> Result<()> {
        match entry {
            UndoEntry::Catalog(change) => change.commit(commit_id),
            UndoEntry::Append {
                table,
                start_row,
                count,
            } => {
                table.check_main_table_for_commit(transaction.snapshot(table.database()))?;
                table.commit_append(commit_id, *start_row, *count);
            }
            UndoEntry::Delete { table, record } => {
                table.check_main_table_for_commit(transaction.snapshot(table.database()))?;
                record
                    .version_info
                    .commit_delete(record.vector_index, commit_id, &record.rows);
                table
                    .remove_from_indexes(&record.row_ids(), removal)
                    .map_err(|e| {
                        roastedduck_common::Error::new_bytes(
                            roastedduck_common::ErrorKind::Fatal,
                            e.raw_message_bytes().to_vec(),
                        )
                    })?;
            }
            UndoEntry::Update {
                table, registration, ..
            } => {
                table.check_main_table_for_commit(transaction.snapshot(table.database()))?;
                registration.version.set(commit_id);
            }
            UndoEntry::Sequence(_) => {}
        }
        Ok(())
    }

    fn revert_entry(entry: &UndoEntry, transaction_id: u64, removal: IndexRemovalType) -> Result<()> {
        match entry {
            UndoEntry::Catalog(change) => change.revert_commit(transaction_id),
            // Rollback below removes the append and its index keys once.
            UndoEntry::Append { .. } | UndoEntry::Sequence(_) => {}
            UndoEntry::Delete { table, record } => {
                record
                    .version_info
                    .commit_delete(record.vector_index, transaction_id, &record.rows);
                table.remove_from_indexes(&record.row_ids(), removal)?;
            }
            UndoEntry::Update { registration, .. } => registration.version.set(transaction_id),
        }
        Ok(())
    }

    /// Undoes every entry, newest first (`UndoBuffer::Rollback`).
    pub fn rollback(&self, transaction_id: u64, others_active: bool) -> Result<()> {
        let removal = if others_active {
            IndexRemovalType::RevertMainIndex
        } else {
            IndexRemovalType::RevertMainIndexOnly
        };
        // An indexed UPDATE appends its replacement after deleting the
        // original. Remove the replacement before restoring the old key.
        for (index, entry) in self.entries.iter().enumerate().rev() {
            if index < self.applied {
                Self::revert_entry(entry, transaction_id, removal)?;
            }
            match entry {
                UndoEntry::Catalog(change) => change.rollback(),
                UndoEntry::Append {
                    table,
                    start_row,
                    count,
                } => table.revert_append(*start_row, *count)?,
                UndoEntry::Delete { record, .. } => {
                    record
                        .version_info
                        .commit_delete(record.vector_index, NOT_DELETED_ID, &record.rows);
                }
                UndoEntry::Update { registration, .. } => {
                    registration
                        .segment
                        .rollback_update(registration.vector_index, &registration.version)?;
                }
                UndoEntry::Sequence(_) => {}
            }
        }
        Ok(())
    }

    /// Releases versions once no active transaction needs them (`UndoBuffer::Cleanup`).
    pub fn cleanup(&self, lowest_active_transaction: u64) {
        for entry in &self.entries {
            match entry {
                UndoEntry::Catalog(change) => change.cleanup(),
                UndoEntry::Append {
                    table,
                    start_row,
                    count,
                } => table.cleanup_append(lowest_active_transaction, *start_row, *count),
                UndoEntry::Update { registration, .. } => {
                    registration
                        .segment
                        .cleanup_update(registration.vector_index, &registration.version);
                }
                UndoEntry::Delete { table, record } => {
                    // Older transactions no longer need the deleted rows' keys. Failures
                    // only leave stale entries in the side index, which scans tolerate.
                    let _ = table.remove_from_indexes(&record.row_ids(), IndexRemovalType::DeletedRowsInUse);
                }
                UndoEntry::Sequence(_) => {}
            }
        }
    }
}
