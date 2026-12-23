//! Transactions (DuckDB's `DuckTransaction` and `DuckTransactionManager`).
//!
//! Start times and commit ids come from one counter, so a version is visible to a
//! transaction if it was committed before the transaction started (`id < start_time`) or
//! written by the transaction itself (`id == transaction_id`). Uncommitted versions carry
//! transaction ids, which are above every timestamp.
//!
//! A commit first flushes the transaction-local storage into the tables (which can fail,
//! e.g. on a constraint violation, and then rolls back), then stamps every undo entry
//! with the commit id. Committed undo logs are kept until no running transaction can
//! need the versions they replaced, and are then cleaned up.

mod local_storage;
mod participant;
mod undo;

pub use local_storage::{LocalStorage, LocalTableStorage};
pub use participant::TransactionParticipant;
pub use undo::{CatalogUndo, UndoProperties};
pub(crate) use undo::{SequenceValue, UndoBuffer, UndoEntry, update_info_size};

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use roastedduck_common::profiling::{metric, start_timer};
use roastedduck_common::{ByteString, Error, ErrorKind, Result};

use crate::data_table::DataTable;
use crate::table::{DeleteRecord, UpdateRecord};
use crate::wal::{StorageCommitState, WalGuard, WriteAheadLog};

/// The checkpoint a commit runs instead of logging its changes to the WAL (DuckDB's
/// `skip_wal_write_due_to_checkpoint`, see [`TransactionManager::commit_checkpointing`]),
/// called with the WAL lock the commit holds.
pub type CommitCheckpoint<'a> = Box<dyn FnOnce(&mut WalGuard<'_>) -> Result<()> + 'a>;

/// Transaction ids start here; anything below is a timestamp (`TRANSACTION_ID_START`).
pub const TRANSACTION_ID_START: u64 = 4_611_686_018_427_388_000;
/// Larger than every transaction id (`MAX_TRANSACTION_ID`).
pub const MAX_TRANSACTION_ID: u64 = u64::MAX;
/// The delete id of rows that are not deleted (`NOT_DELETED_ID`).
pub const NOT_DELETED_ID: u64 = u64::MAX - 1;

/// The identity of a transaction as seen by version checks (DuckDB's
/// `TransactionData`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TransactionData {
    pub transaction_id: u64,
    pub start_time: u64,
}

impl TransactionData {
    pub const fn new(transaction_id: u64, start_time: u64) -> Self {
        Self {
            transaction_id,
            start_time,
        }
    }

    /// Sees every committed version and nothing uncommitted.
    pub const fn latest_committed() -> Self {
        Self::new(MAX_TRANSACTION_ID, TRANSACTION_ID_START - 1)
    }

    /// The identity used for transaction-local storage: deletes and updates there are
    /// final immediately.
    pub const fn local() -> Self {
        Self::new(0, 0)
    }
}

/// The database a transaction writes to: its name, its WAL and the address of its locks.
type ModifiedDatabase = (roastedduck_common::ByteString, Option<Arc<WriteAheadLog>>, usize);

/// A write carries its visibility snapshot and, for an update to
/// committed rows, the transaction that owns the undo allocation.
#[derive(Clone, Copy, Debug)]
pub struct UpdateContext<'a> {
    pub(crate) data: TransactionData,
    pub(crate) owner: Option<&'a Transaction>,
}

impl From<TransactionData> for UpdateContext<'_> {
    fn from(data: TransactionData) -> Self {
        Self { data, owner: None }
    }
}

impl<'a> From<&'a Transaction> for UpdateContext<'a> {
    fn from(owner: &'a Transaction) -> Self {
        Self {
            data: owner.data(),
            owner: Some(owner),
        }
    }
}

/// A running transaction: its identity, undo log and transaction-local storage.
#[derive(Debug)]
pub struct Transaction {
    participants: participant::Participants,
    /// Commit timestamps below this are visible.
    pub start_time: u64,
    /// Versions written by this transaction carry this id until commit.
    pub transaction_id: u64,
    commit_id: AtomicU64,
    undo: Mutex<UndoBuffer>,
    local_storage: Arc<LocalStorage>,
    /// The attached database the transaction writes to, its WAL and the address of its
    /// locks, which tells it apart from a database attached under its name since
    /// (`MetaTransaction::modified_database`).
    modified_database: Mutex<Option<ModifiedDatabase>>,
    /// The attached databases the transaction looked into (DuckDB's `MetaTransaction`
    /// has a transaction of each), by lower-cased name; shared with the manager's list of
    /// running transactions.
    accessed_databases: Arc<Mutex<Vec<roastedduck_common::ByteString>>>,
    /// The shared hold of the written database's checkpoint lock, until the transaction
    /// ends (`DuckTransaction::write_lock`).
    checkpoint_guard: Mutex<Option<crate::checkpoint_lock::SharedCheckpointGuard>>,
    /// The shared hold of the vacuum lock of a transaction that inserts or deletes rows.
    vacuum_guard: Mutex<Option<crate::checkpoint_lock::SharedCheckpointGuard>>,
    /// Visibility bounds shared with the manager that started this transaction.
    visibility: Option<Arc<VisibilityBounds>>,
}

impl Transaction {
    fn new(start_time: u64, transaction_id: u64) -> Self {
        Self {
            participants: participant::Participants::default(),
            start_time,
            transaction_id,
            commit_id: AtomicU64::new(0),
            undo: Mutex::default(),
            local_storage: Arc::default(),
            modified_database: Mutex::new(None),
            accessed_databases: Arc::default(),
            checkpoint_guard: Mutex::new(None),
            vacuum_guard: Mutex::new(None),
            visibility: None,
        }
    }

    /// The number of the transaction, counted from the first one of the database instance
    /// (`MetaTransaction::global_transaction_id`).
    pub const fn number(&self) -> u64 {
        self.transaction_id.saturating_sub(TRANSACTION_ID_START)
    }

    /// Include our own changes and all commits through the start of this
    /// rewrite. A new physical column cannot inherit the old update chains.
    pub(crate) fn rewrite_snapshot(&self) -> TransactionData {
        let bound = self.visibility.as_ref().map_or(self.start_time, |bounds| {
            bounds.last_commit.load(Ordering::Acquire) + 1
        });
        TransactionData::new(self.transaction_id, bound)
    }

    /// The versions any running transaction may still see (DuckDB's
    /// `TransactionData(LowestActiveId(), LowestActiveStart())` of
    /// `TABLE_SCAN_OMIT_PERMANENTLY_DELETED`); the latest committed rows without a
    /// transaction manager.
    pub fn oldest_active_snapshot(&self) -> TransactionData {
        match &self.visibility {
            Some(lowest) => TransactionData::new(
                lowest.id.load(Ordering::Acquire),
                lowest.start.load(Ordering::Acquire),
            ),
            None => TransactionData::latest_committed(),
        }
    }

    /// The checkpoint lock of the database the transaction writes to (`locks`), taken
    /// exclusively if nobody else holds it: upgraded from the transaction's shared hold if
    /// it has one (`DuckTransaction::TryGetCheckpointLock`).
    pub fn try_checkpoint_lock(
        &self,
        locks: &crate::checkpoint_lock::DatabaseLocks,
    ) -> Option<crate::checkpoint_lock::ExclusiveCheckpointGuard> {
        let shared = self
            .checkpoint_guard
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match &*shared {
            Some(shared) => locks.checkpoint.try_upgrade(shared),
            None => locks.checkpoint.try_exclusive(),
        }
    }

    /// Whether the transaction updated rows or changed the catalog, even if the updated rows
    /// were deleted and inserted again.
    fn holds_checkpoint_lock(&self) -> bool {
        self.checkpoint_guard
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// Releases the checkpoint lock when the transaction ends.
    fn release_checkpoint_lock(&self) {
        self.checkpoint_guard
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        self.vacuum_guard
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }

    /// Records that the transaction writes to the database `name`, whose commits are
    /// logged to `wal` (`MetaTransaction::ModifyDatabase`). A transaction writes to one
    /// attached database only.
    /// With `checkpoint_lock` (updates and catalog changes, DuckDB's
    /// `SetModifications`), the database's checkpoint lock is held shared until the
    /// transaction ends.
    ///
    /// With `vacuum_lock` (inserts and deletes), the database's vacuum lock is held shared
    /// until the transaction ends, so that no checkpoint moves row ids under it.
    pub fn modify_database(
        &self,
        name: impl AsRef<[u8]>,
        wal: Option<&Arc<WriteAheadLog>>,
        locks: &crate::checkpoint_lock::DatabaseLocks,
        checkpoint_lock: bool,
        vacuum_lock: bool,
    ) -> Result<()> {
        let name = name.as_ref();
        // The database is told apart by its locks, not its name: another database may have
        // taken the name of the one the transaction writes to.
        let identity = std::ptr::from_ref(locks) as usize;
        let mut modified = self
            .modified_database
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match &*modified {
            None => {
                *modified = Some((name.into(), wal.cloned(), identity));
            }
            Some((_, _, current)) if *current == identity => {}
            Some((current, _, _)) => Err(Error::new_bytes(
                roastedduck_common::ErrorKind::Transaction,
                roastedduck_common::byte_format!(
                    "Attempting to write to database \"{name}\" in a transaction that has already modified database \"{current}\" - a single transaction can only write to a single attached database."
                ),
            ))?,
        }
        drop(modified);
        if checkpoint_lock {
            let mut guard = self
                .checkpoint_guard
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if guard.is_none() {
                // Waits while a checkpoint replaces the table data.
                *guard = Some(locks.checkpoint.shared());
            }
        }
        if vacuum_lock {
            let mut guard = self.vacuum_guard.lock().unwrap_or_else(PoisonError::into_inner);
            if guard.is_none() {
                *guard = Some(locks.vacuum.shared());
            }
        }
        Ok(())
    }

    /// Records that the transaction looked into database `name`
    /// (`MetaTransaction::GetTransaction`).
    pub fn access_database(&self, name: impl AsRef<[u8]>) {
        let name = name.as_ref();
        let mut accessed = self
            .accessed_databases
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !accessed
            .iter()
            .any(|accessed| accessed.eq_ignore_ascii_case(name))
        {
            accessed.push(name.to_ascii_lowercase().into());
        }
    }

    /// Whether the transaction looked into or wrote to database `name`
    /// (`MetaTransaction::TryGetTransaction`).
    pub fn has_accessed_database(&self, name: impl AsRef<[u8]>) -> bool {
        let name = name.as_ref();
        self.accessed_databases
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|accessed| accessed.eq_ignore_ascii_case(name))
            || self
                .modified_database()
                .is_some_and(|modified| modified.eq_ignore_ascii_case(name))
    }

    /// The database the transaction writes to (`MetaTransaction::ModifiedDatabase`).
    pub fn modified_database(&self) -> Option<roastedduck_common::ByteString> {
        self.modified_database
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|(name, _, _)| name.clone())
    }

    /// The WAL the transaction's commit is logged to.
    fn wal(&self) -> Option<Arc<WriteAheadLog>> {
        self.modified_database
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .and_then(|(_, wal, _)| wal.clone())
    }

    /// A read-only view used for internal lookups: sees every committed version.
    pub fn system() -> Self {
        Self::new(TRANSACTION_ID_START - 1, MAX_TRANSACTION_ID)
    }

    /// The transaction's identity for version checks.
    pub fn data(&self) -> TransactionData {
        TransactionData::new(self.transaction_id, self.start_time)
    }

    /// One engine-owned remote transaction per attached catalog. The factory runs
    /// only once; failed acquisition does not install an unusable participant.
    pub fn participant(
        &self,
        name: &[u8],
        create: impl FnOnce() -> Result<Arc<dyn TransactionParticipant>>,
    ) -> Result<Arc<dyn TransactionParticipant>> {
        self.access_database(name);
        self.participants.get_or_create(name, create)
    }

    /// Whether the transaction has a part in the catalog `name` of another system.
    pub fn has_participant(&self, name: &[u8]) -> bool {
        self.participants.contains(name)
    }

    pub fn rollback_participants(&self) -> Result<()> {
        self.participants.rollback()
    }

    /// The commit id once committed, 0 before.
    pub fn commit_id(&self) -> u64 {
        self.commit_id.load(Ordering::Acquire)
    }

    fn undo(&self) -> MutexGuard<'_, UndoBuffer> {
        self.undo.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records a catalog change in the undo log (`PushCatalogEntry`).
    pub fn push_catalog_undo(&self, change: Box<dyn CatalogUndo>) {
        self.undo().push(UndoEntry::Catalog(change));
    }

    pub(crate) fn push_append(&self, table: Arc<DataTable>, start_row: u64, count: u64) {
        self.undo().push(UndoEntry::Append {
            table,
            start_row,
            count,
        });
    }

    pub(crate) fn push_deletes(&self, table: &Arc<DataTable>, records: Vec<DeleteRecord>) {
        let mut undo = self.undo();
        for record in records {
            undo.push(UndoEntry::Delete {
                table: Arc::clone(table),
                record,
            });
        }
    }

    pub(crate) fn reserve_update(
        &self,
        manager: &roastedduck_buffer::BufferManager,
        type_size: usize,
    ) -> Result<crate::table::update_segment::UpdatePin> {
        self.undo().reserve_update(manager, type_size)
    }

    pub(crate) fn push_updates(&self, table: &Arc<DataTable>, records: Vec<UpdateRecord>) {
        let mut undo = self.undo();
        for record in records {
            undo.push(UndoEntry::Update {
                table: Arc::clone(table),
                column_index: record.column_index,
                registration: record.registration,
            });
        }
    }

    /// Records that the transaction took a value from the sequence identified by `key`
    /// (any address unique to the sequence while it exists); the sequence's state after
    /// the transaction is logged at commit (`DuckTransaction::PushSequenceUsage`).
    pub fn push_sequence_usage(
        &self,
        key: usize,
        schema: &roastedduck_ast::SchemaKey,
        name: impl AsRef<[u8]>,
        usage_count: u64,
        counter: i64,
        last_value: Option<i64>,
    ) {
        let name = name.as_ref();
        self.undo().push_sequence_value(
            key,
            SequenceValue {
                schema: schema.clone(),
                name: name.into(),
                usage_count,
                counter,
                last_value,
            },
        );
    }

    /// The transaction-local storage (DuckDB's `LocalStorage`).
    pub fn local_storage(&self) -> &LocalStorage {
        &self.local_storage
    }

    /// A shared handle to the transaction-local storage.
    pub(crate) fn local_storage_arc(&self) -> Arc<LocalStorage> {
        Arc::clone(&self.local_storage)
    }

    /// Whether the transaction changed anything (`ChangesMade`).
    pub fn changes_made(&self) -> bool {
        !self.undo().is_empty() || self.local_storage.changes_made()
    }

    /// What the undo log contains, with the estimated size of the transaction-local rows
    /// (`DuckTransaction::GetUndoProperties`).
    pub fn undo_properties(&self) -> UndoProperties {
        let mut properties = self.undo().properties();
        self.local_storage.add_estimates(&mut properties);
        properties
    }
}

/// A committed undo log waiting until no transaction needs the versions it replaced.
#[derive(Debug)]
struct CommittedUndo {
    commit_id: u64,
    undo: UndoBuffer,
    /// Whether the transaction updated rows (possibly by deleting them from a table with
    /// indexes and inserting them again) or changed the catalog: DuckDB keeps such a
    /// `DuckTransaction`, and with it its shared checkpoint lock, in
    /// `recently_committed_transactions` until no running transaction needs the older
    /// versions, which blocks checkpoints.
    blocks_checkpoint: bool,
    /// The same for the temporary database, whose changes are not in `blocks_checkpoint`.
    blocks_temporary_checkpoint: bool,
    /// The database the transaction wrote to; every attached database has its own
    /// recently committed transactions in DuckDB. `None` blocks every checkpoint.
    database: Option<roastedduck_common::ByteString>,
}

/// A running transaction as its manager sees it.
#[derive(Debug)]
struct ActiveTransaction {
    id: u64,
    start: u64,
    /// The databases it looked into (its `accessed_databases`): in DuckDB it runs in the
    /// transaction manager of each of them only.
    databases: Arc<Mutex<Vec<roastedduck_common::ByteString>>>,
}

impl ActiveTransaction {
    fn accessed(&self, database: impl AsRef<[u8]>) -> bool {
        let database = database.as_ref();
        self.databases
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|accessed| accessed.eq_ignore_ascii_case(database))
    }
}

#[derive(Debug)]
struct ManagerState {
    /// The next start timestamp / commit id.
    current_start_timestamp: u64,
    current_transaction_id: u64,
    /// Every running transaction.
    active: Vec<ActiveTransaction>,
    /// Ordered by commit id.
    recently_committed: VecDeque<CommittedUndo>,
}

/// Whether a database instance or an attached database can still be used (DuckDB's
/// `ValidChecker`): invalidated, with the reason, after a failure it cannot recover from.
#[derive(Debug, Default)]
pub struct ValidChecker {
    message: Mutex<Option<ByteString>>,
}

impl ValidChecker {
    /// `Invalidate`.
    pub fn invalidate(&self, message: impl Into<ByteString>) {
        *self.message.lock().unwrap_or_else(PoisonError::into_inner) = Some(message.into());
    }

    /// The reason the object was invalidated, if it was (`IsInvalidated` and
    /// `InvalidatedMessage`).
    pub fn invalidated(&self) -> Option<ByteString> {
        self.message
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Hands out timestamps and transaction ids, and commits, rolls back and cleans up
/// transactions (DuckDB's `DuckTransactionManager`).
#[derive(Debug)]
pub struct TransactionManager {
    validity: Arc<ValidChecker>,
    force_flush_append_failure: AtomicBool,
    state: Mutex<ManagerState>,
    visibility: Arc<VisibilityBounds>,
    /// Commits and rollbacks cleaning up undo logs no transaction needs any more. DuckDB
    /// keeps a transaction, and with it its locks, until it is cleaned up; here its
    /// versions (update chains) are still in place while this is non-zero.
    cleanups: AtomicUsize,
    /// `debug_force_commit_failure`: commits fail after their changes were applied and
    /// logged, and are reverted (`DuckTransaction::Commit`).
    force_commit_failure: AtomicBool,
    /// `debug_force_commit_revert_failure`: reverting a failed commit fails too, which
    /// invalidates the database.
    force_commit_revert_failure: AtomicBool,
}

/// The oldest live snapshot and the latest successful commit. ALTER rewrites
/// need the latter even when the current transaction has an older snapshot.
#[derive(Debug)]
struct VisibilityBounds {
    last_commit: AtomicU64,
    start: AtomicU64,
    id: AtomicU64,
}

impl Default for TransactionManager {
    fn default() -> Self {
        Self {
            validity: Arc::default(),
            force_flush_append_failure: AtomicBool::new(false),
            state: Mutex::new(ManagerState {
                current_start_timestamp: 2,
                current_transaction_id: TRANSACTION_ID_START,
                active: Vec::new(),
                recently_committed: VecDeque::new(),
            }),
            visibility: Arc::new(VisibilityBounds {
                start: AtomicU64::new(MAX_TRANSACTION_ID),
                id: AtomicU64::new(TRANSACTION_ID_START),
                last_commit: AtomicU64::new(0),
            }),
            cleanups: AtomicUsize::new(0),
            force_commit_failure: AtomicBool::new(false),
            force_commit_revert_failure: AtomicBool::new(false),
        }
    }
}

impl TransactionManager {
    fn lock(&self) -> MutexGuard<'_, ManagerState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Logs the undo log of `transaction` to `wal`, whose lock the caller holds, and
    /// stamps it with `commit_id`, so that a checkpoint sees either both or neither
    /// (`DuckTransaction::WriteToWAL` + `UndoBuffer::Commit`). The commit becomes the last
    /// one before the WAL lock is released, so that a checkpoint starting later includes
    /// it (`last_commit`). Only a successfully stamped commit gets a WAL flush marker.
    /// Without a WAL, or with `skip_wal`, nothing is logged.
    ///
    /// The transaction-local rows reach their tables first (`LocalStorage::Commit`), then
    /// the catalog changes are checked against what other transactions committed
    /// (`VerifyExistenceOfDependency`, `CommitDrop`, which DuckDB runs while it stamps the
    /// undo buffer), as in `DuckTransaction::Commit`: a failure of the first wins. A failed
    /// check reverts the appended rows with the rest of the transaction.
    fn log_and_commit(
        &self,
        transaction: &Transaction,
        commit_id: u64,
        others_active: bool,
        wal: Option<(&Arc<WriteAheadLog>, &mut WalGuard<'_>)>,
        skip_wal: bool,
    ) -> Result<()> {
        let wal = wal.filter(|_| !skip_wal);
        let mut commit_state = StorageCommitState::default();
        // `DuckTransaction::WriteToWAL`: only a commit that is logged is timed.
        let commit_timer = wal
            .is_some()
            .then(|| start_timer(metric::STORAGE_COMMIT_LOCAL_STORAGE_LATENCY));
        let force_flush =
            self.force_flush_append_failure.load(Ordering::Acquire) && Self::user_database(transaction);
        transaction.local_storage.commit(
            transaction,
            wal.is_some().then_some(&mut commit_state),
            &self.validity,
            force_flush,
        )?;
        drop(commit_timer);
        let mut undo = transaction.undo();
        undo.verify_commit(transaction.start_time)?;
        if !undo.is_empty() {
            let force_failure = self.forces_commit_failure(transaction);
            let stamp = |undo: &mut UndoBuffer| -> Result<()> {
                undo.commit(commit_id, transaction.data(), others_active)?;
                if force_failure {
                    return Err(forced_commit_failure());
                }
                Ok(())
            };
            if let Some((wal, guard)) = wal {
                let mut timer = start_timer(metric::STORAGE_WRITE_TO_WAL_LATENCY);
                // Optimistically written blocks must be durable before
                // the first WAL bytes referencing them reach disk.
                if commit_state.has_row_group_data() {
                    wal.block_manager().file_sync()?;
                }
                guard.write_transaction(|batch| {
                    undo.write_to_wal(batch, transaction.data(), &commit_state)?;
                    timer.end();
                    stamp(&mut undo)?;
                    timer = start_timer(metric::STORAGE_WRITE_TO_WAL_LATENCY);
                    Ok(())
                })?;
                timer.end();
            } else {
                stamp(&mut undo)?;
            }
            undo.finalize_commit(commit_id);
        }
        self.visibility.last_commit.store(commit_id, Ordering::Release);
        Ok(())
    }

    /// Shared with the database so a failed flush also prevents checkpoints
    /// on other connections and on close.
    pub fn validity(&self) -> Arc<ValidChecker> {
        Arc::clone(&self.validity)
    }

    pub fn set_flush_append_failure(&self, enabled: bool) {
        self.force_flush_append_failure.store(enabled, Ordering::Release);
    }

    /// `debug_force_commit_failure` and `debug_force_commit_revert_failure`.
    pub fn set_commit_failure_injection(&self, commit: Option<bool>, revert: Option<bool>) {
        if let Some(commit) = commit {
            self.force_commit_failure.store(commit, Ordering::Release);
        }
        if let Some(revert) = revert {
            self.force_commit_revert_failure.store(revert, Ordering::Release);
        }
    }

    /// Whether `debug_force_commit_failure` fails the commit of `transaction`: one that
    /// changed a database other than the system and temporary ones.
    fn forces_commit_failure(&self, transaction: &Transaction) -> bool {
        self.force_commit_failure.load(Ordering::Acquire) && Self::user_database(transaction)
    }

    fn user_database(transaction: &Transaction) -> bool {
        transaction.modified_database().is_none_or(|database| {
            !database.as_bytes().eq_ignore_ascii_case(b"temp")
                && !database.as_bytes().eq_ignore_ascii_case(b"system")
        })
    }

    /// Starts a transaction (`StartTransaction`).
    pub fn begin(&self) -> Transaction {
        let mut state = self.lock();
        let start_time = state.current_start_timestamp;
        state.current_start_timestamp += 1;
        let transaction_id = state.current_transaction_id;
        state.current_transaction_id += 1;
        if state.active.is_empty() {
            self.visibility.start.store(start_time, Ordering::Release);
            self.visibility.id.store(transaction_id, Ordering::Release);
        }
        let mut transaction = Transaction::new(start_time, transaction_id);
        state.active.push(ActiveTransaction {
            id: transaction_id,
            start: start_time,
            databases: Arc::clone(&transaction.accessed_databases),
        });
        transaction.visibility = Some(Arc::clone(&self.visibility));
        transaction
    }

    /// The start time of the oldest running transaction (`LowestActiveStart`).
    pub fn lowest_active_start(&self) -> u64 {
        self.visibility.start.load(Ordering::Acquire)
    }

    /// The id of the oldest running transaction (`LowestActiveId`).
    pub fn lowest_active_id(&self) -> u64 {
        self.visibility.id.load(Ordering::Acquire)
    }

    /// The commit id of the last successful commit.
    pub fn last_commit(&self) -> u64 {
        self.visibility.last_commit.load(Ordering::Acquire)
    }

    /// Whether undo logs of committed transactions are being cleaned up: their update
    /// chains are still in place, which a checkpoint must not vacuum.
    pub fn cleanup_in_progress(&self) -> bool {
        self.cleanups.load(Ordering::Acquire) > 0
    }

    /// Cleans up the undo logs `remove_transaction` collected.
    fn run_cleanup(&self, cleanup: Vec<CleanupTask>) {
        for committed in cleanup {
            committed.undo.cleanup(committed.lowest_active_start);
        }
        self.cleanups.fetch_sub(1, Ordering::AcqRel);
    }

    /// Number of running transactions.
    pub fn active_count(&self) -> usize {
        self.lock().active.len()
    }

    /// Whether a committed transaction that updated rows or changed the catalog of
    /// `database` is kept for a running transaction other than `except` (by id), which in
    /// DuckDB holds the checkpoint lock shared until it is cleaned up
    /// (`recently_committed_transactions`).
    pub fn retains_changes(&self, except: u64, database: impl AsRef<[u8]>) -> bool {
        let database = database.as_ref();
        let state = self.lock();
        // DuckDB keeps a transaction manager per database: only the transactions that
        // looked into `database` run in its manager.
        let lowest_start = state
            .active
            .iter()
            .filter(|active| active.id != except && active.accessed(database))
            .map(|active| active.start)
            .min()
            .unwrap_or(TRANSACTION_ID_START);
        let temporary = database.eq_ignore_ascii_case(b"temp");
        state.recently_committed.iter().any(|committed| {
            let blocks = if temporary {
                committed.blocks_temporary_checkpoint
            } else {
                committed.blocks_checkpoint
                    && committed
                        .database
                        .as_deref()
                        .is_none_or(|written| written.eq_ignore_ascii_case(database))
            };
            blocks && committed.commit_id >= lowest_start
        })
    }

    /// Commits `transaction` (`CommitTransaction`). If flushing its local storage or
    /// stamping its versions fails, the transaction is rolled back and the error returned.
    pub fn commit(&self, transaction: &Transaction) -> Result<()> {
        self.commit_checkpointing(transaction, None)
    }

    /// [`TransactionManager::commit`] of a transaction whose commit triggers `checkpoint`
    /// (`CommitTransaction` with `skip_wal_write_due_to_checkpoint`): its changes are not
    /// logged, and the commit keeps the WAL lock until the checkpoint ran, so that no
    /// other transaction commits before the checkpoint made them durable. A transaction
    /// that updated rows or dropped catalog entries while others run cannot checkpoint
    /// (`GetCheckpointType`): its changes are logged, and `checkpoint` is not run. If the
    /// checkpoint fails, the commit stays done and its error is returned.
    pub fn commit_checkpointing(
        &self,
        transaction: &Transaction,
        checkpoint: Option<CommitCheckpoint<'_>>,
    ) -> Result<()> {
        // Remote I/O must not hold the native manager's global commit mutex.
        if let Err(error) = Self::participant_commit(transaction) {
            self.rollback(transaction);
            return Err(error);
        }
        let wal = transaction.wal();
        let mut state = self.lock();
        let commit_id = state.current_start_timestamp;
        state.current_start_timestamp += 1;
        transaction.commit_id.store(commit_id, Ordering::Release);
        // Deleted rows stay in a side index while other transactions may still see them.
        let others_active = state.active.len() > 1;
        let mut checkpoint = checkpoint.filter(|_| {
            let properties = transaction.undo().properties();
            !(others_active && (properties.has_updates || properties.has_dropped_entries))
        });
        let mut wal_guard = wal.as_ref().map(|wal| wal.lock());
        let result = self.log_and_commit(
            transaction,
            commit_id,
            others_active,
            wal.as_ref().zip(wal_guard.as_mut()),
            checkpoint.is_some(),
        );
        if checkpoint.is_none() {
            wal_guard = None;
        }
        let undo = std::mem::take(&mut *transaction.undo());
        let outcome = match result {
            Ok(()) => {
                if !undo.is_empty() {
                    let properties = undo.properties();
                    state.recently_committed.push_back(CommittedUndo {
                        commit_id,
                        undo,
                        blocks_checkpoint: properties.has_updates
                            || properties.has_catalog_changes
                            || (properties.has_index_deletes && transaction.holds_checkpoint_lock()),
                        blocks_temporary_checkpoint: properties.has_temporary_changes,
                        database: transaction.modified_database(),
                    });
                }
                Ok(())
            }
            Err(error) => {
                transaction.commit_id.store(0, Ordering::Release);
                let local = transaction.local_storage.rollback();
                let reverted = undo.rollback(transaction.transaction_id, others_active);
                let failure = if let Err(rollback_error) = local.and(reverted) {
                    Error::new(
                        ErrorKind::Fatal,
                        format!(
                            "Failed to rollback transaction. Cannot continue operation.\nOriginal Error: {}\nRollback Error: {}",
                            error.raw_message(),
                            rollback_error.raw_message()
                        ),
                    )
                } else if self.force_commit_revert_failure.load(Ordering::Acquire)
                    && transaction.modified_database().is_some()
                    && Self::user_database(transaction)
                {
                    Error::new(
                        ErrorKind::Fatal,
                        format!(
                            "Failed to revert transaction commit, database is in an undefined state. Original commit \
                             error: {}. RevertCommit error: Forced RevertCommit failure \
                             (debug_force_commit_revert_failure)",
                            error.raw_message()
                        ),
                    )
                } else {
                    error
                };
                if failure.kind() == ErrorKind::Fatal {
                    self.validity.invalidate(failure.raw_message_bytes());
                }
                Err(failure)
            }
        };
        if outcome.is_err() {
            checkpoint = None;
            wal_guard = None;
        }
        let cleanup = self.remove_transaction(&mut state, transaction.transaction_id);
        drop(state);
        transaction.release_checkpoint_lock();
        self.run_cleanup(cleanup);
        match (checkpoint, wal_guard.as_mut()) {
            (Some(checkpoint), Some(guard)) => checkpoint(guard),
            _ => outcome,
        }
    }

    /// Discards everything `transaction` did (`RollbackTransaction`).
    pub fn rollback(&self, transaction: &Transaction) {
        let _ = transaction.rollback_participants();
        let mut state = self.lock();
        let undo = std::mem::take(&mut *transaction.undo());
        // Rollback can require reading a spilled update page. If that
        // fails the shared data must not reach a checkpoint.
        let local = transaction.local_storage.rollback();
        let reverted = undo.rollback(transaction.transaction_id, false);
        if let Err(error) = local.and(reverted) {
            self.validity.invalidate(roastedduck_common::byte_format!(
                "Failed to rollback transaction: {}",
                error.raw_message_bytes()
            ));
        }
        let cleanup = self.remove_transaction(&mut state, transaction.transaction_id);
        drop(state);
        transaction.release_checkpoint_lock();
        self.run_cleanup(cleanup);
    }

    fn participant_commit(transaction: &Transaction) -> Result<()> {
        let writer = transaction.modified_database();
        transaction
            .participants
            .commit(writer.as_ref().map(roastedduck_common::ByteString::as_bytes))
    }

    /// Removes a finished transaction from the active list and collects the committed
    /// undo logs no running transaction needs any more (`RemoveTransaction`), to be
    /// cleaned up with [`TransactionManager::run_cleanup`].
    fn remove_transaction(&self, state: &mut ManagerState, transaction_id: u64) -> Vec<CleanupTask> {
        self.cleanups.fetch_add(1, Ordering::AcqRel);
        state.active.retain(|active| active.id != transaction_id);
        let lowest_start = state
            .active
            .iter()
            .map(|active| active.start)
            .min()
            .unwrap_or(TRANSACTION_ID_START);
        let lowest_id = state
            .active
            .iter()
            .map(|active| active.id)
            .min()
            .unwrap_or(MAX_TRANSACTION_ID);
        self.visibility.start.store(lowest_start, Ordering::Release);
        self.visibility.id.store(lowest_id, Ordering::Release);
        let mut cleanup = Vec::new();
        while state
            .recently_committed
            .front()
            .is_some_and(|committed| committed.commit_id < lowest_start)
        {
            if let Some(committed) = state.recently_committed.pop_front() {
                cleanup.push(CleanupTask {
                    undo: committed.undo,
                    lowest_active_start: lowest_start,
                });
            }
        }
        cleanup
    }
}

/// `debug_force_commit_failure`'s error.
fn forced_commit_failure() -> Error {
    Error::invalid_input("Forced commit failure (debug_force_commit_failure)")
}

/// An undo log to clean up with the lowest start time of the running transactions.
#[derive(Debug)]
struct CleanupTask {
    undo: UndoBuffer,
    lowest_active_start: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_and_ids_follow_duckdb() {
        let manager = TransactionManager::default();
        let t1 = manager.begin();
        assert_eq!((t1.start_time, t1.transaction_id), (2, TRANSACTION_ID_START));
        let t2 = manager.begin();
        assert_eq!(t2.start_time, 3);
        manager.commit(&t1).unwrap();
        assert_eq!(t1.commit_id(), 4);
        assert_eq!(manager.lowest_active_start(), 3);
        manager.rollback(&t2);
        assert_eq!(manager.active_count(), 0);
        assert_eq!(manager.lowest_active_start(), TRANSACTION_ID_START);
    }
}
