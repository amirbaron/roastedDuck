//! The storage of one table (DuckDB's `DataTable` and `DataTableInfo`).

mod index_build;
mod indexes;
mod optimistic;

pub use indexes::{BoundForeignKey, ForeignKeyKind, IndexRemap, RemappedRows, VacuumIndexStrategy};
pub use optimistic::{OptimisticCollection, PartialBlocks};

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

use roastedduck_buffer::{BlockManager, BufferManager};
use roastedduck_common::{Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};
use roastedduck_function::FunctionScheduler;
use roastedduck_types::vector_ops::copy_rows;
use roastedduck_types::{DataChunk, LogicalType, Vector};

use crate::checkpoint::pointers::PersistentCollectionData;
use crate::checkpoint_lock::CheckpointLock;
use crate::index::TableIndexList;
use crate::optimistic_data_writer::OptimisticWriteConfig;
use crate::single_file_block_manager::SingleFileBlockManager;
use crate::statistics::BaseStatistics;
use crate::table::variant_column_data::VariantShreddingConfig;
use crate::table::{
    CollectionScanState, FetchType, ParallelTableScanState, RowGroupCollection, RowGroupOrderOptions,
    ScanOptions, StorageIndex, TableAppendState, TableScanState,
};
use crate::table_filter::TableFilterSet;
use crate::transaction::{
    DatabaseId, LocalStorage, LocalTableStorage, Transaction, TransactionData, UpdateContext,
};
use crate::{DEFAULT_ROW_GROUP_SIZE, MAX_ROW_ID};

/// Where a table's blocks live (DuckDB's `TableIOManager`).
#[derive(Debug)]
pub struct TableIoManager {
    /// The database the tables belong to.
    database: std::sync::OnceLock<DatabaseId>,
    /// Only the connection's private catalog, distinct from a normal
    /// in-memory attachment.
    pub(crate) temporary: bool,
    buffer_manager: BufferManager,
    block_manager: Arc<dyn BlockManager>,
    row_group_size: u64,
    /// The storage version of the database (`StorageManager::GetStorageVersion`);
    /// in-memory databases use the latest.
    storage_version: roastedduck_serde::StorageVersion,
    /// The block manager of the database file; `None` for in-memory databases and
    /// temporary tables (`StorageManager::InMemory`, `DataTable::IsTemporary`).
    file: Option<Arc<SingleFileBlockManager>>,
    /// How appends to the tables are written to the database file before they commit.
    optimistic_write: Mutex<OptimisticWriteConfig>,
    /// How checkpoints shred VARIANT columns.
    variant_shredding: Mutex<VariantShreddingConfig>,
    /// The last commit the running checkpoint of the database includes, `u64::MAX` when
    /// none runs (`DuckTransactionManager::active_checkpoint`).
    active_checkpoint: AtomicU64,
    /// `vacuum_rebuild_indexes` of the database (`GetVacuumRebuildIndexThreshold`): tables
    /// with indexes of at most this many rows are vacuumed and their indexes rebuilt; 0
    /// keeps their row ids fixed.
    vacuum_rebuild_index_threshold: AtomicU64,
    /// The database's vacuum lock (`DuckTransactionManager::vacuum_lock`), which index
    /// scans hold shared while a vacuum may rebuild indexes.
    vacuum_lock: std::sync::OnceLock<Arc<CheckpointLock>>,
    /// The threads of the database, which checkpoints work on (`TaskScheduler::GetScheduler`).
    scheduler: std::sync::OnceLock<Arc<dyn FunctionScheduler>>,
}

impl TableIoManager {
    pub fn new(buffer_manager: BufferManager, block_manager: Arc<dyn BlockManager>) -> Self {
        Self::with_row_group_size(buffer_manager, block_manager, DEFAULT_ROW_GROUP_SIZE)
    }

    pub fn with_row_group_size(
        buffer_manager: BufferManager,
        block_manager: Arc<dyn BlockManager>,
        row_group_size: u64,
    ) -> Self {
        Self {
            database: std::sync::OnceLock::new(),
            temporary: false,
            buffer_manager,
            block_manager,
            row_group_size,
            storage_version: roastedduck_serde::StorageVersion::LATEST,
            file: None,
            optimistic_write: Mutex::default(),
            variant_shredding: Mutex::default(),
            active_checkpoint: AtomicU64::new(u64::MAX),
            vacuum_rebuild_index_threshold: AtomicU64::new(0),
            vacuum_lock: std::sync::OnceLock::new(),
            scheduler: std::sync::OnceLock::new(),
        }
    }

    /// The database the tables belong to: a transaction sees them as of its start there.
    pub fn database(&self) -> DatabaseId {
        *self.database.get_or_init(DatabaseId::unique)
    }

    /// Sets the database the tables belong to, before any of them is used.
    pub fn set_database(&self, database: DatabaseId) -> Result<()> {
        if *self.database.get_or_init(|| database) == database {
            Ok(())
        } else {
            Err(Error::internal("the tables belong to another database"))
        }
    }

    /// The threads checkpoints work on, if set.
    pub(crate) fn scheduler(&self) -> Option<&Arc<dyn FunctionScheduler>> {
        self.scheduler.get()
    }

    /// Makes checkpoints work on the threads of `scheduler`, for good.
    pub fn set_scheduler(&self, scheduler: Arc<dyn FunctionScheduler>) {
        self.scheduler.get_or_init(|| scheduler);
    }

    /// `vacuum_rebuild_indexes` of the database.
    pub fn vacuum_rebuild_index_threshold(&self) -> u64 {
        self.vacuum_rebuild_index_threshold.load(Ordering::Relaxed)
    }

    /// Sets `vacuum_rebuild_indexes` of the database, and its vacuum lock.
    pub fn set_vacuum_rebuild_index_threshold(&self, threshold: u64, vacuum_lock: &Arc<CheckpointLock>) {
        self.vacuum_rebuild_index_threshold
            .store(threshold, Ordering::Relaxed);
        let _ = self.vacuum_lock.set(Arc::clone(vacuum_lock));
    }

    /// Held by an index scan while it uses the row ids it found: with
    /// `vacuum_rebuild_indexes` set, a vacuum moves row ids and rebuilds the indexes, and
    /// from storage version v2.0.0 on it moves them and remaps the indexes; it waits for
    /// the scan (`TableScanState::vacuum_lock`). `None` when no vacuum can.
    pub fn index_scan_vacuum_guard(&self) -> Option<crate::checkpoint_lock::SharedCheckpointGuard> {
        if self.vacuum_rebuild_index_threshold() == 0 && !self.can_persist_row_id_gaps() {
            return None;
        }
        self.vacuum_lock.get().map(CheckpointLock::shared)
    }

    /// Whether the storage version keeps row-id gaps (`CanPersistRowIdGaps`, v2.0.0): a
    /// checkpoint drops deleted row groups without moving the row ids after them.
    pub fn can_persist_row_id_gaps(&self) -> bool {
        self.storage_version >= roastedduck_serde::StorageVersion::V2_0_0
    }

    /// The I/O manager of the tables of the database file of `block_manager`.
    pub fn for_file(
        buffer_manager: BufferManager,
        block_manager: Arc<SingleFileBlockManager>,
        row_group_size: u64,
    ) -> Self {
        let dyn_manager: Arc<dyn BlockManager> = Arc::clone(&block_manager) as Arc<dyn BlockManager>;
        let mut result = Self::with_row_group_size(buffer_manager, dyn_manager, row_group_size);
        result.storage_version = block_manager.storage_version();
        result.file = Some(block_manager);
        result
    }

    /// The storage version of the database (`StorageManager::GetStorageVersion`).
    pub fn storage_version(&self) -> roastedduck_serde::StorageVersion {
        self.storage_version
    }

    pub fn buffer_manager(&self) -> &BufferManager {
        &self.buffer_manager
    }

    pub fn block_manager(&self) -> &Arc<dyn BlockManager> {
        &self.block_manager
    }

    /// The block manager of the database file, unless the tables are in memory.
    pub fn file_block_manager(&self) -> Option<&Arc<SingleFileBlockManager>> {
        self.file.as_ref()
    }

    pub fn row_group_size(&self) -> u64 {
        self.row_group_size
    }

    /// The settings of optimistic writes.
    pub fn optimistic_write_config(&self) -> OptimisticWriteConfig {
        *self
            .optimistic_write
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Changes the settings of optimistic writes.
    pub fn set_optimistic_write_config(&self, config: OptimisticWriteConfig) {
        *self
            .optimistic_write
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = config;
    }

    /// How checkpoints shred VARIANT columns.
    pub fn variant_shredding_config(&self) -> VariantShreddingConfig {
        self.variant_shredding
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Changes how checkpoints shred VARIANT columns.
    pub fn set_variant_shredding_config(&self, config: VariantShreddingConfig) {
        *self
            .variant_shredding
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = config;
    }

    /// The last commit the running checkpoint of the database includes, if one runs
    /// (`GetActiveCheckpoint`).
    pub fn active_checkpoint(&self) -> Option<u64> {
        let checkpoint = self.active_checkpoint.load(Ordering::Acquire);
        (checkpoint != u64::MAX).then_some(checkpoint)
    }

    /// Records the running checkpoint, `None` once it ended (`GetNewCheckpointId` and
    /// `ResetCheckpointId`).
    pub fn set_active_checkpoint(&self, checkpoint: Option<u64>) {
        self.active_checkpoint
            .store(checkpoint.unwrap_or(u64::MAX), Ordering::Release);
    }
}

/// Shared information about a table (DuckDB's `DataTableInfo`).
#[derive(Debug)]
pub struct DataTableInfo {
    io: Arc<TableIoManager>,
    /// The key of the table's schema (its whole path in a nested schema).
    schema: RwLock<roastedduck_ast::SchemaKey>,
    table: RwLock<roastedduck_common::ByteString>,
    /// Metadata-only ALTERs can replace a catalog entry while keeping the
    /// same storage. Track the writer or commit timestamp for DML conflict checks.
    catalog_version: AtomicU64,
    /// The indexes, shared by every version of the table.
    indexes: TableIndexList,
    /// The storage versions recorded with the indexes read from the database file, until
    /// the indexes are built (`IndexStorageInfo::options`).
    stored_index_versions: Mutex<HashMap<roastedduck_common::ByteString, Option<u64>>>,
    /// Held shared by commits that append to the table or remove rows from its indexes,
    /// exclusively by a checkpoint while it writes the table (`checkpoint_lock`).
    checkpoint_lock: Arc<CheckpointLock>,
    /// The checkpoint the table was last appended to during, with the table's row group
    /// count when that happened: the checkpoint writes only those row groups
    /// (`last_seen_checkpoint` and `checkpoint_row_group_count`).
    checkpoint_row_groups: Mutex<Option<(u64, usize)>>,
}

impl DataTableInfo {
    pub fn new(
        io: Arc<TableIoManager>,
        schema: roastedduck_ast::SchemaKey,
        table: impl Into<roastedduck_common::ByteString>,
    ) -> Self {
        Self {
            io,
            schema: RwLock::new(schema),
            table: RwLock::new(table.into()),
            catalog_version: AtomicU64::new(0),
            indexes: TableIndexList::default(),
            stored_index_versions: Mutex::default(),
            checkpoint_lock: Arc::default(),
            checkpoint_row_groups: Mutex::default(),
        }
    }

    /// Return the old stamp so a catalog rollback can restore it.
    pub fn replace_catalog_version(&self, timestamp: u64) -> u64 {
        self.catalog_version.swap(timestamp, Ordering::AcqRel)
    }

    /// The lock a checkpoint holds exclusively while it writes the table.
    pub fn checkpoint_lock(&self) -> &Arc<CheckpointLock> {
        &self.checkpoint_lock
    }

    /// Whether an append to a table of `row_group_count` row groups must start a new row
    /// group because the checkpoint `checkpoint` runs, which writes the row groups that
    /// existed when it saw the first append (`AppendRequiresNewRowGroup`).
    pub(crate) fn append_requires_new_row_group(
        &self,
        row_group_count: usize,
        checkpoint: Option<u64>,
    ) -> bool {
        let Some(checkpoint) = checkpoint else {
            return false;
        };
        let mut seen = self
            .checkpoint_row_groups
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match *seen {
            // An append reverted since may have left no new row group.
            Some((last_seen, count)) if last_seen == checkpoint => row_group_count <= count,
            _ => {
                *seen = Some((checkpoint, row_group_count));
                true
            }
        }
    }

    /// The row groups checkpoint `checkpoint` writes, if the table was appended to while
    /// it ran (`CheckpointRowGroupCount`).
    pub fn checkpoint_row_group_count(&self, checkpoint: u64) -> Option<usize> {
        self.checkpoint_row_groups
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .filter(|&(last_seen, _)| last_seen == checkpoint)
            .map(|(_, count)| count)
    }

    /// Records the storage versions of the indexes read with the table.
    pub fn set_stored_index_versions(&self, versions: HashMap<roastedduck_common::ByteString, Option<u64>>) {
        *self
            .stored_index_versions
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = versions;
    }

    /// The storage version of index `name` (`ART::ART`): the one it was stored with
    /// (possibly none) when it is read from the file, else `new_index_version`. A stored
    /// version is used once.
    pub(crate) fn index_storage_version(
        &self,
        name: impl AsRef<[u8]>,
        new_index_version: u64,
    ) -> Option<u64> {
        match self
            .stored_index_versions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(name.as_ref())
        {
            Some(stored) => stored,
            None => Some(new_index_version),
        }
    }

    /// The table's indexes.
    pub fn indexes(&self) -> &TableIndexList {
        &self.indexes
    }

    pub fn io(&self) -> &Arc<TableIoManager> {
        &self.io
    }

    /// The key of the table's schema.
    pub fn schema_name(&self) -> roastedduck_ast::SchemaKey {
        self.schema.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn table_name(&self) -> roastedduck_common::ByteString {
        self.table.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn set_table_name(&self, name: impl Into<roastedduck_common::ByteString>) {
        *self.table.write().unwrap_or_else(PoisonError::into_inner) = name.into();
    }
}

/// A stored column of a table (the storage part of DuckDB's `ColumnDefinition`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnDefinition {
    pub name: roastedduck_common::ByteString,
    pub ty: LogicalType,
    /// `USING COMPRESSION` (`ColumnDefinition::CompressionType`); `Auto` by default.
    pub compression: crate::compression::CompressionType,
}

impl ColumnDefinition {
    pub fn new(name: impl Into<roastedduck_common::ByteString>, ty: LogicalType) -> Self {
        Self {
            name: name.into(),
            ty,
            compression: crate::compression::CompressionType::Auto,
        }
    }

    /// The column with compression `compression`.
    #[must_use]
    pub fn with_compression(mut self, compression: crate::compression::CompressionType) -> Self {
        self.compression = compression;
        self
    }
}

/// Constraint checks that need expression evaluation (CHECK constraints, generated
/// columns), implemented by the execution layer.
pub trait ConstraintVerifier: Send + Sync + fmt::Debug {
    /// Verifies rows about to be inserted (`VerifyAppendConstraints`).
    fn verify_append(&self, chunk: &DataChunk) -> Result<()>;

    /// Verifies updated values; `column_ids` are the table columns of `chunk`'s columns
    /// (`VerifyUpdateConstraints`).
    fn verify_update(&self, chunk: &DataChunk, column_ids: &[usize]) -> Result<()> {
        let _ = (chunk, column_ids);
        Ok(())
    }
}

/// The constraints a table's storage enforces (DuckDB's bound constraints).
///
/// PRIMARY KEY and UNIQUE constraints are enforced by the table's indexes and need no
/// entry here. Appends verify unique indexes, then NOT NULL, then `verifier`, then the
/// append-side foreign keys; deletes verify the delete-side foreign keys.
#[derive(Clone, Debug, Default)]
pub struct TableConstraints {
    /// Columns that may not be NULL, by physical index.
    pub not_null: Vec<usize>,
    /// CHECK constraints and other expression-based checks.
    pub verifier: Option<Arc<dyn ConstraintVerifier>>,
    /// Foreign keys in which the table takes part.
    pub foreign_keys: Vec<BoundForeignKey>,
    /// The catalog names of the physical columns, for error messages (empty: the names
    /// the storage was created with; columns can be renamed since).
    pub column_names: Vec<roastedduck_common::ByteString>,
}

/// Whether a table is still the current version (DuckDB's `DataTableVersion`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TableVersion {
    MainTable,
    Altered(u64),
    Dropped,
}

// Transaction IDs start at TRANSACTION_ID_START, leaving both sentinels
// available. Keep the version and its owner in a single atomic word.
const MAIN_TABLE: u64 = 0;
const DROPPED_TABLE: u64 = 1;

impl TableVersion {
    fn describe(self) -> &'static str {
        match self {
            Self::MainTable => "no changes",
            Self::Altered(_) => "altered",
            Self::Dropped => "dropped",
        }
    }
}

/// The state of a transaction-local append (DuckDB's `LocalAppendState`).
#[derive(Debug)]
pub struct LocalAppendState {
    storage: Arc<LocalTableStorage>,
    local_storage: Arc<LocalStorage>,
    append: TableAppendState,
    constraints: TableConstraints,
}

/// The storage of a table: its row groups and the locks around appends.
#[derive(Debug)]
pub struct DataTable {
    info: Arc<DataTableInfo>,
    columns: Vec<ColumnDefinition>,
    row_groups: Arc<RowGroupCollection>,
    append_lock: Mutex<()>,
    version: AtomicU64,
}

pub(crate) fn constraint_error(message: impl Into<roastedduck_common::ByteString>) -> Error {
    Error::new_bytes(ErrorKind::Constraint, message.into().into_bytes())
}

impl DataTable {
    /// An empty table.
    pub fn new(
        io: Arc<TableIoManager>,
        schema: roastedduck_ast::SchemaKey,
        table: impl Into<roastedduck_common::ByteString>,
        columns: Vec<ColumnDefinition>,
    ) -> Arc<Self> {
        let types: Vec<LogicalType> = columns.iter().map(|column| column.ty.clone()).collect();
        let row_groups = Arc::new(RowGroupCollection::new(Arc::clone(&io), types, 0));
        Arc::new(Self {
            info: Arc::new(DataTableInfo::new(io, schema, table)),
            columns,
            row_groups,
            append_lock: Mutex::new(()),
            version: AtomicU64::new(MAIN_TABLE),
        })
    }

    /// A table over existing row groups (read from a checkpoint).
    pub fn from_collection(
        io: Arc<TableIoManager>,
        schema: roastedduck_ast::SchemaKey,
        table: impl Into<roastedduck_common::ByteString>,
        columns: Vec<ColumnDefinition>,
        row_groups: RowGroupCollection,
    ) -> Arc<Self> {
        Arc::new(Self {
            info: Arc::new(DataTableInfo::new(io, schema, table)),
            columns,
            row_groups: Arc::new(row_groups),
            append_lock: Mutex::new(()),
            version: AtomicU64::new(MAIN_TABLE),
        })
    }

    pub fn info(&self) -> &Arc<DataTableInfo> {
        &self.info
    }

    /// The database the table belongs to.
    pub fn database(&self) -> DatabaseId {
        self.info.io.database()
    }

    pub fn io(&self) -> &Arc<TableIoManager> {
        self.info.io()
    }

    pub fn columns(&self) -> &[ColumnDefinition] {
        &self.columns
    }

    pub fn types(&self) -> Vec<LogicalType> {
        self.columns.iter().map(|column| column.ty.clone()).collect()
    }

    /// The stack that the table's nested columns add to work over its rows: appending,
    /// scanning, serializing and reading a value of a STRUCT, LIST or ARRAY column recurse
    /// once per level of its type, and a table stores types as deep as
    /// `max_expression_depth` lets a statement write them. A commit logging the rows and
    /// a WAL replay appending them, which no plan measures, run on that much more
    /// ([`roastedduck_common::stack::grow_to`]).
    pub fn stack_size(&self) -> usize {
        /// The stack one level of a nested value takes in those paths, with room to spare.
        const LEVEL_STACK: usize = 4 * 1024;
        self.columns
            .iter()
            .map(|column| roastedduck_ast::visit::type_depth(&column.ty))
            .max()
            .map_or(0, |levels| usize::try_from(levels).unwrap_or(usize::MAX).saturating_mul(LEVEL_STACK))
    }

    pub fn name(&self) -> roastedduck_common::ByteString {
        self.info.table_name()
    }

    pub fn row_groups(&self) -> &Arc<RowGroupCollection> {
        &self.row_groups
    }

    /// How many threads can usefully scan the rows of the base table: one per row group.
    pub fn max_threads(&self) -> usize {
        self.threads_for(self.total_rows(), false)
    }

    /// How many threads can usefully scan the table in `transaction`, whose own rows are
    /// scanned in parallel as well (`DataTable::MaxThreads`); with `verify_parallelism` a
    /// thread per vector.
    pub fn max_scan_threads(self: &Arc<Self>, transaction: &Transaction, verify_parallelism: bool) -> usize {
        let local_rows = transaction
            .local_storage()
            .storage(self)
            .map_or(0, |local| local.collection().total_rows());
        self.threads_for(self.total_rows() + local_rows, verify_parallelism)
    }

    fn threads_for(&self, rows: u64, verify_parallelism: bool) -> usize {
        let vector_size = roastedduck_common::STANDARD_VECTOR_SIZE as u64;
        let parallel_scan_vector_count = if verify_parallelism {
            1
        } else {
            (self.row_groups.row_group_size() / vector_size).max(1)
        };
        let parallel_scan_tuple_count = parallel_scan_vector_count * vector_size;
        usize::try_from(rows / parallel_scan_tuple_count + 1).unwrap_or(usize::MAX)
    }

    /// Committed and uncommitted rows of the base table (deleted ones included).
    pub fn total_rows(&self) -> u64 {
        self.row_groups.total_rows()
    }

    /// The row id the next append gets (`GetNextRowId`): every row id is below it, and
    /// with row-id gaps it exceeds the row count.
    pub fn next_row_id(&self) -> u64 {
        self.row_groups.next_row_id()
    }

    pub fn row_group_count(&self) -> usize {
        self.row_groups.row_group_count()
    }

    /// The row groups of the table and of the transaction's local rows
    /// (`GetRowGroupCountWithLocalStorage`).
    pub fn row_group_count_with_local_storage(self: &Arc<Self>, transaction: &Transaction) -> usize {
        self.row_group_count()
            + transaction
                .local_storage()
                .storage(self)
                .map_or(0, |local| local.collection().filled_row_group_count())
    }

    fn version(&self) -> TableVersion {
        match self.version.load(Ordering::Acquire) {
            MAIN_TABLE => TableVersion::MainTable,
            DROPPED_TABLE => TableVersion::Dropped,
            owner => TableVersion::Altered(owner),
        }
    }

    /// Whether this is the current version of the table (`IsMainTable`).
    pub fn is_main_table(&self) -> bool {
        self.version() == TableVersion::MainTable
    }

    /// Record which transaction superseded this version. Earlier deletes
    /// and updates by that same transaction still have to commit.
    fn set_as_altered(&self, transaction: &Transaction) {
        self.version.store(transaction.transaction_id, Ordering::Release);
    }

    /// Marks the table as dropped.
    pub fn set_as_dropped(&self) {
        self.version.store(DROPPED_TABLE, Ordering::Release);
    }

    /// Restore the live version after an aborted change.
    pub fn set_as_main_table(&self) {
        self.version.store(MAIN_TABLE, Ordering::Release);
    }

    /// Fails if another transaction altered or dropped the table.
    pub(crate) fn check_main_table(&self, action: &str) -> Result<()> {
        let version = self.version();
        if version == TableVersion::MainTable {
            return Ok(());
        }
        Err(Error::new_bytes(
            ErrorKind::Transaction,
            roastedduck_common::byte_format!(
                "Transaction conflict: attempting to {action} table \"{}\" but it has been {} by a different transaction",
                self.name(),
                version.describe()
            ),
        ))
    }

    /// Reject a competing rewrite before it can replace the owner's
    /// transaction ID. Report the same conflict as catalog publication.
    fn check_alter_version(&self) -> Result<()> {
        if self.is_main_table() {
            return Ok(());
        }
        Err(Error::new_bytes(
            ErrorKind::Transaction,
            roastedduck_common::byte_format!(
                "Catalog write-write conflict on alter with \"{}\"",
                self.name()
            ),
        ))
    }

    pub(crate) fn check_main_table_for_commit(&self, transaction: TransactionData) -> Result<()> {
        let mut version = self.version();
        if version == TableVersion::MainTable {
            let stamp = self.info.catalog_version.load(Ordering::Acquire);
            if stamp < transaction.start_time {
                return Ok(());
            }
            version = TableVersion::Altered(stamp);
        }
        if version == TableVersion::Altered(transaction.transaction_id) {
            return Ok(());
        }
        Err(Error::new_bytes(
            ErrorKind::Transaction,
            roastedduck_common::byte_format!(
                "Attempting to modify table {} but another transaction has {} this table",
                self.name(),
                version.describe()
            ),
        ))
    }

    pub(crate) fn append_lock(&self) -> MutexGuard<'_, ()> {
        self.append_lock.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // ----------------------------------------------------------------------------------
    // Scans
    // ----------------------------------------------------------------------------------

    /// Starts a scan of the table and the transaction's local rows (`InitializeScan`).
    pub fn initialize_scan(
        self: &Arc<Self>,
        transaction: &Transaction,
        state: &mut TableScanState,
        column_ids: Vec<StorageIndex>,
        filters: Option<&TableFilterSet>,
    ) -> Result<()> {
        self.initialize_local_scan(transaction, state, column_ids, filters)?;
        self.row_groups
            .initialize_scan(&mut state.table_state, &state.column_ids, &mut state.filters)
    }

    /// Starts a scan of only the transaction's local rows.
    pub fn initialize_local_scan(
        self: &Arc<Self>,
        transaction: &Transaction,
        state: &mut TableScanState,
        column_ids: Vec<StorageIndex>,
        filters: Option<&TableFilterSet>,
    ) -> Result<()> {
        state.initialize(column_ids, filters);
        state.local_state = CollectionScanState::default();
        if let Some(local) = transaction.local_storage().storage(self) {
            let collection = local.collection();
            if collection.total_rows() > 0 {
                collection.initialize_scan(&mut state.local_state, &state.column_ids, &mut state.filters)?;
            }
        }
        Ok(())
    }

    /// Scans the next chunk visible to the transaction; leaves `result` empty at the end
    /// (`DataTable::Scan`).
    pub fn scan(
        &self,
        transaction: &Transaction,
        result: &mut DataChunk,
        state: &mut TableScanState,
    ) -> Result<()> {
        Self::prepare_chunk(result, &state.column_ids, &self.row_groups);
        let options = ScanOptions::new(transaction.snapshot(self.database()));
        if RowGroupCollection::scan(
            options,
            &mut state.table_state,
            &state.column_ids,
            &mut state.filters,
            result,
        )? {
            return Ok(());
        }
        RowGroupCollection::scan(
            options,
            &mut state.local_state,
            &state.column_ids,
            &mut state.filters,
            result,
        )?;
        Ok(())
    }

    /// Makes `result` hold one vector per scanned column.
    fn prepare_chunk(result: &mut DataChunk, column_ids: &[StorageIndex], collection: &RowGroupCollection) {
        if result.column_count() == column_ids.len() {
            result.set_len(0);
            return;
        }
        let types: Vec<LogicalType> = column_ids
            .iter()
            .map(|column| {
                if column.is_virtual() {
                    LogicalType::BIGINT
                } else if column.pushdown_extract {
                    // The extracted field.
                    column.scan_type().clone()
                } else {
                    collection
                        .types()
                        .get(column.primary_index())
                        .cloned()
                        .unwrap_or_default()
                }
            })
            .collect();
        *result = DataChunk::with_types(&types, STANDARD_VECTOR_SIZE);
    }

    /// Prepares a parallel scan of the table and the transaction's local rows
    /// (`InitializeParallelScan`), reading the row groups of both in the order of
    /// `order`'s column statistics if given (`TableScanInitGlobal` with `order_options`).
    pub fn initialize_parallel_scan(
        self: &Arc<Self>,
        transaction: &Transaction,
        order: Option<&RowGroupOrderOptions>,
    ) -> Result<ParallelTableScanState> {
        let state = ParallelTableScanState::default();
        let order = order.map(|options| (options, transaction.snapshot(self.database())));
        self.row_groups.initialize_parallel_scan(&state.scan_state, order)?;
        if let Some(local) = transaction.local_storage().storage(self) {
            local
                .collection()
                .initialize_parallel_scan(&state.local_state, order)?;
        }
        Ok(state)
    }

    /// Prepares a parallel scan of only the transaction's local rows (the local phase of
    /// an index scan).
    pub fn initialize_local_parallel_scan(
        self: &Arc<Self>,
        transaction: &Transaction,
    ) -> Result<ParallelTableScanState> {
        let state = ParallelTableScanState::default();
        if let Some(local) = transaction.local_storage().storage(self) {
            local
                .collection()
                .initialize_parallel_scan(&state.local_state, None)?;
        }
        Ok(state)
    }

    /// Hands the next morsel (row group) to `state`; returns `false` when there is none
    /// (`NextParallelScan`). Scan it with [`DataTable::scan_morsel`].
    pub fn next_parallel_scan(
        self: &Arc<Self>,
        transaction: &Transaction,
        parallel: &ParallelTableScanState,
        state: &mut TableScanState,
    ) -> Result<bool> {
        let numbering = state
            .numbered
            .then(|| (transaction.snapshot(self.database()), &parallel.visible_rows));
        if self.row_groups.assign_parallel_scan(
            numbering,
            &parallel.scan_state,
            &mut state.table_state,
            &state.column_ids,
            &mut state.filters,
        )? {
            state.local_state = CollectionScanState::default();
            return Ok(true);
        }
        // The local rows' batches follow the table's (`TableScanGetPartitionData`); the
        // rows scanned so far stay counted.
        state.table_state = CollectionScanState {
            batch_index: state.table_state.batch_index,
            rows_scanned: state.table_state.rows_scanned,
            ..CollectionScanState::default()
        };
        if let Some(local) = transaction.local_storage().storage(self) {
            return local.collection().assign_parallel_scan(
                numbering,
                &parallel.local_state,
                &mut state.local_state,
                &state.column_ids,
                &mut state.filters,
            );
        }
        Ok(false)
    }

    /// Scans the next chunk of the current morsel; returns `false` when the morsel is
    /// exhausted.
    pub fn scan_morsel(
        &self,
        transaction: &Transaction,
        result: &mut DataChunk,
        state: &mut TableScanState,
    ) -> Result<bool> {
        Self::prepare_chunk(result, &state.column_ids, &self.row_groups);
        let options = ScanOptions::new(transaction.snapshot(self.database()));
        let collection_state = if state.table_state.row_group.is_some() {
            &mut state.table_state
        } else {
            &mut state.local_state
        };
        RowGroupCollection::scan(
            options,
            collection_state,
            &state.column_ids,
            &mut state.filters,
            result,
        )
    }

    /// Reads the rows `row_ids` visible to the transaction (`Fetch`).
    pub fn fetch(
        self: &Arc<Self>,
        transaction: &Transaction,
        result: &mut DataChunk,
        column_ids: &[StorageIndex],
        row_ids: &[i64],
    ) -> Result<()> {
        Self::prepare_chunk(result, column_ids, &self.row_groups);
        let (local_ids, table_ids): (Vec<i64>, Vec<i64>) =
            row_ids.iter().partition(|&&id| id as u64 >= MAX_ROW_ID);
        self.row_groups.fetch(
            transaction.snapshot(self.database()),
            result,
            column_ids,
            &table_ids,
            FetchType::Transactional,
        )?;
        if !local_ids.is_empty()
            && let Some(local) = transaction.local_storage().storage(self)
        {
            let mut local_chunk = DataChunk::default();
            Self::prepare_chunk(&mut local_chunk, column_ids, &self.row_groups);
            local.collection().fetch(
                transaction.snapshot(self.database()),
                &mut local_chunk,
                column_ids,
                &local_ids,
                FetchType::Transactional,
            )?;
            append_rows(result, &local_chunk)?;
        }
        Ok(())
    }

    /// Calls `function` with the rows `row_start..row_start + count` of the base table,
    /// regardless of their versions, in chunks of at most one vector
    /// (`ScanTableSegment`); the WAL logs committed appends with it.
    pub fn scan_table_segment(
        &self,
        transaction: TransactionData,
        row_start: u64,
        count: u64,
        mut function: impl FnMut(&DataChunk) -> Result<()>,
    ) -> Result<()> {
        if count == 0 {
            return Ok(());
        }
        let end = row_start + count;
        let column_ids: Vec<StorageIndex> = (0..self.columns.len()).map(StorageIndex::from).collect();
        let types = self.types();
        let mut filters = crate::table::ScanFilterInfo::new(None, &column_ids);
        let mut state = CollectionScanState::default();
        self.row_groups
            .initialize_scan_with_offset(&mut state, &column_ids, &mut filters, row_start, end)?;
        let mut current_row = state.row_group.as_ref().map_or(row_start, |(_, node)| {
            node.row_start + state.vector_index as u64 * crate::VECTOR_SIZE
        });
        let mut chunk = DataChunk::with_types(&types, STANDARD_VECTOR_SIZE);
        while current_row < end {
            chunk.reset();
            if !self.row_groups.scan_all(
                crate::table::TableScanType::AllRows,
                transaction,
                &mut state,
                &column_ids,
                &mut filters,
                &mut chunk,
            )? || chunk.is_empty()
            {
                break;
            }
            let end_row = current_row + chunk.len() as u64;
            let chunk_start = current_row.max(row_start);
            let chunk_end = end_row.min(end);
            let chunk_count = (chunk_end - chunk_start) as usize;
            if chunk_count == chunk.len() {
                function(&chunk)?;
            } else {
                let offset = (chunk_start - current_row) as u32;
                let sel = roastedduck_types::SelectionVector::new(
                    (offset..offset + chunk_count as u32).collect::<Vec<_>>(),
                );
                let columns = chunk
                    .columns()
                    .iter()
                    .map(|column| column.slice(&sel).flattened(chunk_count))
                    .collect();
                function(&DataChunk::new(columns, chunk_count))?;
            }
            current_row = end_row;
        }
        Ok(())
    }

    /// Statistics of column `column` (`GetStatistics`).
    pub fn column_statistics(&self, column: usize) -> Option<BaseStatistics> {
        self.row_groups.column_statistics(column)
    }

    /// Statistics for all rows a scan can read, including inserts and
    /// updates in the current transaction. Missing local statistics
    /// cannot establish a bound or a NOT NULL guarantee.
    pub fn visible_column_statistics(
        self: &Arc<Self>,
        local_storage: &LocalStorage,
        column: usize,
    ) -> Option<BaseStatistics> {
        let mut stats = self.column_statistics(column)?;
        if let Some(local) = local_storage.storage(self) {
            stats.merge(&local.collection().column_statistics(column)?);
        }
        Some(stats)
    }

    /// Replaces the distinct statistics of `column`, as `ANALYZE` computed them
    /// (`DataTable::SetDistinct`).
    pub fn set_distinct(&self, column: usize, distinct: Option<crate::statistics::DistinctStatistics>) {
        self.row_groups.set_distinct(column, distinct);
    }

    // ----------------------------------------------------------------------------------
    // Appends
    // ----------------------------------------------------------------------------------

    /// Starts appending to the transaction-local storage (`InitializeLocalAppend`).
    pub fn initialize_local_append(
        self: &Arc<Self>,
        transaction: &Transaction,
        constraints: TableConstraints,
    ) -> Result<LocalAppendState> {
        self.check_main_table("insert into")?;
        let storage = transaction.local_storage().get_or_create(self)?;
        let append = storage
            .collection()
            .initialize_append(transaction.snapshot(self.database()))?;
        Ok(LocalAppendState {
            storage,
            local_storage: transaction.local_storage_arc(),
            append,
            constraints,
        })
    }

    /// Verifies every constraint for rows that a thread of a parallel insert appends to a
    /// collection of its own. Unique keys are compared with the committed rows; those of the
    /// transaction follow when the collection joins the local storage.
    pub fn verify_append(
        self: &Arc<Self>,
        transaction: &Transaction,
        constraints: &TableConstraints,
        chunk: &DataChunk,
    ) -> Result<()> {
        let local_storage = transaction.local_storage();
        let storage = if self.has_unique_indexes() {
            local_storage.storage(self)
        } else {
            None
        };
        self.verify_append_constraints(local_storage, storage.as_deref(), constraints, chunk)
    }

    /// Verifies the unique indexes and the NOT NULL, CHECK and foreign key constraints of
    /// rows about to be inserted (`VerifyAppendConstraints`).
    fn verify_append_constraints(
        &self,
        local_storage: &LocalStorage,
        storage: Option<&LocalTableStorage>,
        constraints: &TableConstraints,
        chunk: &DataChunk,
    ) -> Result<()> {
        if self.has_unique_indexes() {
            self.verify_unique_indexes(storage, chunk)?;
        }
        for &column in &constraints.not_null {
            if has_null(chunk.column(column), chunk.len()) {
                return Err(self.not_null_error(column, &constraints.column_names));
            }
        }
        if let Some(verifier) = &constraints.verifier {
            verifier.verify_append(chunk)?;
        }
        Self::verify_append_foreign_keys(local_storage, constraints, chunk)
    }

    /// "NOT NULL constraint failed: t.c", naming the column by `names` if given.
    fn not_null_error(&self, column: usize, names: &[roastedduck_common::ByteString]) -> Error {
        let name = names.get(column).map_or_else(
            || {
                self.columns
                    .get(column)
                    .map_or(b"".as_slice(), |definition| definition.name.as_bytes())
            },
            |name| name.as_bytes(),
        );
        constraint_error(
            [
                b"NOT NULL constraint failed: ".as_slice(),
                self.name().as_bytes(),
                b".",
                name,
            ]
            .concat(),
        )
    }

    /// Appends `chunk` to the transaction-local storage after verifying the constraints
    /// (`LocalAppend`).
    pub fn local_append(&self, state: &mut LocalAppendState, chunk: &DataChunk) -> Result<()> {
        self.local_append_internal(state, chunk, true)
    }

    fn local_append_internal(
        &self,
        state: &mut LocalAppendState,
        chunk: &DataChunk,
        verify_constraints: bool,
    ) -> Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        self.check_main_table("insert into")?;
        if verify_constraints {
            self.verify_append_constraints(
                &state.local_storage,
                Some(&state.storage),
                &state.constraints,
                chunk,
            )?;
        }
        if !state.storage.append_indexes.is_empty() {
            Self::append_to_indexes(
                &state.storage.append_indexes,
                Some(&state.storage.delete_indexes),
                chunk,
                state.append.current_row as i64,
                state.storage.index_append_mode(),
            )?;
        }
        // A completed row group may be written to disk now (`LocalStorage::Append`).
        if state.storage.collection().append(chunk, &mut state.append)? {
            state.storage.write_new_row_group()?;
        }
        Ok(())
    }

    /// Publishes the appended rows to the transaction (`FinalizeLocalAppend`).
    pub fn finalize_local_append(&self, mut state: LocalAppendState) -> Result<()> {
        let transaction = state.append.transaction;
        state
            .storage
            .collection()
            .finalize_append(transaction, &mut state.append)
    }

    /// Appends `chunk` in one go (`DataTable::LocalAppend` with its own state).
    pub fn append_chunk(
        self: &Arc<Self>,
        transaction: &Transaction,
        chunk: &DataChunk,
        constraints: TableConstraints,
    ) -> Result<()> {
        let mut state = self.initialize_local_append(transaction, constraints)?;
        let result = self.local_append(&mut state, chunk);
        result.and(self.finalize_local_append(state))
    }

    /// Replays committed rows without rechecking global constraints. An index
    /// created in the same WAL transaction may already contain their keys.
    pub fn append_wal_chunk(self: &Arc<Self>, transaction: &Transaction, chunk: &DataChunk) -> Result<()> {
        let mut state = self.initialize_local_append(transaction, TableConstraints::default())?;
        let result = self.local_append_internal(&mut state, chunk, false);
        state
            .storage
            .set_index_append_mode(crate::index::IndexAppendMode::InsertDuplicates);
        result.and(self.finalize_local_append(state))
    }

    /// Adds the row groups a `ROW_GROUP_DATA` WAL entry logged to the end of the table and
    /// their rows to its indexes, which may hold duplicates until the replayed commit
    /// completes (`WriteAheadLogDeserializer::ReplayRowGroupData`).
    pub fn replay_row_group_data(&self, data: PersistentCollectionData) -> Result<()> {
        let _lock = self.append_lock();
        let base_row = self.next_row_id();
        let collection =
            RowGroupCollection::from_persistent_data(Arc::clone(self.io()), self.types(), base_row, data)?;
        if self.has_indexes() {
            let columns = self.indexes().required_columns();
            let column_ids: Vec<StorageIndex> =
                columns.iter().map(|&column| StorageIndex::from(column)).collect();
            let types: Vec<LogicalType> = columns
                .iter()
                .map(|&column| collection.types()[column].clone())
                .collect();
            let mut filters = crate::table::ScanFilterInfo::default();
            let mut state = CollectionScanState::default();
            collection.initialize_scan(&mut state, &column_ids, &mut filters)?;
            let mut chunk = DataChunk::with_types(&types, STANDARD_VECTOR_SIZE);
            let mut current_row = base_row;
            while collection.scan_all(
                crate::table::TableScanType::AllRows,
                TransactionData::latest_committed(),
                &mut state,
                &column_ids,
                &mut filters,
                &mut chunk,
            )? {
                let table_chunk = self.index_table_chunk(&columns, &chunk);
                Self::append_to_indexes(
                    self.indexes(),
                    None,
                    &table_chunk,
                    current_row as i64,
                    crate::index::IndexAppendMode::InsertDuplicates,
                )?;
                current_row += chunk.len() as u64;
            }
        }
        self.row_groups.merge_storage(&collection)
    }

    /// Marks appended rows as committed (`CommitAppend`).
    pub fn commit_append(&self, commit_id: u64, row_start: u64, count: u64) {
        let _lock = self.append_lock.lock().unwrap_or_else(PoisonError::into_inner);
        self.row_groups.commit_append(commit_id, row_start, count);
    }

    /// Removes the rows of a rolled-back append from the indexes and the table
    /// (`RevertAppend`).
    pub fn revert_append(&self, row_start: u64, count: u64) -> Result<()> {
        let _lock = self.append_lock.lock().unwrap_or_else(PoisonError::into_inner);
        self.revert_index_append(row_start, count)?;
        if !self.is_main_table() {
            self.set_as_main_table();
        }
        self.row_groups.revert_append(row_start)
    }

    /// Drops version info of appended rows visible to everyone (`CleanupAppend`).
    pub fn cleanup_append(&self, lowest_transaction: u64, row_start: u64, count: u64) {
        self.row_groups
            .cleanup_append(lowest_transaction, row_start, count);
    }

    // ----------------------------------------------------------------------------------
    // Deletes and updates
    // ----------------------------------------------------------------------------------

    /// Deletes the rows `row_ids` in the transaction; returns how many were deleted
    /// (`DataTable::Delete`). Rows deleted by a concurrent transaction are a conflict.
    pub fn delete(self: &Arc<Self>, transaction: &Transaction, row_ids: &[i64]) -> Result<u64> {
        self.delete_with_constraints(transaction, row_ids, &TableConstraints::default())
    }

    /// [`DataTable::delete`] that also verifies the delete-side foreign keys of
    /// `constraints` (`PhysicalDelete` with `VerifyDeleteConstraints`).
    pub fn delete_with_constraints(
        self: &Arc<Self>,
        transaction: &Transaction,
        row_ids: &[i64],
        constraints: &TableConstraints,
    ) -> Result<u64> {
        let has_delete_constraints = constraints
            .foreign_keys
            .iter()
            .any(|fk| fk.kind == ForeignKeyKind::Delete);
        if self.has_unique_indexes() {
            let storage = transaction.local_storage().get_or_create(self)?;
            self.append_to_delete_indexes(&storage, row_ids)?;
        }
        let all_columns: Vec<StorageIndex> = (0..self.columns.len()).map(StorageIndex::from).collect();
        let mut deleted = 0;
        let mut position = 0;
        while position < row_ids.len() {
            let start = position;
            let local = row_ids[start] as u64 >= MAX_ROW_ID;
            while position < row_ids.len() && (row_ids[position] as u64 >= MAX_ROW_ID) == local {
                position += 1;
            }
            let ids = &row_ids[start..position];
            if has_delete_constraints {
                let mut rows = DataChunk::default();
                self.fetch(transaction, &mut rows, &all_columns, ids)?;
                Self::verify_delete_foreign_keys(
                    transaction.local_storage(),
                    constraints,
                    &rows,
                )?;
            }
            if local {
                deleted += transaction.local_storage().delete(self, ids)?;
            } else {
                let mut records = Vec::new();
                let result = self
                    .row_groups
                    .delete(transaction.snapshot(self.database()), ids, &mut records);
                // A failed explicit transaction retains these writes until ROLLBACK.
                transaction.push_deletes(self, records);
                deleted += result?;
            }
        }
        Ok(deleted)
    }

    /// Updates columns `column_ids` of the rows `row_ids` to the rows of `updates`
    /// (`DataTable::Update`).
    pub fn update(
        self: &Arc<Self>,
        transaction: &Transaction,
        row_ids: &[i64],
        column_ids: &[usize],
        updates: &DataChunk,
        constraints: &TableConstraints,
    ) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        self.check_main_table("update")?;
        self.verify_update_constraints(constraints, updates, column_ids)?;
        let (local, global): (Vec<usize>, Vec<usize>) =
            (0..updates.len()).partition(|&row| row_ids[row] as u64 >= MAX_ROW_ID);
        let slice = |rows: &[usize]| -> (Vec<i64>, DataChunk) {
            let sel = roastedduck_types::SelectionVector::new(
                rows.iter().map(|&row| row as u32).collect::<Vec<_>>(),
            );
            let ids = rows.iter().map(|&row| row_ids[row]).collect();
            let columns = updates
                .columns()
                .iter()
                .map(|column| column.slice(&sel).flattened(rows.len()))
                .collect();
            (ids, DataChunk::new(columns, rows.len()))
        };
        if !local.is_empty() {
            let (ids, chunk) = slice(&local);
            transaction
                .local_storage()
                .update(self, &ids, column_ids, &chunk)?;
        }
        if !global.is_empty() {
            let (ids, chunk) = if local.is_empty() {
                (row_ids[..updates.len()].to_vec(), updates.clone())
            } else {
                slice(&global)
            };
            let mut records = Vec::new();
            let result = self.row_groups.update(
                UpdateContext::of(transaction, self.database()),
                &ids,
                column_ids,
                &chunk,
                &mut records,
            );
            transaction.push_updates(self, records);
            result?;
        }
        Ok(())
    }

    /// Updates the sub-column at `column_path` of the rows `row_ids` to `values`
    /// without verifying constraints (`DataTable::UpdateColumn`, used by WAL replay).
    pub fn update_column(
        self: &Arc<Self>,
        transaction: &Transaction,
        row_ids: &[i64],
        column_path: &[usize],
        values: &Vector,
    ) -> Result<()> {
        if row_ids.is_empty() {
            return Ok(());
        }
        self.check_main_table("update")?;
        if row_ids
            .iter()
            .any(|&id| id < 0 || id as u64 >= self.row_groups.next_row_id())
        {
            return Err(Error::internal(
                "Corrupt WAL: update of a row that does not exist",
            ));
        }
        let mut records = Vec::new();
        let result = self.row_groups.update_column(
            UpdateContext::of(transaction, self.database()),
            row_ids,
            column_path,
            values,
            &mut records,
        );
        transaction.push_updates(self, records);
        result
    }

    /// Verifies NOT NULL and CHECK constraints of updated values
    /// (`VerifyUpdateConstraints`).
    pub fn verify_update_constraints(
        &self,
        constraints: &TableConstraints,
        chunk: &DataChunk,
        column_ids: &[usize],
    ) -> Result<()> {
        for &column in &constraints.not_null {
            if let Some(position) = column_ids.iter().position(|&id| id == column)
                && has_null(chunk.column(position), chunk.len())
            {
                return Err(self.not_null_error(column, &constraints.column_names));
            }
        }
        if let Some(verifier) = &constraints.verifier {
            verifier.verify_update(chunk, column_ids)?;
        }
        Ok(())
    }
}

impl DataTable {
    /// A new version of `parent` (sharing its info) with `columns` stored in `row_groups`.
    fn derived(
        parent: &Arc<Self>,
        columns: Vec<ColumnDefinition>,
        row_groups: Arc<RowGroupCollection>,
    ) -> Arc<Self> {
        Arc::new(Self {
            info: Arc::clone(&parent.info),
            columns,
            row_groups,
            append_lock: Mutex::new(()),
            version: AtomicU64::new(MAIN_TABLE),
        })
    }

    /// `ALTER TABLE ADD COLUMN`: a new version of the table with `column` appended,
    /// filled by `default` (given a row count, returns that many values). This table is
    /// marked as altered (`DataTable(parent, new_column, default_value)`).
    pub fn add_column(
        self: &Arc<Self>,
        transaction: &Transaction,
        column: &ColumnDefinition,
        default: &dyn Fn(usize) -> Result<Vector>,
    ) -> Result<Arc<Self>> {
        let _lock = self.append_lock();
        self.check_alter_version()?;
        let row_groups = Arc::new(self.row_groups.add_column(&column.ty, default)?);
        let mut columns = self.columns.clone();
        columns.push(column.clone());
        let table = Self::derived(self, columns, row_groups);
        transaction.local_storage().alter(self, &table, |collection| {
            collection.add_column(&column.ty, default)
        })?;
        self.set_as_altered(transaction);
        Ok(table)
    }

    /// `ALTER TABLE DROP COLUMN` of physical column `column` (`DataTable(parent,
    /// removed_column)`).
    pub fn remove_column(self: &Arc<Self>, transaction: &Transaction, column: usize) -> Result<Arc<Self>> {
        let _lock = self.append_lock();
        self.check_alter_version()?;
        self.verify_remove_column(column)?;
        let row_groups = Arc::new(self.row_groups.remove_column(column)?);
        let mut columns = self.columns.clone();
        columns.remove(column);
        let table = Self::derived(self, columns, row_groups);
        transaction
            .local_storage()
            .alter(self, &table, |collection| collection.remove_column(column))?;
        self.set_as_altered(transaction);
        Ok(table)
    }

    /// Fails if physical column `column` cannot be dropped because an index reads it or
    /// a column after it.
    pub fn verify_remove_column(&self, column: usize) -> Result<()> {
        if column >= self.columns.len() {
            return Err(Error::internal("dropping a column that does not exist"));
        }
        for slot in self.indexes().slots() {
            for &indexed in slot.column_ids() {
                if indexed == column {
                    return Err(Error::catalog("Cannot drop this column: an index depends on it!"));
                }
                if indexed > column {
                    return Err(Error::catalog(
                        "Cannot drop this column: an index depends on a column after it!",
                    ));
                }
            }
        }
        Ok(())
    }

    /// Fails if the type of physical column `column` cannot change because an index
    /// reads it.
    pub fn verify_alter_type(&self, column: usize) -> Result<()> {
        if self
            .indexes()
            .slots()
            .iter()
            .any(|slot| slot.column_ids().contains(&column))
        {
            return Err(Error::catalog(
                "Cannot change the type of this column: an index depends on it!",
            ));
        }
        Ok(())
    }

    /// `ALTER TABLE ALTER COLUMN TYPE`: column `column` becomes `target`, computed by
    /// `cast` from the scanned `bound_columns` (`DataTable(parent, changed_idx, ...)`).
    pub fn alter_type(
        self: &Arc<Self>,
        transaction: &Transaction,
        column: usize,
        target: &LogicalType,
        bound_columns: &[StorageIndex],
        cast: &dyn Fn(&DataChunk) -> Result<Vector>,
    ) -> Result<Arc<Self>> {
        self.alter_type_checked(transaction, column, target, bound_columns, cast, None)
    }

    /// Recheck NOT NULL on the rewritten values, including local rows,
    /// before making either replacement visible.
    pub fn alter_type_checked(
        self: &Arc<Self>,
        transaction: &Transaction,
        column: usize,
        target: &LogicalType,
        bound_columns: &[StorageIndex],
        cast: &dyn Fn(&DataChunk) -> Result<Vector>,
        required: Option<&[roastedduck_common::ByteString]>,
    ) -> Result<Arc<Self>> {
        let _lock = self.append_lock();
        self.check_alter_version()?;
        self.verify_alter_type(column)?;
        self.set_as_altered(transaction);
        let result = (|| {
            let visibility = transaction.rewrite_snapshot();
            let rewrite = |groups: &RowGroupCollection, snapshot| {
                let rewritten = groups.alter_type(snapshot, column, target, bound_columns, cast)?;
                if let Some(names) = required
                    && rewritten.column_has_null(visibility, column)?
                {
                    return Err(self.not_null_error(column, names));
                }
                Ok(rewritten)
            };
            let groups = rewrite(&self.row_groups, visibility)?;
            let mut columns = self.columns.clone();
            columns[column].ty = target.clone();
            let table = Self::derived(self, columns, Arc::new(groups));
            transaction.local_storage().alter(self, &table, |groups| {
                rewrite(groups, TransactionData::local())
            })?;
            Ok(table)
        })();
        if result.is_err() {
            self.set_as_main_table();
        }
        result
    }

    /// `ALTER TABLE ALTER COLUMN SET NOT NULL`: verifies that column `column` holds no
    /// NULLs and returns the new version of the table (`DataTable(parent, constraint)`).
    pub fn add_not_null_constraint(
        self: &Arc<Self>,
        transaction: &Transaction,
        column: usize,
    ) -> Result<Arc<Self>> {
        self.add_not_null_constraint_named(transaction, column, &[])
    }

    /// [`DataTable::add_not_null_constraint`] with the catalog names of the columns for
    /// the error message.
    pub fn add_not_null_constraint_named(
        self: &Arc<Self>,
        transaction: &Transaction,
        column: usize,
        names: &[roastedduck_common::ByteString],
    ) -> Result<Arc<Self>> {
        self.add_constraint(transaction, &[column], names)
    }

    /// Publish a new version after validating the required columns under
    /// the append lock. An earlier index build cannot see transaction-local
    /// rows or rows committed during the build. UNIQUE alone allows NULLs.
    pub fn add_constraint(
        self: &Arc<Self>,
        transaction: &Transaction,
        required: &[usize],
        names: &[roastedduck_common::ByteString],
    ) -> Result<Arc<Self>> {
        let _lock = self.append_lock();
        self.check_alter_version()?;
        let local = transaction.local_storage().storage(self);
        let visibility = transaction.rewrite_snapshot();
        for &column in required {
            let local_has_null = match &local {
                Some(storage) => storage.collection().column_has_null(visibility, column)?,
                None => false,
            };
            if local_has_null || self.row_groups.column_has_null(visibility, column)? {
                return Err(self.not_null_error(column, names));
            }
        }
        let table = Self::derived(self, self.columns.clone(), Arc::clone(&self.row_groups));
        transaction.local_storage().move_storage(self, &table);
        self.set_as_altered(transaction);
        Ok(table)
    }
}

/// Whether any of the first `count` rows of `vector` is NULL (`VectorOperations::HasNull`).
pub(crate) fn has_null(vector: &Vector, count: usize) -> bool {
    if vector.kind() == roastedduck_types::VectorKind::Sequence {
        return false;
    }
    let validity = vector.validity();
    if validity.is_all_valid() {
        return false;
    }
    let sel = vector.sel();
    (0..count).any(|row| !validity.is_valid(sel.slot(row)))
}

/// Appends the rows of `source` to `target` (both with the same columns).
fn append_rows(target: &mut DataChunk, source: &DataChunk) -> Result<()> {
    let base = target.len();
    let total = base + source.len();
    for index in 0..target.column_count() {
        let vector = target.column_mut(index);
        if vector.row_capacity() < total {
            vector.resize(total);
        }
        copy_rows(source.column(index), 0, source.len(), vector, base)?;
    }
    target.set_len(total);
    Ok(())
}
