//! The storage of an attached database (DuckDB's `SingleFileStorageManager`): of a file,
//! the block manager, the metadata manager and the I/O manager of its tables; of an
//! in-memory database, the I/O manager and the estimated size of its changes.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use roastedduck_buffer::{BufferManager, InMemoryBlockManager};
use roastedduck_common::Result;
use roastedduck_crypto::EncryptionVersion;
use roastedduck_serde::{SerializationOptions, StorageCompatibility, StorageVersion};

use crate::compression::CompressionConfig;
use crate::data_table::TableIoManager;
use crate::encryption::EncryptionOptions;
use crate::metadata::{MetaBlockPointer, MetadataManager};
use crate::single_file_block_manager::{BlockManagerOptions, SingleFileBlockManager};
use crate::storage_info::DEFAULT_BLOCK_ALLOC_SIZE;
use crate::wal::{WriteAheadLog, checkpoint_wal_path, recovery_wal_path, wal_path};

/// How a database file is opened (DuckDB's `StorageManagerOptions`).
#[derive(Clone, Debug)]
pub struct StorageOptions {
    pub file_io: crate::database_io::FileIoOptions,
    pub read_only: bool,
    pub block_alloc_size: usize,
    /// The `STORAGE_VERSION` to write; `None` keeps the file's (and gives a new file
    /// [`StorageOptions::default_storage_version`]).
    pub storage_version: Option<StorageVersion>,
    /// The storage version of a new file without `STORAGE_VERSION`: that of the
    /// `storage_compatibility_version` setting (`config.options.storage_compatibility`).
    pub default_storage_version: StorageVersion,
    pub row_group_size: u64,
    /// The key and cipher of an encrypted file (`ENCRYPTION_KEY`).
    pub encryption: Option<EncryptionOptions>,
}

impl Default for StorageOptions {
    fn default() -> Self {
        Self {
            file_io: crate::database_io::FileIoOptions::default(),
            read_only: false,
            block_alloc_size: DEFAULT_BLOCK_ALLOC_SIZE,
            storage_version: None,
            default_storage_version: StorageVersion::DEFAULT,
            row_group_size: crate::DEFAULT_ROW_GROUP_SIZE,
            encryption: None,
        }
    }
}

impl StorageOptions {
    /// Resolves the encryption version of an encrypted file
    /// (`StorageOptions::SetEncryptionVersion`): encryption needs storage v1.4.0 or
    /// later, and encryption version 1 needs v1.5.0; without a `STORAGE_VERSION` a new
    /// file gets the default storage version (at least v1.5.0) and an existing one keeps
    /// its own. `storage_version_given` is the `STORAGE_VERSION` option.
    pub fn set_encryption_version(&mut self, storage_version_given: Option<&str>) -> Result<()> {
        if self
            .storage_version
            .is_none_or(|version| version < StorageVersion::V1_4_0)
            && let Some(given) = storage_version_given
        {
            return Err(roastedduck_common::Error::invalid_input(
                roastedduck_common::byte_format!(
                    "Explicit provided STORAGE_VERSION (\"{given}\") and ENCRYPTION_KEY (storage >= v1.4.0) are not \
                 compatible"
                ),
            ));
        }
        let Some(encryption) = &mut self.encryption else {
            return Ok(());
        };
        let requested = encryption.version;
        let mut target = if requested == EncryptionVersion::None {
            EncryptionVersion::V0_1
        } else {
            requested
        };
        if target == EncryptionVersion::V0_1
            && let Some(version) = self.storage_version
            && version < StorageVersion::V1_5_0
        {
            match storage_version_given {
                Some(given) if requested == target => {
                    return Err(roastedduck_common::Error::invalid_input(
                        roastedduck_common::byte_format!(
                            "Explicit provided STORAGE_VERSION (\"{given}\") is not compatible with \
                         'debug_encryption_version = v1' (storage >= v1.5.0)"
                        ),
                    ));
                }
                Some(_) => {}
                // encryption version needs to be lowered, because storage version < v1.5.0
                None => target = EncryptionVersion::V0_0,
            }
        }
        encryption.version = target;
        Ok(())
    }

    /// The storage version of a new file (`SingleFileStorageManager::LoadDatabase`): the
    /// `STORAGE_VERSION`, else the default, which the default encryption format raises to
    /// v1.5.0.
    pub fn new_file_storage_version(&self) -> StorageVersion {
        if let Some(version) = self.storage_version {
            return version;
        }
        if self.encryption.is_some() && self.default_storage_version < StorageVersion::V1_5_0 {
            return StorageVersion::V1_5_0;
        }
        self.default_storage_version
    }
}

/// Where a checkpoint is aborted for testing (DuckDB's `CheckpointAbort`, the
/// `debug_checkpoint_abort` setting).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CheckpointAbort {
    #[default]
    NoAbort,
    BeforeTruncate,
    BeforeHeader,
    AfterFreeListWrite,
    BeforeWalFinish,
    BeforeMovingRecovery,
    BeforeDeletingCheckpointWal,
    BeforeHeaderNonFatal,
    InMemoryCheckpoint,
    /// A commit crashes after writing its WAL entries, before the `WAL_FLUSH` that commits
    /// them (`DEBUG_ABORT_BEFORE_WAL_FLUSH`, see `WriteAheadLog::set_abort_before_flush`).
    BeforeWalFlush,
}

impl CheckpointAbort {
    /// Every value with its `EnumUtil` name.
    pub const ALL: [(Self, &'static str); 10] = [
        (Self::NoAbort, "NONE"),
        (Self::BeforeTruncate, "BEFORE_TRUNCATE"),
        (Self::BeforeHeader, "BEFORE_HEADER"),
        (Self::AfterFreeListWrite, "AFTER_FREE_LIST_WRITE"),
        (Self::BeforeWalFinish, "BEFORE_WAL_FINISH"),
        (Self::BeforeMovingRecovery, "BEFORE_MOVING_RECOVERY"),
        (
            Self::BeforeDeletingCheckpointWal,
            "BEFORE_DELETING_CHECKPOINT_WAL",
        ),
        (Self::BeforeHeaderNonFatal, "BEFORE_HEADER_NON_FATAL"),
        (Self::InMemoryCheckpoint, "IN_MEMORY_CHECKPOINT"),
        (Self::BeforeWalFlush, "BEFORE_WAL_FLUSH"),
    ];

    /// `EnumUtil::FromString<CheckpointAbort>` (case-insensitive).
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .find(|(_, candidate)| candidate.eq_ignore_ascii_case(name))
            .map(|(value, _)| *value)
    }

    /// The error a checkpoint aborted at `self` fails with.
    pub fn error(self) -> roastedduck_common::Error {
        use roastedduck_common::{Error, ErrorKind};
        let fatal = |message: &str| Error::new(ErrorKind::Fatal, message.to_owned());
        match self {
            Self::BeforeHeader => {
                fatal("Checkpoint aborted before header write because of PRAGMA checkpoint_abort flag")
            }
            Self::BeforeHeaderNonFatal => Error::new(
                ErrorKind::Io,
                "Checkpoint aborted before header write (non-fatal) because of PRAGMA checkpoint_abort flag",
            ),
            Self::AfterFreeListWrite => {
                fatal("Checkpoint aborted after free list write because of PRAGMA checkpoint_abort flag")
            }
            // DuckDB reports the abort before the WAL finish with the truncate message.
            Self::BeforeTruncate | Self::BeforeWalFinish => {
                fatal("Checkpoint aborted before truncate because of PRAGMA checkpoint_abort flag")
            }
            Self::BeforeMovingRecovery => fatal(
                "Checkpoint aborted before moving recovery file because of PRAGMA checkpoint_abort flag",
            ),
            Self::BeforeDeletingCheckpointWal => fatal(
                "Checkpoint aborted before deleting checkpoint file because of PRAGMA checkpoint_abort flag",
            ),
            Self::InMemoryCheckpoint => Error::new(
                ErrorKind::Io,
                "In-memory checkpoint aborted because of PRAGMA debug_checkpoint_abort flag",
            ),
            Self::BeforeWalFlush => fatal("Simulated crash before WAL_FLUSH write"),
            Self::NoAbort => Error::internal("no checkpoint abort"),
        }
    }

    /// Fails with [`CheckpointAbort::error`] when the checkpoint aborts at `point`.
    pub fn check(self, point: Self) -> roastedduck_common::Result<()> {
        if self == point { Err(self.error()) } else { Ok(()) }
    }
}

/// The settings checkpoints of a database follow (DuckDB's `experimental_metadata_reuse`
/// and `force_column_metadata_reuse`).
#[allow(clippy::struct_excessive_bools, reason = "independent settings, as DuckDB's")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckpointConfig {
    /// Unchanged row groups and tables keep their metadata.
    pub metadata_reuse: bool,
    /// Unchanged columns of changed row groups keep their metadata (storage version
    /// v1.4.0 or later).
    pub force_column_metadata_reuse: bool,
    /// `max_vacuum_tasks`.
    pub max_vacuum_tasks: u64,
    /// `debug_checkpoint_abort`.
    pub abort: CheckpointAbort,
    /// `debug_checkpoint_sleep_ms`: how long a checkpoint waits once commits went to the
    /// checkpoint WAL, before it writes anything.
    pub sleep_ms: u64,
    /// `geometry_minimum_shredding_size`: the rows a row group needs before its GEOMETRY
    /// columns are shredded; negative disables shredding.
    pub geometry_minimum_shredding_size: i64,
    /// `force_checkpoint` (`PRAGMA force_checkpoint`): a checkpoint is written even when
    /// the WAL is empty.
    pub force: bool,
    /// `debug_verify_blocks`: after writing its header, a checkpoint verifies that every
    /// block of the file is accounted for (`SingleFileBlockManager::VerifyBlocks`).
    pub verify_blocks: bool,
}

impl Default for CheckpointConfig {
    fn default() -> Self {
        Self {
            metadata_reuse: true,
            force_column_metadata_reuse: false,
            max_vacuum_tasks: 100,
            abort: CheckpointAbort::NoAbort,
            sleep_ms: 0,
            geometry_minimum_shredding_size: 30_000,
            force: false,
            verify_blocks: false,
        }
    }
}

/// The storage of one database file.
#[derive(Debug)]
pub struct StorageManager {
    path: roastedduck_common::ByteString,
    block_manager: Arc<SingleFileBlockManager>,
    metadata: Arc<MetadataManager>,
    io: Arc<TableIoManager>,
    /// Whether the file was created by this open.
    created: bool,
    /// The WAL, set up once the existing one was replayed.
    wal: OnceLock<Arc<WriteAheadLog>>,
    checkpoint_config: Mutex<CheckpointConfig>,
    /// Held by the checkpoint that runs: checkpoints of the database run one at a time.
    checkpoint_running: Mutex<()>,
}

impl StorageManager {
    /// Opens the database file at `path`, creating it if it does not exist
    /// (`SingleFileStorageManager::LoadDatabase`).
    pub fn open(
        path: impl AsRef<[u8]>,
        buffer_manager: BufferManager,
        options: StorageOptions,
    ) -> Result<Self> {
        let path = path.as_ref();
        let file_system = crate::file_system::DatabaseFileSystem::for_path(path);
        let exists = file_system.exists(path)?;
        let created = !exists && !options.read_only;
        let mut file_io = options.file_io;
        // Never decrypt into a shared file mapping.
        if options.encryption.is_some() && file_io.mode == crate::database_io::FileIoMode::Mmap {
            file_io.mode = crate::database_io::FileIoMode::Buffered;
        }
        let block_options = BlockManagerOptions {
            file_io,
            read_only: options.read_only,
            block_alloc_size: options.block_alloc_size,
            // When creating a new database we default to the configured storage version.
            storage_version: if created {
                Some(options.new_file_storage_version())
            } else {
                options.storage_version
            },
        };
        if created {
            // A WAL without its database file belongs to nothing.
            file_system.remove_if_exists(&wal_path(path))?;
        }
        let keys = buffer_manager.encryption_keys();
        let block_manager = Arc::new(if created {
            SingleFileBlockManager::create_new(path, block_options, options.encryption, keys)?
        } else {
            SingleFileBlockManager::load_existing(path, block_options, options.encryption, keys)?
        });
        let metadata = Arc::new(MetadataManager::new(
            Arc::clone(&block_manager),
            buffer_manager.clone(),
        ));
        if !created {
            block_manager.load_free_list(&metadata)?;
        }
        let io = Arc::new(TableIoManager::for_file(
            buffer_manager,
            Arc::clone(&block_manager),
            options.row_group_size,
        ));
        Ok(Self {
            path: path.into(),
            block_manager,
            metadata,
            io,
            created,
            wal: OnceLock::new(),
            checkpoint_config: Mutex::default(),
            checkpoint_running: Mutex::default(),
        })
    }

    /// Waits until no other checkpoint of the database runs; the checkpoint runs while the
    /// guard is held. Checkpoints that hold the checkpoint lock exclusively exclude each
    /// other already; one written when the database closes does not take it.
    pub fn checkpoint_running(&self) -> MutexGuard<'_, ()> {
        self.checkpoint_running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The path of the WAL (`GetWALPath`).
    pub fn wal_path(&self) -> roastedduck_common::ByteString {
        wal_path(&self.path)
    }

    /// The path of the WAL commits are written to while a checkpoint runs
    /// (`GetCheckpointWALPath`).
    pub fn checkpoint_wal_path(&self) -> roastedduck_common::ByteString {
        checkpoint_wal_path(&self.path)
    }

    /// The path the WAL and the checkpoint WAL are merged into when a checkpoint that
    /// ran concurrently with commits failed (`GetRecoveryWALPath`).
    pub fn recovery_wal_path(&self) -> roastedduck_common::ByteString {
        recovery_wal_path(&self.path)
    }

    /// Sets up the WAL after replay: `size` bytes of it are kept; with
    /// `requires_truncate` anything after them is cut off before the next write.
    pub fn init_wal(&self, size: u64, requires_truncate: bool) -> Result<Arc<WriteAheadLog>> {
        let wal = Arc::new(WriteAheadLog::new(
            self.wal_path(),
            self.checkpoint_wal_path(),
            Arc::clone(&self.block_manager),
            self.serialization_options(),
            size,
            requires_truncate,
        ));
        wal.set_abort_before_flush(self.checkpoint_config().abort == CheckpointAbort::BeforeWalFlush);
        self.wal
            .set(Arc::clone(&wal))
            .map_err(|_| roastedduck_common::Error::internal("the WAL is set up once"))?;
        Ok(wal)
    }

    /// The WAL, once set up.
    pub fn wal(&self) -> Option<&Arc<WriteAheadLog>> {
        self.wal.get()
    }

    pub fn path(&self) -> &[u8] {
        &self.path
    }

    pub fn block_manager(&self) -> &Arc<SingleFileBlockManager> {
        &self.block_manager
    }

    /// Sets how checkpoints of this database compress segments (`force_compression`).
    pub fn set_compression_config(&self, config: crate::compression::CompressionConfig) {
        self.block_manager.set_compression_config(config);
    }

    /// The settings checkpoints follow.
    pub fn checkpoint_config(&self) -> CheckpointConfig {
        *self
            .checkpoint_config
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Sets the settings checkpoints follow (and commits, for `before_wal_flush`).
    pub fn set_checkpoint_config(&self, config: CheckpointConfig) {
        *self
            .checkpoint_config
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = config;
        if let Some(wal) = self.wal.get() {
            wal.set_abort_before_flush(config.abort == CheckpointAbort::BeforeWalFlush);
        }
    }

    /// How a checkpoint writes the data of tables: `full_checkpoint` when no transaction
    /// needs older data (`CheckpointType::FULL_CHECKPOINT`), with the oldest active
    /// transaction's start time.
    pub fn table_write_settings(
        &self,
        full_checkpoint: bool,
        lowest_active_start: u64,
    ) -> crate::checkpoint::table_writer::TableWriteSettings {
        let config = self.checkpoint_config();
        crate::checkpoint::table_writer::TableWriteSettings {
            metadata_reuse: config.metadata_reuse,
            force_column_metadata_reuse: config.force_column_metadata_reuse,
            storage_version: self.block_manager.storage_version(),
            full_checkpoint,
            max_vacuum_tasks: config.max_vacuum_tasks,
            lowest_active_start,
            geometry_minimum_shredding_size: config.geometry_minimum_shredding_size,
        }
    }

    pub fn metadata(&self) -> &Arc<MetadataManager> {
        &self.metadata
    }

    /// Where tables of this database keep their data.
    pub fn io(&self) -> &Arc<TableIoManager> {
        &self.io
    }

    /// Whether the file did not exist before it was opened.
    pub fn is_new(&self) -> bool {
        self.created
    }

    pub fn is_read_only(&self) -> bool {
        self.block_manager.is_read_only()
    }

    /// The root of the catalog written by the last checkpoint (`GetMetaBlock`).
    pub fn meta_block(&self) -> MetaBlockPointer {
        MetaBlockPointer::new(self.block_manager.meta_block(), 0)
    }

    /// The serialization options of checkpoints and the WAL (`SerializationOptions(db)`).
    pub fn serialization_options(&self) -> SerializationOptions {
        SerializationOptions {
            serialize_enum_as_string: false,
            serialize_default_values: false,
            compatibility: StorageCompatibility::from_index(self.block_manager.storage_version()),
        }
    }
}

/// The storage of an in-memory database (DuckDB's `SingleFileStorageManager` of the
/// `:memory:` path): an `InMemoryBlockManager` with the latest storage version and no
/// WAL. Commits add an estimate of their changes to the WAL size instead, which decides
/// when a commit checkpoints (vacuums and, with `COMPRESS`, compresses) the tables
/// (`InMemoryCheckpointer`).
#[derive(Debug)]
pub struct InMemoryStorageManager {
    io: Arc<TableIoManager>,
    /// `ATTACH ... (COMPRESS)` (`CompressInMemory::COMPRESS`).
    compress: bool,
    /// The estimated size of the changes committed since the last checkpoint.
    wal_size: AtomicU64,
    checkpoint_config: Mutex<CheckpointConfig>,
    compression_config: Mutex<CompressionConfig>,
}

impl InMemoryStorageManager {
    /// `SingleFileStorageManager::LoadDatabase` of an in-memory database.
    pub fn new(buffer_manager: BufferManager, compress: bool) -> Self {
        Self::create(buffer_manager, compress, false)
    }

    /// The private temporary catalog is eligible for automatic vacuum
    /// but never contributes data to an attached database's WAL.
    pub fn temporary(buffer_manager: BufferManager) -> Self {
        Self::create(buffer_manager, false, true)
    }

    fn create(buffer_manager: BufferManager, compress: bool, temporary: bool) -> Self {
        let mut io = TableIoManager::new(buffer_manager, Arc::new(InMemoryBlockManager::default()));
        io.temporary = temporary;
        Self {
            io: Arc::new(io),
            compress,
            wal_size: AtomicU64::new(0),
            checkpoint_config: Mutex::default(),
            compression_config: Mutex::default(),
        }
    }

    /// Where tables of this database keep their data.
    pub fn io(&self) -> &Arc<TableIoManager> {
        &self.io
    }

    /// Whether checkpoints compress the table data (`CompressionIsEnabled`).
    pub fn compression_is_enabled(&self) -> bool {
        self.compress
    }

    /// The estimated size of the changes committed since the last checkpoint
    /// (`GetWALSize`).
    pub fn wal_size(&self) -> u64 {
        self.wal_size.load(Ordering::Acquire)
    }

    /// Adds the estimated size of a commit (`AddWALSize`).
    pub fn add_wal_size(&self, size: u64) {
        self.wal_size.fetch_add(size, Ordering::AcqRel);
    }

    /// `SetWALSize`.
    pub fn set_wal_size(&self, size: u64) {
        self.wal_size.store(size, Ordering::Release);
    }

    /// The settings checkpoints follow.
    pub fn checkpoint_config(&self) -> CheckpointConfig {
        *self
            .checkpoint_config
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Sets the settings checkpoints follow.
    pub fn set_checkpoint_config(&self, config: CheckpointConfig) {
        *self
            .checkpoint_config
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = config;
    }

    /// The compression settings checkpoints follow.
    pub fn compression_config(&self) -> CompressionConfig {
        *self
            .compression_config
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Sets how checkpoints compress segments (`force_compression`).
    pub fn set_compression_config(&self, config: CompressionConfig) {
        *self
            .compression_config
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = config;
    }

    /// How a checkpoint writes the data of tables: `full_checkpoint` when no transaction
    /// needs older data (`CheckpointType::FULL_CHECKPOINT`), with the oldest active
    /// transaction's start time.
    pub fn table_write_settings(
        &self,
        full_checkpoint: bool,
        lowest_active_start: u64,
    ) -> crate::checkpoint::table_writer::TableWriteSettings {
        let config = self.checkpoint_config();
        crate::checkpoint::table_writer::TableWriteSettings {
            metadata_reuse: false,
            force_column_metadata_reuse: false,
            storage_version: self.io.storage_version(),
            full_checkpoint,
            max_vacuum_tasks: config.max_vacuum_tasks,
            lowest_active_start,
            geometry_minimum_shredding_size: config.geometry_minimum_shredding_size,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roastedduck_crypto::{CipherType, UserKey};

    fn encrypted(storage_version: Option<StorageVersion>, version: EncryptionVersion) -> StorageOptions {
        StorageOptions {
            storage_version,
            encryption: Some(EncryptionOptions {
                user_key: UserKey::new(b"asdf".to_vec()),
                cipher: CipherType::Invalid,
                version,
            }),
            ..StorageOptions::default()
        }
    }

    fn resolved(options: &StorageOptions) -> (Option<StorageVersion>, EncryptionVersion) {
        (
            options.storage_version,
            options
                .encryption
                .as_ref()
                .map_or(EncryptionVersion::None, |encryption| encryption.version),
        )
    }

    /// `StorageOptions::SetEncryptionVersion`, as `test_different_encryption_versions`
    /// and `attach_encryption_block_header` expect it.
    #[test]
    fn encryption_versions_follow_the_storage_version() {
        // Without a STORAGE_VERSION the file keeps its version (a new one gets the default).
        let mut options = encrypted(None, EncryptionVersion::None);
        options.set_encryption_version(None).unwrap();
        assert_eq!(resolved(&options), (None, EncryptionVersion::V0_1));
        assert_eq!(options.new_file_storage_version(), StorageVersion::V2_0_0);
        let mut options = encrypted(None, EncryptionVersion::V0_0);
        options.set_encryption_version(None).unwrap();
        assert_eq!(resolved(&options), (None, EncryptionVersion::V0_0));
        // The default encryption format needs at least v1.5.0.
        options.default_storage_version = StorageVersion::V1_0_0;
        assert_eq!(options.new_file_storage_version(), StorageVersion::V1_5_0);
        // v1.4.0 keeps encryption version 1 unless it is asked for explicitly.
        let mut options = encrypted(Some(StorageVersion::V1_4_0), EncryptionVersion::None);
        options.set_encryption_version(Some("v1.4.0")).unwrap();
        assert_eq!(
            resolved(&options),
            (Some(StorageVersion::V1_4_0), EncryptionVersion::V0_1)
        );
        let mut options = encrypted(Some(StorageVersion::V1_4_0), EncryptionVersion::V0_1);
        assert_eq!(
            options
                .set_encryption_version(Some("v1.4.0"))
                .unwrap_err()
                .to_string(),
            "Invalid Input Error: Explicit provided STORAGE_VERSION (\"v1.4.0\") is not compatible with \
             'debug_encryption_version = v1' (storage >= v1.5.0)"
        );
        let mut options = encrypted(Some(StorageVersion::V1_2_0), EncryptionVersion::None);
        assert_eq!(
            options
                .set_encryption_version(Some("v1.2.0"))
                .unwrap_err()
                .to_string(),
            "Invalid Input Error: Explicit provided STORAGE_VERSION (\"v1.2.0\") and ENCRYPTION_KEY (storage >= \
             v1.4.0) are not compatible"
        );
    }
}
