//! Attached databases (DuckDB's `AttachedDatabase` and `DatabaseManager`): the database
//! opened first and every `ATTACH`ed one, each with its own catalog, storage and WAL.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use roastedduck_ast::{AttachInfo, OnCreateConflict};
use roastedduck_catalog::Catalog;
use roastedduck_common::{ByteString, Error, ErrorKind, Result, byte_format};
use roastedduck_storage::storage_manager::{InMemoryStorageManager, StorageManager};
use roastedduck_storage::transaction::DatabaseId;
use roastedduck_types::{LogicalTypeId, Value};

use crate::AccessMode;
use crate::storage::{database_name, open_storage};

pub(crate) use roastedduck_storage::transaction::ValidChecker;

/// The storage of an attached database (DuckDB's `StorageManager`).
#[derive(Debug)]
pub(crate) enum DatabaseStorage {
    /// A first-party PostgreSQL catalog owns its remote sessions and metadata.
    Postgres(Arc<crate::postgres::catalog::PgCatalog>),
    /// The catalog of a Quack server.
    Quack(Arc<crate::quack::catalog::QuackCatalog>),
    /// A database file.
    File(Arc<StorageManager>),
    /// An in-memory database (`StorageManager::InMemory`).
    InMemory(Arc<InMemoryStorageManager>),
}

impl DatabaseStorage {
    /// The database file, unless the database is in memory.
    pub fn file(&self) -> Option<&Arc<StorageManager>> {
        match self {
            Self::File(storage) => Some(storage),
            Self::InMemory(_) | Self::Postgres(_) | Self::Quack(_) => None,
        }
    }

    /// Sets how checkpoints compress segments (`force_compression`).
    pub fn set_compression_config(&self, config: roastedduck_storage::compression::CompressionConfig) {
        match self {
            Self::File(storage) => storage.set_compression_config(config),
            Self::InMemory(storage) => storage.set_compression_config(config),
            Self::Postgres(_) | Self::Quack(_) => {}
        }
    }

    /// Sets how large appends are written to the database file before they commit; an
    /// in-memory database keeps them in memory.
    pub fn set_optimistic_write_config(&self, config: roastedduck_storage::OptimisticWriteConfig) {
        if let Self::File(storage) = self {
            storage.io().set_optimistic_write_config(config);
        }
    }

    /// Sets how checkpoints shred VARIANT columns.
    pub fn set_variant_shredding_config(&self, config: roastedduck_storage::table::VariantShreddingConfig) {
        match self {
            Self::File(storage) => storage.io().set_variant_shredding_config(config),
            Self::InMemory(storage) => storage.io().set_variant_shredding_config(config),
            Self::Postgres(_) | Self::Quack(_) => {}
        }
    }

    /// `vacuum_rebuild_indexes` of the database (`GetVacuumRebuildIndexThreshold`).
    pub fn vacuum_rebuild_index_threshold(&self) -> u64 {
        match self {
            Self::File(storage) => storage.io().vacuum_rebuild_index_threshold(),
            Self::InMemory(storage) => storage.io().vacuum_rebuild_index_threshold(),
            Self::Postgres(_) | Self::Quack(_) => 0,
        }
    }

    /// Sets `vacuum_rebuild_indexes` of the database and the vacuum lock its index scans
    /// take while it is set.
    pub fn set_vacuum_rebuild_index_threshold(
        &self,
        threshold: u64,
        vacuum_lock: &Arc<roastedduck_storage::checkpoint_lock::CheckpointLock>,
    ) {
        match self {
            Self::File(storage) => storage
                .io()
                .set_vacuum_rebuild_index_threshold(threshold, vacuum_lock),
            Self::InMemory(storage) => storage
                .io()
                .set_vacuum_rebuild_index_threshold(threshold, vacuum_lock),
            Self::Postgres(_) | Self::Quack(_) => {}
        }
    }

    /// Makes checkpoints of the database work on the threads of `scheduler`.
    pub fn set_scheduler(&self, scheduler: Arc<dyn roastedduck_function::FunctionScheduler>) {
        match self {
            Self::File(storage) => storage.io().set_scheduler(scheduler),
            Self::InMemory(storage) => storage.io().set_scheduler(scheduler),
            Self::Postgres(_) | Self::Quack(_) => {}
        }
    }

    /// Sets the settings checkpoints follow.
    pub fn set_checkpoint_config(&self, config: roastedduck_storage::storage_manager::CheckpointConfig) {
        match self {
            Self::File(storage) => storage.set_checkpoint_config(config),
            Self::InMemory(storage) => storage.set_checkpoint_config(config),
            Self::Postgres(_) | Self::Quack(_) => {}
        }
    }
}

/// How a database is closed (DuckDB's `DatabaseCloseAction`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CloseAction {
    /// Shutting down: a failing checkpoint is ignored.
    TryCheckpoint,
    /// `DETACH`: a failing checkpoint is an error.
    Checkpoint,
}

/// One attached database.
#[derive(Debug)]
pub(crate) struct AttachedDatabase {
    /// The file, or `""` for an in-memory database.
    pub path: ByteString,
    /// `path` without links and relative parts, which tells whether two databases are one file.
    resolved_path: ByteString,
    pub catalog: Arc<Catalog>,
    pub storage: DatabaseStorage,
    pub read_only: bool,
    /// Whether this is the database opened at start-up (`IsInitialDatabase`).
    pub is_initial: std::sync::atomic::AtomicBool,
    /// This database's validity (a failed checkpoint invalidates it).
    pub validity: ValidChecker,
    /// The instance's validity (a failed checkpoint of the initial database invalidates
    /// the instance).
    pub instance_validity: Arc<ValidChecker>,
    /// Set when closing starts (`is_closed`), so the database is closed once.
    closing: std::sync::atomic::AtomicBool,
    /// Set once the database is closed: its file is free for another attach.
    closed: std::sync::atomic::AtomicBool,
    /// Serializes letting go of references in `close_if_last_reference` (`close_lock`).
    close_lock: Arc<Mutex<()>>,
    /// Set while the file is opened and its WAL replayed: no other connection finds the
    /// database yet, as DuckDB adds it to the attached databases only after `Initialize`.
    loading: Mutex<bool>,
    /// Signalled when loading ends.
    loaded: std::sync::Condvar,
    /// The instance's log manager, which records a failed checkpoint on close.
    log_manager: Arc<crate::logging::LogManager>,
    /// The external resource behind the attachment, if any.
    external_resource: Mutex<AttachmentResource>,
}

/// The external resource of an attachment (DuckDB 2.0.1's deleter binding and
/// `borrowed_resource_name` of `AttachedDatabase`).
#[derive(Debug, Default)]
pub(crate) struct AttachmentResource {
    /// The resource the attachment owns (`ATTACH TO NEW TEMPORARY EXTERNAL RESOURCE`): torn
    /// down when the attachment is detached.
    pub deleter: Option<crate::external_resources::ResourceDeleter>,
    /// The registered resource the attachment borrows (`ATTACH TO EXTERNAL RESOURCE <name>`):
    /// destroying it detaches the attachment.
    pub borrowed: String,
}

impl AttachedDatabase {
    /// The catalog of the Quack server that the database is.
    pub(crate) fn quack(&self) -> Option<&Arc<crate::quack::catalog::QuackCatalog>> {
        match &self.storage {
            DatabaseStorage::Quack(catalog) => Some(catalog),
            _ => None,
        }
    }

    /// The catalog of the PostgreSQL database that the database is.
    pub(crate) fn postgres(&self) -> Option<&Arc<crate::postgres::catalog::PgCatalog>> {
        match &self.storage {
            DatabaseStorage::Postgres(catalog) => Some(catalog),
            _ => None,
        }
    }

    /// Records the external resource behind the attachment.
    pub(crate) fn set_external_resource(&self, resource: AttachmentResource) {
        *self
            .external_resource
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = resource;
    }

    /// `ExtractDeleter`: the deleter binding, moved out (run it with no lock held, as it runs
    /// SQL).
    pub(crate) fn extract_deleter(&self) -> Option<crate::external_resources::ResourceDeleter> {
        self.external_resource
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .deleter
            .take()
    }

    /// `GetBorrowedResourceName`.
    pub(crate) fn borrowed_resource_name(&self) -> String {
        self.external_resource
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .borrowed
            .clone()
    }

    /// The database's name, which is its catalog's (`AttachedDatabase::GetName`).
    pub fn name(&self) -> Arc<[u8]> {
        self.catalog.name()
    }

    /// Whether the database was closed.
    pub fn is_closed(&self) -> bool {
        self.closed.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Whether the database is still being loaded (see [`AttachedDatabase::finish_loading`]).
    pub fn is_loading(&self) -> bool {
        *self.loading.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ends loading: the database is usable by every connection, or was removed again.
    pub fn finish_loading(&self) {
        *self.loading.lock().unwrap_or_else(PoisonError::into_inner) = false;
        self.loaded.notify_all();
    }

    /// Waits until loading ends.
    fn wait_loaded(&self) {
        let mut loading = self.loading.lock().unwrap_or_else(PoisonError::into_inner);
        while *loading {
            loading = self.loaded.wait(loading).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Whether this is the database opened at start-up.
    pub fn is_initial(&self) -> bool {
        self.is_initial.load(std::sync::atomic::Ordering::Acquire)
    }

    /// The error of using the database after it was invalidated (the `IOException` of
    /// `MetaTransaction::GetTransaction`).
    pub fn check_valid(&self) -> Result<()> {
        match self.validity.invalidated() {
            Some(message) => Err(Error::new_bytes(ErrorKind::Io, message)),
            None => Ok(()),
        }
    }

    /// `AttachedDatabase::Invalidate` after a failed checkpoint.
    fn invalidate(&self, reason: &[u8]) {
        let recovery = if matches!(self.storage, DatabaseStorage::InMemory(_)) {
            "It is an in-memory database, so its data cannot be recovered."
        } else {
            "Detach and reattach it before using it again."
        };
        self.validity.invalidate(byte_format!(
            "Database \"{}\" has been invalidated because checkpointing failed. {recovery} Original error: {reason}",
            self.name()
        ));
    }

    /// The error of a checkpoint that failed while writing, after invalidating the
    /// instance (initial database) or this database (the `catch` of
    /// `SingleFileStorageManager::CreateCheckpoint`).
    pub fn checkpoint_failed(&self, error: &Error) -> Error {
        let reason = error.raw_message_bytes();
        if self.is_initial() {
            self.instance_validity.invalidate(reason);
            return Error::new_bytes(
                ErrorKind::Fatal,
                byte_format!("Failed to create checkpoint because of error: {reason}"),
            );
        }
        self.invalidate(reason);
        Error::new_bytes(
            ErrorKind::Io,
            byte_format!(
                "Checkpoint failed for database \"{}\". The database has been invalidated. Original error: {reason}",
                self.name()
            ),
        )
    }

    /// The error message of using the database once a failed checkpoint invalidated it or
    /// the instance (`MetaTransaction::GetTransaction`, `ValidChecker`).
    fn invalidated_message(&self) -> ByteString {
        match self.validity.invalidated() {
            Some(message) => message,
            None => crate::database::invalidated_database_error(
                &self.instance_validity.invalidated().unwrap_or_default(),
            )
            .raw_message_bytes()
            .into(),
        }
    }

    /// Writes a checkpoint of the database if it is still valid
    /// (`SingleFileStorageManager::CreateCheckpoint`).
    pub fn create_checkpoint(
        &self,
        mode: crate::storage::CheckpointMode,
        transactions: Option<&roastedduck_catalog::TransactionManager>,
    ) -> Result<()> {
        // `SingleFileCheckpointWriter::CreateCheckpoint`: no checkpoint of an invalidated
        // instance; an invalidated database is not written to any more either.
        if self.instance_validity.invalidated().is_some() || self.validity.invalidated().is_some() {
            return Ok(());
        }
        let failed = |error: Error| self.checkpoint_failed(&error);
        match &self.storage {
            DatabaseStorage::Postgres(_) => Err(Error::not_implemented(
                "CHECKPOINT is not supported for Postgres catalogs",
            )),
            DatabaseStorage::Quack(_) => Err(Error::not_implemented("Checkpoint not implemented yet")),
            DatabaseStorage::File(storage) => crate::storage::create_checkpoint(
                &self.catalog,
                &self.log_manager,
                storage,
                mode,
                transactions,
                &failed,
                &|| self.invalidated_message(),
                None,
            ),
            DatabaseStorage::InMemory(storage) => crate::storage::create_in_memory_checkpoint(
                &self.catalog,
                storage,
                mode,
                transactions,
                &failed,
            ),
        }
    }

    /// The checkpoint of a commit that did not log its changes, which holds the
    /// database's checkpoint lock (`checkpoint`) and its WAL lock (`wal`) until the
    /// checkpoint ends (`DuckTransactionManager::CommitTransaction`). It fails if the
    /// database or the instance was invalidated in the meantime.
    pub fn checkpoint_after_commit(
        &self,
        transactions: &roastedduck_catalog::TransactionManager,
        checkpoint: roastedduck_storage::checkpoint_lock::ExclusiveCheckpointGuard,
        wal: &mut roastedduck_storage::wal::WalGuard<'_>,
    ) -> Result<()> {
        // DuckDB's checkpoint does nothing here and reports success, but nothing stored the
        // changes, so the commit has to fail.
        self.check_valid()?;
        if let Some(message) = self.instance_validity.invalidated() {
            return Err(crate::database::invalidated_database_error(&message));
        }
        let DatabaseStorage::File(storage) = &self.storage else {
            return Ok(());
        };
        crate::storage::create_checkpoint(
            &self.catalog,
            &self.log_manager,
            storage,
            crate::storage::CheckpointMode::Automatic,
            Some(transactions),
            &|error: Error| self.checkpoint_failed(&error),
            &|| self.invalidated_message(),
            Some(crate::storage::CommitLocks { checkpoint, wal }),
        )
    }

    /// Closes the database, writing a checkpoint if `checkpoint` (`checkpoint_on_shutdown`)
    /// is on and the database and instance are still valid (`AttachedDatabase::Close`).
    /// With `CloseAction::Checkpoint` (`DETACH`) a failing checkpoint is an error.
    pub fn close(&self, checkpoint: bool, action: CloseAction) -> Result<()> {
        if self.closing.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return Ok(());
        }
        let result = self.close_checkpoint(checkpoint, action);
        if let Some(postgres) = self.postgres() {
            postgres.close();
        }
        self.closed.store(true, std::sync::atomic::Ordering::Release);
        result
    }

    /// The checkpoint of [`AttachedDatabase::close`].
    fn close_checkpoint(&self, checkpoint: bool, action: CloseAction) -> Result<()> {
        let create_checkpoint = checkpoint
            && self.storage.file().is_some_and(|storage| !storage.is_read_only())
            && self.instance_validity.invalidated().is_none()
            && self.validity.invalidated().is_none();
        if !create_checkpoint {
            return Ok(());
        }
        match self.create_checkpoint(crate::storage::CheckpointMode::Automatic, None) {
            Ok(()) => Ok(()),
            Err(error) if action == CloseAction::TryCheckpoint => {
                self.log_manager.log_global(
                    "",
                    roastedduck_function::logging::LogLevel::Error,
                    &byte_format!(
                        "Silent exception in AttachedDatabase::Close():\t{}",
                        error.raw_message_bytes()
                    ),
                );
                Ok(())
            }
            Err(error) => Err(Error::new_bytes(
                error.kind(),
                byte_format!(
                    "Detached database '{}', but CHECKPOINT during DETACH failed. \n{}",
                    self.name(),
                    error.raw_message_bytes()
                ),
            )),
        }
    }

    /// `InvokeCloseIfLastReference`: lets go of `database`, closing it if this was the last
    /// reference to it. The check and the release happen under the database's close lock,
    /// so of several holders letting go at once exactly the last one closes it. Returns
    /// whether it closed it.
    pub fn close_if_last_reference(database: Arc<Self>, checkpoint: bool) -> Result<bool> {
        let close_lock = Arc::clone(&database.close_lock);
        {
            let _guard = close_lock.lock().unwrap_or_else(PoisonError::into_inner);
            if Arc::strong_count(&database) != 1 {
                drop(database);
                return Ok(false);
            }
        }
        database.close(checkpoint, CloseAction::Checkpoint)?;
        Ok(true)
    }
}

/// The databases a connection's transaction uses (DuckDB's `MetaTransaction`
/// `referenced_databases` and `used_databases`): each is held until the transaction ends,
/// so a `DETACH` by another connection only closes it then, and its name keeps finding it
/// for the rest of the transaction. Shared with the planner's view of the connection, whose
/// catalog lookups add to it while binding (`DatabaseManager::GetDatabase(context, name)`).
#[derive(Debug, Default)]
pub(crate) struct UsedDatabases {
    used: Mutex<Used>,
}

#[derive(Debug, Default)]
struct Used {
    databases: Vec<UsedDatabase>,
    /// The positions in `databases`.
    by_id: HashMap<DatabaseId, usize>,
    /// The positions of the databases their lowercase names find (`used_databases`), as of
    /// `renames`.
    by_name: HashMap<ByteString, usize>,
    renames: u64,
}

/// How many databases of the process were renamed.
static RENAMES: AtomicU64 = AtomicU64::new(0);

impl Used {
    fn position(&self, database: &AttachedDatabase) -> Option<usize> {
        self.by_id.get(&database.catalog.locks().database).copied()
    }

    /// Finds the names again if databases were renamed meanwhile, by any connection.
    fn update_names(&mut self) {
        let renames = RENAMES.load(Ordering::Acquire);
        if self.renames == renames {
            return;
        }
        self.renames = renames;
        self.by_name.clear();
        for (position, used) in self.databases.iter().enumerate() {
            if used.by_name {
                let name = used.database.name().to_ascii_lowercase().into();
                self.by_name.entry(name).or_insert(position);
            }
        }
    }
}

#[derive(Debug)]
struct UsedDatabase {
    database: Arc<AttachedDatabase>,
    /// Whether the name still finds it: not after the transaction detached it itself
    /// (`MetaTransaction::DetachDatabase` erases it from `used_databases`).
    by_name: bool,
    /// Whether the transaction runs in it (`MetaTransaction::GetTransaction`, its
    /// `all_transactions`), not only names it: an invalidated database fails the commit
    /// or rollback only then.
    started: bool,
}

impl UsedDatabases {
    fn lock(&self) -> std::sync::MutexGuard<'_, Used> {
        let mut used = self.used.lock().unwrap_or_else(PoisonError::into_inner);
        used.update_names();
        used
    }

    /// `MetaTransaction::UseDatabase`: holds `database` until the transaction ends. An
    /// error if its name already finds another database in this transaction (one detached
    /// and replaced by another connection meanwhile).
    pub fn use_database(&self, database: &Arc<AttachedDatabase>) -> Result<()> {
        self.lock_used(database).map(|_| ())
    }

    /// [`UsedDatabases::use_database`], with the position of the database.
    fn lock_used(
        &self,
        database: &Arc<AttachedDatabase>,
    ) -> Result<(std::sync::MutexGuard<'_, Used>, usize)> {
        let mut used = self.lock();
        if let Some(position) = used.position(database) {
            return Ok((used, position));
        }
        let name = database.name();
        let position = used.databases.len();
        match used.by_name.entry(name.to_ascii_lowercase().into()) {
            Entry::Vacant(entry) => entry.insert(position),
            Entry::Occupied(_) => {
                return Err(Error::new_bytes(
                    ErrorKind::Transaction,
                    byte_format!(
                        "Database name \"{name}\" was already used by a different database in this transaction - commit or \
                         roll back the transaction before using the name for another database"
                    ),
                ));
            }
        };
        used.by_id.insert(database.catalog.locks().database, position);
        used.databases.push(UsedDatabase {
            database: Arc::clone(database),
            by_name: true,
            started: false,
        });
        Ok((used, position))
    }

    /// `MetaTransaction::GetTransaction`: the transaction runs in `database`, which it
    /// then uses (see [`UsedDatabases::use_database`]).
    pub fn start(&self, database: &Arc<AttachedDatabase>) -> Result<()> {
        let (mut used, position) = self.lock_used(database)?;
        used.databases[position].started = true;
        Ok(())
    }

    /// `MetaTransaction::TryGetTransaction`: whether the transaction runs in `database`.
    pub fn is_started(&self, database: &Arc<AttachedDatabase>) -> bool {
        let used = self.lock();
        used.position(database)
            .is_some_and(|position| used.databases[position].started)
    }

    /// `MetaTransaction::GetReferencedDatabase`: the database `name` finds in this
    /// transaction.
    pub fn get(&self, name: impl AsRef<[u8]>) -> Option<Arc<AttachedDatabase>> {
        let used = self.lock();
        let position = *used.by_name.get(&*name.as_ref().to_ascii_lowercase())?;
        Some(Arc::clone(&used.databases[position].database))
    }

    /// Whether the transaction uses the database whose catalog is `catalog`.
    pub fn uses_catalog(&self, catalog: &Catalog) -> bool {
        self.lock().by_id.contains_key(&catalog.locks().database)
    }

    /// The used database whose tables are stored through `io`.
    pub fn with_io(&self, io: &Arc<roastedduck_storage::TableIoManager>) -> Option<Arc<AttachedDatabase>> {
        self.lock()
            .databases
            .iter()
            .find(|used| used.database.catalog.io().is_ok_and(|own| Arc::ptr_eq(own, io)))
            .map(|used| Arc::clone(&used.database))
    }

    /// The catalogs the transaction's names find (see [`UsedDatabases::get`]), in the order of
    /// their first use.
    pub fn referenced_catalogs(&self) -> Vec<Arc<Catalog>> {
        self.lock()
            .databases
            .iter()
            .filter(|used| used.by_name)
            .map(|used| Arc::clone(&used.database.catalog))
            .collect()
    }

    /// `MetaTransaction::DetachDatabase`: the transaction detached the database `name`;
    /// it keeps holding it, but the name now looks among the attached databases.
    pub fn detach(&self, name: impl AsRef<[u8]>) {
        let name = name.as_ref();
        let mut used = self.lock();
        used.by_name.remove(&*name.to_ascii_lowercase());
        for used in &mut used.databases {
            if used.database.name().eq_ignore_ascii_case(name) {
                used.by_name = false;
            }
        }
    }

    /// The reason a database the transaction runs in was invalidated, if one was
    /// (`MetaTransaction::Commit` / `Rollback` over `all_transactions`).
    pub fn invalidated(&self) -> Option<ByteString> {
        self.lock()
            .databases
            .iter()
            .filter(|used| used.started)
            .find_map(|used| used.database.validity.invalidated())
    }

    /// Lets go of every database (the transaction ended).
    pub fn take(&self) -> Vec<Arc<AttachedDatabase>> {
        let used = std::mem::take(&mut *self.lock());
        used.databases.into_iter().map(|used| used.database).collect()
    }
}

/// How a database is attached (the options of `ATTACH` or the start-up configuration).
#[derive(Clone, Debug, Default)]
pub(crate) struct AttachOptions {
    pub file_io: roastedduck_storage::database_io::FileIoOptions,
    pub access: AccessMode,
    /// `HIDDEN`: left out of catalog listings.
    pub hidden: bool,
    /// `STORAGE_VERSION`: the storage version to write.
    pub storage_version: Option<Value>,
    /// The storage version of a new file without `STORAGE_VERSION`: the
    /// `storage_compatibility_version` setting (`config.options.storage_compatibility`).
    pub default_storage_version: Option<Value>,
    pub block_size: Option<Value>,
    pub row_group_size: Option<Value>,
    /// The options `AttachOptions` does not consume itself, in order
    /// (`AttachOptions::options`), shown by `duckdb_databases()`.
    pub kept: Vec<(roastedduck_common::ByteString, Value)>,
    /// `DEFAULT_TABLE`: the (schema, name) the database's name refers to.
    pub default_table: Option<(roastedduck_ast::SchemaKey, roastedduck_common::ByteString)>,
    /// `RECOVERY_MODE NO_WAL_WRITES`: commits are not written to the WAL.
    pub no_wal_writes: bool,
    /// `TYPE`: the storage type, lowercase (`AttachOptions::db_type`); `None` for DuckDB
    /// files.
    pub db_type: Option<ByteString>,
    /// `COMPRESS`: whether checkpoints of an in-memory database compress its tables;
    /// `None` when not given (`CompressInMemory::AUTOMATIC`).
    pub compress: Option<bool>,
    /// `VACUUM_REBUILD_INDEXES`: the database's `vacuum_rebuild_indexes`, overriding the
    /// global setting (`vacuum_rebuild_indexes_threshold`).
    pub vacuum_rebuild_indexes: Option<u64>,
    /// `ENCRYPTION_KEY`: the key of an encrypted file.
    pub encryption_key: Option<roastedduck_crypto::UserKey>,
    /// `ENCRYPTION_CIPHER`; `Invalid` when not given.
    pub encryption_cipher: roastedduck_crypto::CipherType,
    /// `DEBUG_ENCRYPTION_VERSION`; `None` when not given.
    pub encryption_version: roastedduck_crypto::EncryptionVersion,
    /// What is wrong with the options for files. The storages of other systems have their own, and
    /// a file is not refused before its name is checked.
    pub storage_error: Option<Error>,
}

impl AttachOptions {
    /// Whether the database is opened read-only.
    pub fn read_only(&self) -> bool {
        self.access == AccessMode::ReadOnly
    }

    /// The options of an `ATTACH` statement (`AttachOptions::AttachOptions`).
    pub fn from_info(info: &AttachInfo, default_access: AccessMode) -> Result<Self> {
        let mut options = Self {
            access: default_access,
            ..Self::default()
        };
        for (name, value) in info.options.iter() {
            match name.to_ascii_lowercase().as_bytes() {
                b"readonly" | b"read_only" => {
                    options.access = if value_as_bool(value)? {
                        AccessMode::ReadOnly
                    } else {
                        AccessMode::ReadWrite
                    };
                }
                b"readwrite" | b"read_write" => {
                    options.access = if value_as_bool(value)? {
                        AccessMode::ReadWrite
                    } else {
                        AccessMode::ReadOnly
                    };
                }
                b"type" => {
                    let ty = value.to_varchar_bytes()?.to_ascii_lowercase();
                    options.db_type = (!ty.is_empty()).then_some(ty);
                }
                b"hidden" => options.hidden = value_as_bool(value)?,
                b"default_table" => {
                    // `QualifiedName::Parse`.
                    let (_, schema, name) = crate::sequence::parse_qualified_name(&value.to_varchar()?)?;
                    options.default_table = Some((schema, name));
                }
                b"recovery_mode" => {
                    // `EnumUtil::FromString<RecoveryMode>`.
                    let mode = value.to_varchar()?;
                    options.no_wal_writes = match mode.to_ascii_uppercase().as_str() {
                        "DEFAULT" => false,
                        "NO_WAL_WRITES" => true,
                        _ => {
                            return Err(roastedduck_function::logging::enum_error(
                                &mode,
                                "RecoveryMode",
                                &["DEFAULT", "NO_WAL_WRITES"],
                            ));
                        }
                    };
                }
                b"vacuum_rebuild_indexes" => {
                    use roastedduck_function::cast::ValueCast;
                    let threshold = value
                        .default_cast_as(&roastedduck_types::LogicalType::UBIGINT)?
                        .as_u64()
                        .unwrap_or(0);
                    // An `optional_idx` cannot hold the largest value.
                    if threshold == u64::MAX {
                        return Err(Error::invalid_input(byte_format!(
                            "Invalid setting for vacuum_rebuild_indexes: {threshold} (valid range is 0 - {})",
                            u64::MAX - 1
                        )));
                    }
                    options.vacuum_rebuild_indexes = Some(threshold);
                }
                lower => {
                    let result = options.storage_option(lower, value);
                    if !lower.starts_with(b"encryption_") {
                        options.kept.push((lower.into(), value.clone()));
                    }
                    options.storage_error = options.storage_error.take().or(result.err());
                }
            }
        }
        Ok(options)
    }

    /// Reads an option for DuckDB files (`StorageOptions::Initialize`).
    fn storage_option(&mut self, name: &[u8], value: &Value) -> Result<()> {
        match name {
            b"compress" => {
                self.compress = Some(value_as_bool(value)?);
            }
            b"storage_version" => {
                self.storage_version = Some(value.clone());
            }
            b"io_mode" => {
                use roastedduck_storage::database_io::FileIoMode;
                let mode = value.to_varchar_bytes()?;
                self.file_io.mode = match mode.to_ascii_uppercase().as_slice() {
                    b"BUFFERED_IO" => FileIoMode::Buffered,
                    b"DIRECT_IO" => FileIoMode::Direct,
                    b"MMAP" => FileIoMode::Mmap,
                    _ => {
                        return Err(Error::binder(byte_format!(
                            "Unrecognized IO_MODE \"{mode}\". Valid values are 'BUFFERED_IO', 'MMAP', or 'DIRECT_IO'."
                        )));
                    }
                };
            }
            b"mmap_reserve_size" => {
                let text = value.to_varchar()?;
                let bytes = roastedduck_buffer::parse_memory_limit(&text)?;
                if bytes > i64::MAX as u64 {
                    return Err(Error::binder(byte_format!(
                        "MMAP_RESERVE_SIZE \"{text}\" is out of range"
                    )));
                }
                self.file_io.mmap_reserve_size = Some(bytes);
            }
            b"block_size" => {
                self.block_size = Some(value.clone());
            }
            b"row_group_size" => {
                self.row_group_size = Some(value.clone());
            }
            b"encryption_key" => {
                // `StorageOptions::Initialize` checks the key before anything is opened.
                if value.logical_type().id() != LogicalTypeId::Varchar {
                    return Err(Error::binder(byte_format!(
                        "\"{}\" is not a valid key. A key must be of type VARCHAR",
                        value.to_varchar()?
                    )));
                }
                if value.to_varchar()?.is_empty() {
                    return Err(Error::binder("Not a valid key. A key cannot be empty"));
                }
                let blob = roastedduck_function::cast::ValueCast::default_cast_as(
                    value,
                    &roastedduck_types::LogicalType::BLOB,
                )?;
                let key = blob.as_bytes().unwrap_or_default().to_vec();
                self.encryption_key = Some(roastedduck_crypto::UserKey::new(key));
            }
            b"encryption_cipher" => {
                // `EncryptionTypes::StringToCipher`.
                let name = value.to_varchar()?;
                let cipher = roastedduck_crypto::CipherType::from_name(&name)?;
                if !matches!(
                    cipher,
                    roastedduck_crypto::CipherType::Gcm | roastedduck_crypto::CipherType::Ctr
                ) {
                    return Err(Error::binder(byte_format!(
                        "\"{name}\" is not a valid cipher. Try 'GCM' or 'CTR'."
                    )));
                }
                self.encryption_cipher = cipher;
            }
            b"debug_encryption_version" => {
                self.encryption_version =
                    roastedduck_crypto::EncryptionVersion::from_name(&value.to_varchar()?)?;
            }
            _ => {
                return Err(Error::binder(byte_format!(
                    "Unrecognized option for attach \"{}\"",
                    ByteString::from(name)
                )));
            }
        }
        Ok(())
    }
}

/// The database type an `ATTACH` path names with a `type:` prefix
/// (`ExtensionHelper::ExtractExtensionPrefixFromPath`): at least two alphanumeric
/// characters (a single one is a Windows drive) before a colon not starting `://`.
pub(crate) fn extension_prefix(path: &[u8]) -> Option<&[u8]> {
    let colon = path.iter().position(|byte| *byte == b':')?;
    if colon < 2 || path[colon..].starts_with(b"://") {
        return None;
    }
    let prefix = &path[..colon];
    prefix
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
        .then_some(prefix)
}

/// Whether `ATTACH` opens the file at `path` as a file to query rather than a database
/// (`DBPathAndType::CheckMagicBytes` resolving to `__open_file__`): a Parquet file, or a
/// file of unknown type, whose name a replacement scan reads
/// (`ReplacementScan::CanReplace` with Parquet, CSV and JSON suffixes).
#[allow(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "the name is lowercased"
)]
pub(crate) fn is_open_file(path: &[u8]) -> Result<bool> {
    use std::io::Read as _;
    // `MagicBytes::CheckMagicBytes`: a file that does not exist is a new database; one
    // that cannot be opened or read (a directory) is an error.
    let file_system = roastedduck_storage::file_system::DatabaseFileSystem::for_path(path);
    if file_system.is_registered() {
        roastedduck_function::file_system::verify_can_access_file(path)?;
    }
    let mut file = match file_system.open_if_exists(
        path,
        roastedduck_function::registered_files::OpenFlags {
            read: true,
            write: false,
            create: false,
            truncate: false,
        },
    ) {
        Ok(Some(file)) => file,
        Ok(None) => return Ok(false),
        Err(error) => {
            if let Some(callback) = roastedduck_storage::file_system::callback_error(&error) {
                return Err(callback);
            }
            return Err(Error::new_bytes(
                ErrorKind::Io,
                byte_format!(
                    "Cannot open file \"{path}\": {}",
                    roastedduck_common::os_error_text(&error)
                ),
            ));
        }
    };
    let mut buffer = [0u8; 16];
    let mut read = 0;
    while read < buffer.len() {
        match file.read(&mut buffer[read..]) {
            Ok(0) => break,
            Ok(count) => read += count,
            Err(error) => {
                if let Some(callback) = roastedduck_storage::file_system::callback_error(&error) {
                    return Err(callback);
                }
                return Err(Error::new_bytes(
                    ErrorKind::Io,
                    byte_format!(
                        "Could not read from file \"{path}\": {}",
                        roastedduck_common::os_error_text(&error)
                    ),
                ));
            }
        }
    }
    let magic_offset = roastedduck_storage::storage_info::MAGIC_BYTE_OFFSET;
    let duckdb_magic = roastedduck_storage::storage_info::MAGIC_BYTES;
    if &buffer == b"SQLite format 3\0"
        || (&buffer[..4] != b"PAR1"
            && &buffer[magic_offset..magic_offset + duckdb_magic.len()] == duckdb_magic)
    {
        return Ok(false);
    }
    let mut lower_name = path.to_ascii_lowercase();
    if lower_name.ends_with(b".gz") {
        lower_name.truncate(lower_name.len() - 3);
    } else if lower_name.ends_with(b".zst") {
        lower_name.truncate(lower_name.len() - 4);
    }
    Ok(["parquet", "csv", "tsv", "json", "jsonl", "ndjson"]
        .iter()
        .any(|suffix| {
            lower_name.ends_with(format!(".{suffix}").as_bytes())
                || lower_name
                    .windows(suffix.len() + 2)
                    .any(|part| part == format!(".{suffix}?").as_bytes())
        }))
}

/// `DefaultCastAs(BOOLEAN)` of an option value.
fn value_as_bool(value: &Value) -> Result<bool> {
    if let Some(flag) = value.as_bool() {
        return Ok(flag);
    }
    if let Some(number) = value.as_i64() {
        return Ok(number != 0);
    }
    let flag = roastedduck_function::cast::ValueCast::default_cast_as(
        value,
        &roastedduck_types::LogicalType::BOOLEAN,
    )?;
    flag.as_bool()
        .ok_or_else(|| Error::internal("Calling BooleanValue::Get on a NULL value"))
}

/// The attached databases of an instance, in attach order.
#[derive(Debug)]
pub(crate) struct DatabaseManager {
    oid_allocator: Arc<roastedduck_catalog::OidAllocator>,
    databases: RwLock<Vec<Arc<AttachedDatabase>>>,
    /// Serializes attaching and detaching, so that a file is never opened while another
    /// attach or detach of it is under way (DuckDB reserves the path in its
    /// `DatabaseFilePathManager` for the same reason).
    attach_lock: Mutex<()>,
    /// Detached databases a transaction still uses: their files stay reserved until
    /// they are closed (`DatabaseFilePathManager`).
    /// With whether to checkpoint when closing (the `checkpoint` of the detach).
    detached: Mutex<Vec<(std::sync::Weak<AttachedDatabase>, bool)>>,
    /// The instance's log manager, which the databases log to.
    log_manager: Arc<crate::logging::LogManager>,
}

impl DatabaseManager {
    pub(crate) fn new(
        log_manager: Arc<crate::logging::LogManager>,
        oid_allocator: Arc<roastedduck_catalog::OidAllocator>,
    ) -> Self {
        Self {
            databases: RwLock::default(),
            attach_lock: Mutex::default(),
            detached: Mutex::default(),
            log_manager,
            oid_allocator,
        }
    }

    fn read(&self) -> RwLockReadGuard<'_, Vec<Arc<AttachedDatabase>>> {
        self.databases.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, Vec<Arc<AttachedDatabase>>> {
        self.databases.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// The database called `name` (case-insensitive).
    pub fn get(&self, name: impl AsRef<[u8]>) -> Option<Arc<AttachedDatabase>> {
        self.read()
            .iter()
            .find(|database| database.name().eq_ignore_ascii_case(name.as_ref()))
            .cloned()
    }

    /// Every attached database, in attach order.
    pub fn all(&self) -> Vec<Arc<AttachedDatabase>> {
        self.read().clone()
    }

    /// The catalogs of the attached PostgreSQL databases with their names. No other database is
    /// referenced: a detach at the same time must find the last reference to close its file.
    pub(crate) fn postgres(&self) -> Vec<(Arc<[u8]>, Arc<crate::postgres::catalog::PgCatalog>)> {
        self.read()
            .iter()
            .filter_map(|database| Some((database.name(), Arc::clone(database.postgres()?))))
            .collect()
    }

    /// The catalogs of the attached databases, `default` first, then in attach order; those
    /// still loading only with `loading`.
    pub fn catalogs(&self, default: &[u8], loading: bool) -> Vec<Arc<Catalog>> {
        let databases = self.read();
        let visible = databases
            .iter()
            .filter(|database| is_visible(&databases, database, loading));
        // Room for the ones the connection adds.
        let mut catalogs = Vec::with_capacity(databases.len() + 2);
        catalogs.extend(visible.map(|database| Arc::clone(&database.catalog)));
        if let Some(position) = catalogs
            .iter()
            .position(|catalog: &Arc<Catalog>| catalog.name().eq_ignore_ascii_case(default))
        {
            catalogs[..=position].rotate_right(1);
        }
        catalogs
    }

    /// `DatabaseManager::GetDatabase(context, name)`: the database `name` finds in the
    /// transaction that uses `used` (one it already uses, else the attached one), which the
    /// transaction then uses. Looked up and added under the lock a detach removes the
    /// database with, so the detach sees the reference and leaves closing it to the
    /// transaction.
    /// A database still loading is found only by the connection replaying its WAL
    /// (`loading`).
    pub fn get_used(
        &self,
        name: impl AsRef<[u8]>,
        used: &UsedDatabases,
        loading: bool,
    ) -> Option<Arc<AttachedDatabase>> {
        let name = name.as_ref();
        if let Some(database) = used.get(name) {
            return Some(database);
        }
        let databases = self.read();
        let database = databases.iter().find(|database| {
            database.name().eq_ignore_ascii_case(name) && is_visible(&databases, database, loading)
        })?;
        // The name finds no other database in the transaction (checked above).
        used.use_database(database).ok()?;
        Some(Arc::clone(database))
    }

    /// The transaction that uses `used` uses the attached database of `catalog`
    /// (`MetaTransaction::GetTransaction`); `false` if it is no longer attached (see
    /// [`DatabaseManager::get_used`]).
    pub fn use_catalog(&self, catalog: &Arc<Catalog>, used: &UsedDatabases, loading: bool) -> Result<bool> {
        let databases = self.read();
        let Some(database) = databases
            .iter()
            .find(|database| Arc::ptr_eq(&database.catalog, catalog))
            .filter(|database| is_visible(&databases, database, loading))
        else {
            return Ok(false);
        };
        used.use_database(database)?;
        Ok(true)
    }

    /// Lets go of a database that is no longer attached (`InvokeCloseIfLastReference`, or
    /// DuckDB's destructor of the last reference): closed now unless a transaction still uses
    /// it, else when the last one ends. Its file stays reserved until then.
    fn retire(&self, database: Arc<AttachedDatabase>, checkpoint: bool) -> Result<()> {
        // Listed first: once this reference is gone, a transaction may close it any time.
        self.detached
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((Arc::downgrade(&database), checkpoint));
        AttachedDatabase::close_if_last_reference(database, checkpoint).map(|_| ())
    }

    /// The name of the attached database whose tables are stored through `io`.
    pub fn name_with_io(&self, io: &Arc<roastedduck_storage::TableIoManager>) -> Option<ByteString> {
        self.read()
            .iter()
            .find(|database| database.catalog.io().is_ok_and(|own| Arc::ptr_eq(own, io)))
            .map(|database| (&*database.name()).into())
    }

    /// Whether `database` is attached.
    pub fn is_attached(&self, database: &Arc<AttachedDatabase>) -> bool {
        self.read().iter().any(|attached| Arc::ptr_eq(attached, database))
    }

    /// Closes the detached databases no transaction uses any more, as the last reference
    /// would in DuckDB.
    pub fn close_detached(&self) {
        if self
            .detached
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
        {
            return;
        }
        drop(self.detached_open());
    }

    /// Detaches the database called `name`: removes it and closes it once no transaction
    /// uses it any more, writing a checkpoint if `checkpoint` (`checkpoint_on_shutdown`) is
    /// on (`DatabaseManager::DetachDatabase`). `None` if there is no such database.
    pub fn detach(&self, name: impl AsRef<[u8]>, checkpoint: bool) -> Option<Result<()>> {
        let _guard = self.attach_lock.lock().unwrap_or_else(PoisonError::into_inner);
        // A database still loading is not attached yet in DuckDB (`remove` skips it).
        let database = self.remove(name)?;
        Some(self.retire(database, checkpoint))
    }

    /// The detached databases that are not closed yet. One whose other references are
    /// gone (they were held only briefly when it was detached) is closed now, as DuckDB
    /// closes it when its last reference goes away (`InvokeCloseIfLastReference`).
    fn detached_open(&self) -> Vec<Arc<AttachedDatabase>> {
        let mut detached = self.detached.lock().unwrap_or_else(PoisonError::into_inner);
        let mut open = Vec::new();
        detached.retain(|(weak, checkpoint)| {
            let Some(database) = weak.upgrade() else {
                return false;
            };
            if database.is_closed() {
                return false;
            }
            if !matches!(
                AttachedDatabase::close_if_last_reference(database, *checkpoint),
                Ok(false)
            ) {
                return false;
            }
            match weak.upgrade() {
                Some(database) if !database.is_closed() => {
                    open.push(database);
                    true
                }
                _ => false,
            }
        });
        open
    }

    /// Detaches `database` if it is still attached (`ptr_eq`) under its name.
    pub fn detach_if_current(&self, database: &Arc<AttachedDatabase>, checkpoint: bool) {
        let _guard = self.attach_lock.lock().unwrap_or_else(PoisonError::into_inner);
        let current = self.get(database.name());
        if current.is_some_and(|current| Arc::ptr_eq(&current, database))
            && let Some(removed) = self.remove(database.name())
        {
            let _ = removed.close(checkpoint, CloseAction::TryCheckpoint);
        }
    }

    /// Renames the database called `name` to `new_name` (`DatabaseManager::RenameDatabase`).
    /// `Ok(false)` if there is no such database.
    pub fn rename(&self, name: &[u8], new_name: &[u8]) -> Result<bool> {
        if is_reserved_name(new_name) {
            return Err(Error::binder(byte_format!(
                "Database name \"{new_name}\" cannot be used because it is a reserved name"
            )));
        }
        let _guard = self.attach_lock.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(database) = self.get(name) else {
            return Ok(false);
        };
        if self.get(new_name).is_some() {
            return Err(Error::binder(byte_format!(
                "Failed to rename database \"{name}\" to \"{new_name}\": database with new name already exists"
            )));
        }
        database.catalog.rename(new_name);
        RENAMES.fetch_add(1, Ordering::Release);
        Ok(true)
    }

    /// Removes the database called `name`.
    pub fn remove(&self, name: impl AsRef<[u8]>) -> Option<Arc<AttachedDatabase>> {
        let mut databases = self.write();
        let position = databases.iter().position(|database| {
            database.name().eq_ignore_ascii_case(name.as_ref()) && !database.is_loading()
        })?;
        Some(databases.remove(position))
    }

    /// The name for a database of another system, or `None` when `IF NOT EXISTS` finds it taken.
    pub(crate) fn new_remote_name(
        &self,
        info: &AttachInfo,
        path: &[u8],
        options: &AttachOptions,
    ) -> Result<Option<ByteString>> {
        let name = if info.name.is_empty() {
            database_name(path)
        } else {
            info.name.clone()
        };
        if is_reserved_name(&name) {
            return Err(Error::binder(byte_format!(
                "Attached database name \"{name}\" cannot be used because it is a reserved name"
            )));
        }
        if let Some(existing) = self.get(&name) {
            if info.on_conflict == OnCreateConflict::ErrorOnConflict {
                return Err(Error::binder(byte_format!(
                    "Failed to attach database: database with name \"{name}\" already exists"
                )));
            }
            let conflicting = match options.access {
                AccessMode::ReadOnly => !existing.read_only,
                AccessMode::ReadWrite => existing.read_only,
                AccessMode::Automatic => false,
            };
            if conflicting {
                return Err(Error::binder(byte_format!(
                    "Database \"{name}\" is already attached with a different access mode"
                )));
            }
            if info.on_conflict == OnCreateConflict::IgnoreOnConflict {
                return Ok(None);
            }
        }
        Ok(Some(name))
    }

    /// Registers the database of another system, in place of one of the same name.
    fn add_remote(
        &self,
        catalog: Arc<Catalog>,
        path: ByteString,
        storage: DatabaseStorage,
        options: &AttachOptions,
        instance: &crate::database::DatabaseInstance,
    ) -> Result<Arc<AttachedDatabase>> {
        catalog.set_attach_info(roastedduck_catalog::AttachedInfo {
            path: path.clone(),
            read_only: options.read_only(),
            hidden: options.hidden,
            options: options
                .kept
                .iter()
                .map(|(name, value)| Ok((name.clone(), value.to_varchar_bytes()?)))
                .collect::<Result<_>>()?,
            ..Default::default()
        });
        if let Some((schema, table)) = &options.default_table {
            catalog.set_default_table(schema, table);
        }
        catalog.finalize_registration();
        let database = Arc::new(AttachedDatabase {
            path,
            // It is not a file.
            resolved_path: ByteString::new(),
            catalog,
            storage,
            read_only: options.read_only(),
            is_initial: std::sync::atomic::AtomicBool::new(false),
            validity: ValidChecker::default(),
            instance_validity: instance.validity.clone(),
            closing: std::sync::atomic::AtomicBool::new(false),
            closed: std::sync::atomic::AtomicBool::new(false),
            close_lock: Arc::default(),
            loading: Mutex::new(false),
            loaded: std::sync::Condvar::new(),
            log_manager: self.log_manager.clone(),
            external_resource: Mutex::default(),
        });
        let previous = {
            let mut databases = self.write();
            let index = databases
                .iter()
                .position(|d| d.name().eq_ignore_ascii_case(&database.name()));
            let previous = index.map(|index| databases.remove(index));
            databases.push(database.clone());
            previous
        };
        // Taking leave of another system may take a while.
        if let Some(previous) = previous {
            let _ = previous.close(true, CloseAction::TryCheckpoint);
        }
        Ok(database)
    }

    /// Opens a Quack server as a database. `connect` creates its catalog, which takes a few
    /// requests: other databases can be attached in the meantime.
    pub fn attach_quack(
        &self,
        info: &AttachInfo,
        path: &[u8],
        options: &AttachOptions,
        instance: &crate::database::DatabaseInstance,
        connect: impl FnOnce(&Arc<Catalog>) -> Result<Arc<crate::quack::catalog::QuackCatalog>>,
    ) -> Result<Option<Arc<AttachedDatabase>>> {
        let Some(name) = self.new_remote_name(info, path, options)? else {
            return Ok(None);
        };
        let catalog = Arc::new(Catalog::unregistered_remote(&name, self.oid_allocator.clone())?);
        let quack = connect(&catalog)?;
        catalog.set_backend(quack.clone())?;
        let _guard = self.attach_lock.lock().unwrap_or_else(PoisonError::into_inner);
        // The name may be taken by now.
        if self.new_remote_name(info, path, options)?.is_none() {
            return Ok(None);
        }
        let uri = quack.uri().into();
        self.add_remote(catalog, uri, DatabaseStorage::Quack(quack), options, instance)
            .map(Some)
    }

    /// Opens the Postgres database at `path` and registers it
    /// (`DatabaseManager::AttachDatabase`). `find_secret` looks for the secret that another
    /// one refers to. Returns `None` when `IF NOT EXISTS` found the name taken.
    #[allow(clippy::too_many_arguments, reason = "what the statement and the session say")]
    pub fn attach_postgres(
        &self,
        info: &AttachInfo,
        path: &[u8],
        options: &AttachOptions,
        config: &crate::postgres::attach::AttachConfig,
        secret: Option<&crate::secrets::KeyValueSecret>,
        find_secret: impl FnOnce(&str) -> Result<Option<crate::secrets::KeyValueSecret>>,
        instance: &Arc<crate::database::DatabaseInstance>,
        client: &Arc<roastedduck_function::FunctionClient>,
    ) -> Result<Option<Arc<AttachedDatabase>>> {
        use crate::postgres::secret_storage::{self, PostgresSecretStorage};
        let _guard = self.attach_lock.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(name) = self.new_remote_name(info, path, options)? else {
            return Ok(None);
        };
        let attached = String::from_utf8_lossy(name.as_bytes()).into_owned();
        let catalog = Arc::new(Catalog::unregistered_remote(&name, self.oid_allocator.clone())?);
        let path = std::str::from_utf8(path)
            .map_err(|_| Error::invalid_input("Invalid Postgres connection string"))?;
        let instance_ref = Arc::downgrade(instance);
        let endpoint =
            crate::postgres::auth::Endpoint::new(instance_ref.clone(), &attached, path, secret, find_secret)?;
        let postgres = crate::postgres::catalog::PgCatalog::new(
            &catalog,
            endpoint,
            config,
            crate::postgres::pool::from_client(client)?,
            instance.env.buffer_manager.clone(),
            options.read_only(),
            client,
        )?;
        let has_secrets = secret_storage::initialize(
            &postgres,
            &config.secret_table,
            config.explicit_secret_table,
            &attached,
        )?;
        catalog.set_backend(postgres.clone())?;
        let storage = DatabaseStorage::Postgres(postgres);
        let shown = roastedduck_postgres::conninfo::redacted(path).as_bytes().into();
        let database = self.add_remote(catalog, shown, storage, options, instance)?;
        if has_secrets {
            let storage = PostgresSecretStorage::new(instance_ref, attached, config.secret_table.clone());
            instance.secrets.register_postgres_storage(storage);
        }
        Ok(Some(database))
    }

    /// Opens the database at `path` (`""` or `:memory:` for an in-memory one) as `name`
    /// and registers it (`DatabaseManager::AttachDatabase`); a file database is loading
    /// until the caller ends it. Returns `None` when `IF NOT EXISTS` found the name taken,
    /// or `OR REPLACE` the file attached already. Either waits for a database of the name
    /// that is still loading (DuckDB's `InsertDatabasePath` loop).
    pub fn attach(
        &self,
        name: &[u8],
        path: &[u8],
        options: &AttachOptions,
        on_conflict: OnCreateConflict,
        database: &crate::Database,
    ) -> Result<Option<Arc<AttachedDatabase>>> {
        loop {
            match self.attach_once(name, path, options, on_conflict, database)? {
                AttachStep::Done(database) => return Ok(database),
                AttachStep::Loading(existing) => existing.wait_loaded(),
            }
        }
    }

    fn attach_once(
        &self,
        name: &[u8],
        path: &[u8],
        options: &AttachOptions,
        on_conflict: OnCreateConflict,
        database: &crate::Database,
    ) -> Result<AttachStep> {
        // `storage.waiting_to_attach_latency`: the time a file attach waits until no other
        // attach or detach is under way (DuckDB's ATTACH-delay step around
        // `InsertDatabasePath`).
        let mut waiting = (!path.is_empty() && path != b":memory:").then(|| {
            roastedduck_common::profiling::start_timer(
                roastedduck_common::profiling::metric::STORAGE_WAITING_TO_ATTACH_LATENCY,
            )
        });
        let _guard = self.attach_lock.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(timer) = &mut waiting {
            timer.end();
        }
        let is_memory = path == b":memory:";
        let path = if is_memory {
            ByteString::new()
        } else {
            // `FileSystem::ExpandPath`: `~` (with `home_directory`) and `file:` URLs.
            roastedduck_function::file_system::expand_path_bytes(path)
        };
        let name = if name.is_empty() {
            database_name(&path)
        } else {
            ByteString::from(name)
        };
        if is_reserved_name(&name) {
            return Err(Error::binder(byte_format!(
                "Attached database name \"{name}\" cannot be used because it is a reserved name"
            )));
        }
        if path.is_empty() && options.read_only() {
            return Err(Error::catalog(
                "Cannot launch in-memory database in read-only mode!",
            ));
        }
        let resolved_path = canonical_path(&path);
        if let Some(existing) = self.get(&name) {
            if matches!(
                on_conflict,
                OnCreateConflict::IgnoreOnConflict | OnCreateConflict::ReplaceOnConflict
            ) {
                if existing.is_loading() {
                    return Ok(AttachStep::Loading(existing));
                }
                let conflicting = match options.access {
                    AccessMode::ReadOnly => !existing.read_only,
                    AccessMode::ReadWrite => existing.read_only,
                    AccessMode::Automatic => false,
                };
                if conflicting {
                    let mode = |read_only: bool| if read_only { "READ_ONLY" } else { "READ_WRITE" };
                    return Err(Error::binder(byte_format!(
                        "Database \"{name}\" is already attached in {} mode, cannot re-attach in {} mode",
                        mode(existing.read_only),
                        mode(options.read_only())
                    )));
                }
            }
            if let Some((schema, table)) = &options.default_table {
                existing.catalog.set_default_table(schema, table);
            }
            // A replacing attach needs the threshold of the attached database.
            if on_conflict == OnCreateConflict::ReplaceOnConflict
                && let Some(new) = options.vacuum_rebuild_indexes
            {
                let previous = existing.storage.vacuum_rebuild_index_threshold();
                if previous != new {
                    return Err(Error::binder(byte_format!(
                        "Cannot re-attach with a different vacuum_rebuild_indexes setting (previous: {previous}, new: {new})"
                    )));
                }
            }
            // `Catalog::HasConflictingAttachOptions`: replacing a database by itself keeps the
            // attached database (and the transactions using it).
            let is_duckdb = options.db_type.as_ref().is_none_or(|ty| ty == "duckdb");
            let same_path = match &existing.storage {
                DatabaseStorage::File(_) => !path.is_empty() && existing.resolved_path == resolved_path,
                DatabaseStorage::InMemory(_) => is_memory,
                DatabaseStorage::Postgres(_) | DatabaseStorage::Quack(_) => false,
            };
            if on_conflict == OnCreateConflict::ReplaceOnConflict && is_duckdb && same_path {
                return Ok(AttachStep::Done(None));
            }
            if on_conflict == OnCreateConflict::IgnoreOnConflict {
                return Ok(AttachStep::Done(None));
            }
        }
        // A plain ATTACH registers the file path before the name, so a file conflict is
        // reported first (`InsertDatabasePath`, then the catalog set's `CreateEntry`).
        let name_taken = if on_conflict == OnCreateConflict::ReplaceOnConflict {
            None
        } else {
            self.get(&name).map(|existing| existing.name().clone())
        };
        // `DatabaseFilePathManager::InsertDatabasePath`: a file is attached once, unless
        // every attach is read-only.
        // The match is taken out of the list first: the lock is not held while closing
        // detached databases or looking the name up again (a writer may be waiting).
        let detached = if path.is_empty() {
            Vec::new()
        } else {
            self.detached_open()
        };
        let conflict = || {
            let attached = self.read();
            attached
                .iter()
                .chain(detached.iter())
                .find(|database| {
                    // A transaction that ends meanwhile may have closed a detached one: its
                    // file is free again.
                    !database.is_closed()
                        && database.resolved_path == resolved_path
                        && !(database.read_only && options.read_only())
                })
                .cloned()
        };
        if !path.is_empty()
            && let Some(existing) = conflict()
        {
            let existing = &existing;
            // `DatabaseFilePathManager::InsertDatabasePath`: the same name with IF NOT EXISTS
            // finds the file still held by a detached database. An attached one returned above.
            if on_conflict == OnCreateConflict::IgnoreOnConflict
                && existing.name().eq_ignore_ascii_case(name.as_bytes())
            {
                return Err(Error::new_bytes(
                    ErrorKind::ResourceInUse,
                    byte_format!(
                        "Unique file handle conflict: Cannot attach \"{name}\" - the database file \"{path}\" is in the \
                          process of being detached"
                    ),
                ));
            }
            return Err(Error::new_bytes(
                ErrorKind::ResourceInUse,
                byte_format!(
                    "Unique file handle conflict: Cannot attach \"{name}\" - the database file \"{path}\" is already \
                      attached by database \"{}\"",
                    existing.name()
                ),
            ));
        }
        if let Some(error) = &options.storage_error {
            return Err(error.clone());
        }
        if let Some(existing) = name_taken {
            // `StorageOptions::Initialize` checks the options before the name is entered.
            if !path.is_empty() {
                crate::storage::storage_options(options)?;
            }
            return Err(Error::binder(byte_format!(
                "Failed to attach database: database with name \"{existing}\" already exists"
            )));
        }
        let catalog = Arc::new(Catalog::unregistered(
            name.clone(),
            Arc::clone(&self.oid_allocator),
        )?);
        let buffer_manager = &database.instance().env.buffer_manager;
        let storage = if path.is_empty() {
            let storage = Arc::new(InMemoryStorageManager::new(
                buffer_manager.clone(),
                options.compress == Some(true),
            ));
            catalog.set_io(Arc::clone(storage.io()))?;
            DatabaseStorage::InMemory(storage)
        } else {
            if options.compress.is_some() {
                return Err(Error::invalid_input(
                    "COMPRESS can only be set for in-memory databases",
                ));
            }
            // Resolve provider availability only once a file really needs
            // opening, after all no-op and conflicting ATTACH checks.
            if options.encryption_key.is_some() {
                database.check_encrypted_attach(options.read_only())?;
                if options.file_io.mode == roastedduck_storage::database_io::FileIoMode::Mmap {
                    self.log_manager.warn_global(byte_format!(
                        "MMAP IO_MODE is incompatible with encryption; falling back to BUFFERED_IO for \"{path}\""
                    ))?;
                }
            }
            let storage = open_storage(&path, options, buffer_manager.clone(), &catalog)?;
            catalog.set_io(Arc::clone(storage.io()))?;
            catalog.set_storage(&storage);
            DatabaseStorage::File(storage)
        };
        if let Some((schema, table)) = &options.default_table {
            catalog.set_default_table(schema, table);
        }
        let tags = storage
            .file()
            .map(|storage| {
                // `SingleFileBlockManager::AddStorageVersionTag`.
                vec![(
                    "storage_version".to_owned(),
                    storage.block_manager().storage_version().name(true),
                )]
            })
            .unwrap_or_default();
        // `DuckCatalog::GetEncryptionCipher`: an in-memory database given a key counts
        // as encrypted, with no cipher.
        let cipher = match storage.file() {
            Some(storage) => storage
                .block_manager()
                .encryption()
                .map(|encryption| encryption.cipher.name().to_owned()),
            None => options
                .encryption_key
                .as_ref()
                .map(|_| roastedduck_crypto::CipherType::Invalid.name().to_owned()),
        };
        let loading = storage.file().is_some();
        catalog.set_attach_info(roastedduck_catalog::AttachedInfo {
            path: path.clone(),
            read_only: options.read_only(),
            hidden: options.hidden,
            options: options
                .kept
                .iter()
                .map(|(name, value)| Ok((name.clone(), value.to_varchar_bytes()?)))
                .collect::<Result<_>>()?,
            tags,
            cipher,
        });
        catalog.finalize_registration();
        let database = Arc::new(AttachedDatabase {
            // Again: what a link points to may not have existed before.
            resolved_path: canonical_path(&path),
            path,
            catalog,
            storage,
            read_only: options.read_only(),
            is_initial: std::sync::atomic::AtomicBool::new(false),
            validity: ValidChecker::default(),
            instance_validity: Arc::clone(&database.instance().validity),
            closing: std::sync::atomic::AtomicBool::new(false),
            closed: std::sync::atomic::AtomicBool::new(false),
            close_lock: Arc::default(),
            // The caller replays the file's WAL, then ends loading.
            loading: Mutex::new(loading),
            loaded: std::sync::Condvar::new(),
            log_manager: Arc::clone(&self.log_manager),
            external_resource: Mutex::default(),
        });
        let mut databases = self.write();
        // `ATTACH OR REPLACE` (`FinalizeAttach`): a database file replaces the attached one
        // once it is loaded (`finish_attach`); an in-memory one at once.
        if !database.is_loading()
            && let Some(position) = databases
                .iter()
                .position(|existing| existing.name().eq_ignore_ascii_case(name.as_bytes()))
        {
            let old = databases.remove(position);
            let _ = self.retire(old, true);
        }
        databases.push(Arc::clone(&database));
        Ok(AttachStep::Done(Some(database)))
    }

    /// Ends the loading of `database` (`FinalizeAttach`): every connection finds it now, in
    /// place of the database of its name it replaces (`ATTACH OR REPLACE`), which closes
    /// once no transaction uses it, as its last reference goes away in DuckDB.
    pub fn finish_attach(&self, database: &Arc<AttachedDatabase>) {
        // Serialized with attaches and detaches, which read the list while they hold it.
        let _guard = self.attach_lock.lock().unwrap_or_else(PoisonError::into_inner);
        let mut databases = self.write();
        let name = database.name();
        let mut index = 0;
        while index < databases.len() {
            let other = &databases[index];
            if !Arc::ptr_eq(other, database)
                && !other.is_loading()
                && other.name().eq_ignore_ascii_case(&name)
            {
                let old = databases.remove(index);
                let _ = self.retire(old, true);
            } else {
                index += 1;
            }
        }
        database.finish_loading();
    }

    /// Removes `database`, whose loading failed: the database it would have replaced stays.
    pub fn remove_loading(&self, database: &Arc<AttachedDatabase>) {
        let _guard = self.attach_lock.lock().unwrap_or_else(PoisonError::into_inner);
        self.write().retain(|other| !Arc::ptr_eq(other, database));
        database.finish_loading();
    }
}

/// What one attempt of [`DatabaseManager::attach`] came to.
enum AttachStep {
    Done(Option<Arc<AttachedDatabase>>),
    /// A database of the name is still loading: wait for it, then try again.
    Loading(Arc<AttachedDatabase>),
}

/// Whether `database` is attached as far as a connection sees: a database still loading
/// only to the connection replaying its WAL (`loading`), for which it also hides the
/// database it replaces under the same name (`ATTACH OR REPLACE`, which DuckDB swaps in
/// only after `Initialize`).
fn is_visible(databases: &[Arc<AttachedDatabase>], database: &AttachedDatabase, loading: bool) -> bool {
    if database.is_loading() {
        return loading;
    }
    !loading
        || !databases.iter().any(|other| {
            other.is_loading()
                && !std::ptr::eq(Arc::as_ptr(other), std::ptr::from_ref(database))
                && other.name().eq_ignore_ascii_case(&database.name())
        })
}

/// The absolute form of a database path, for recognising the same file under different
/// names (the parent directory resolved, the file itself may not exist yet).
fn canonical_path(path: &[u8]) -> ByteString {
    if path.is_empty() {
        return ByteString::new();
    }
    if roastedduck_function::file_system::is_remote_file(path) {
        return roastedduck_function::file_system::canonicalize_path_bytes(path);
    }
    let Ok(path) = roastedduck_common::native_file_path(path) else {
        return path.into();
    };
    if let Ok(resolved) = std::fs::canonicalize(&path) {
        return resolved.as_os_str().as_encoded_bytes().into();
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(file)) => {
            let parent = if parent.as_os_str().is_empty() {
                std::path::Path::new(".")
            } else {
                parent
            };
            std::fs::canonicalize(parent).map_or_else(
                |_| path.as_os_str().as_encoded_bytes().into(),
                |parent| parent.join(file).as_os_str().as_encoded_bytes().into(),
            )
        }
        _ => path.as_os_str().as_encoded_bytes().into(),
    }
}

/// Names attached databases cannot have (`DatabaseManager::CheckReservedName`).
fn is_reserved_name(name: impl AsRef<[u8]>) -> bool {
    ["system", "temp", "main"]
        .iter()
        .any(|reserved| reserved.as_bytes().eq_ignore_ascii_case(name.as_ref()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A commit that did not write its WAL records is not reported as done when another
    /// commit's failure invalidated the instance before its checkpoint.
    #[test]
    fn a_commit_without_wal_records_fails_in_an_invalidated_instance() -> Result<()> {
        let path = std::env::temp_dir().join(format!("invalidated-commit-{}.db", std::process::id()));
        let database = crate::Database::open(path.as_os_str().as_encoded_bytes(), &crate::Config::default())?;
        database.connect()?.query("CREATE TABLE t(i INTEGER)")?;
        let instance = database.instance();
        let attached = instance
            .databases
            .get(instance.default_database_name())
            .expect("the initial database");
        let wal = attached
            .storage
            .file()
            .and_then(|storage| storage.wal())
            .expect("a WAL");
        let commit = || {
            let checkpoint = attached.catalog.locks().checkpoint.exclusive();
            attached.checkpoint_after_commit(&instance.transactions, checkpoint, &mut wal.lock())
        };
        commit()?;
        attached.instance_validity.invalidate(b"a failed commit");
        let error = commit().expect_err("the changes are not stored");
        assert_eq!(error.kind(), ErrorKind::Fatal);
        assert!(error.to_string().contains("a failed commit"), "{error}");
        drop(database);
        for suffix in ["", ".wal"] {
            let mut file = path.clone().into_os_string();
            file.push(suffix);
            let _ = std::fs::remove_file(file);
        }
        Ok(())
    }
}
