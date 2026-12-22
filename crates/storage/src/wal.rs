//! The write-ahead log (DuckDB's `WriteAheadLog`, the writing half of `WALWriteState`
//! and the entry framing of `WriteAheadLogDeserializer`).
//!
//! # Format
//! The WAL of `db.duckdb` is `db.duckdb.wal`. It starts with an unframed header object
//! (`WAL_VERSION`, the WAL version and, for files of version 67 and up, the identity and
//! checkpoint iteration of the database file it belongs to). Every following entry is
//! framed as `[u64 size][u64 checksum][payload]`; the payload is one object whose field
//! 100 is the [`WalType`]. A commit appends its entries followed by a `WAL_FLUSH` entry
//! and syncs the file; replay applies the entries up to the last complete flush.
//!
//! # Checkpoints
//! A checkpoint appends a `CHECKPOINT` entry with the root it will write, and commits go
//! to `db.duckdb.wal.checkpoint` while it runs. Once the checkpoint wrote its header, that
//! file replaces the WAL (or the WAL is removed if no commit wrote to it).
//!
//! # Entries
//! The entries that name catalog entries or carry their `CreateInfo` are generated from
//! DuckDB 2.0.1's `wal.json` ([`WalCheckpoint`], [`WalCreateTable`], [`WalDropTable`], ...,
//! re-exported here): from storage version v2.0.0 on they name an entry by its whole
//! `qualified_name` (the schema path and the name), before it by its schema and name.

use std::io::{BufReader, ErrorKind as IoErrorKind, Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::file_system::{DatabaseFileSystem, StorageFile};
use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_crypto::{CipherType, EncryptionNonce, EncryptionState, EncryptionTag, EncryptionVersion};
use roastedduck_function::registered_files::OpenFlags;
use roastedduck_serde::binary::BinarySerializer;
use roastedduck_ast::QualifiedName;
use roastedduck_serde::{Deserializer, SerializationOptions, SerializeObject, Serializer, StorageVersion};
use roastedduck_types::{DataChunk, LogicalType, Vector};

use crate::checkpoint::pointers::PersistentCollectionData;
use crate::checkpoint::stream::{ReadStream, StreamDeserializer};
use crate::checkpoint::vector_serde::{VectorCompression, serialize_chunk};
use crate::data_table::{DataTable, DataTableInfo};
use crate::encryption::FileEncryption;
use crate::metadata::MetaBlockPointer;
use crate::single_file_block_manager::SingleFileBlockManager;
use crate::storage_info::{DB_IDENTIFIER_LEN, checksum};

pub use crate::generated::wal::{
    WalCheckpoint, WalCreateMacro, WalCreateSchema, WalCreateSequence, WalCreateTable, WalCreateTableMacro,
    WalCreateTrigger, WalCreateType, WalCreateView, WalDropIndex, WalDropMacro, WalDropSchema, WalDropSequence,
    WalDropTable, WalDropTableMacro, WalDropTrigger, WalDropType, WalDropView, WalSequenceValue, WalUseTable,
};

/// The WAL version written (`WAL_VERSION_NUMBER`).
pub const WAL_VERSION_NUMBER: u64 = 2;
/// The version of the WAL of an encrypted file (`WAL_ENCRYPTED_VERSION_NUMBER`).
pub const WAL_ENCRYPTED_VERSION_NUMBER: u64 = 3;

/// The kind of a WAL entry (DuckDB's `WALType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum WalType {
    CreateTable = 1,
    DropTable = 2,
    CreateSchema = 3,
    DropSchema = 4,
    CreateView = 5,
    DropView = 6,
    CreateSequence = 8,
    DropSequence = 9,
    SequenceValue = 10,
    CreateMacro = 11,
    DropMacro = 12,
    CreateType = 13,
    DropType = 14,
    AlterInfo = 20,
    CreateTableMacro = 21,
    DropTableMacro = 22,
    CreateIndex = 23,
    DropIndex = 24,
    UseTable = 25,
    InsertTuple = 26,
    DeleteTuple = 27,
    UpdateTuple = 28,
    RowGroupData = 29,
    /// `CREATE_TRIGGER` (DuckDB 2.0).
    CreateTrigger = 30,
    /// `DROP_TRIGGER` (DuckDB 2.0).
    DropTrigger = 31,
    WalVersion = 98,
    Checkpoint = 99,
    WalFlush = 100,
}

impl WalType {
    /// The entry type stored as `value`.
    pub fn from_u8(value: u8) -> Option<Self> {
        Some(match value {
            1 => Self::CreateTable,
            2 => Self::DropTable,
            3 => Self::CreateSchema,
            4 => Self::DropSchema,
            5 => Self::CreateView,
            6 => Self::DropView,
            8 => Self::CreateSequence,
            9 => Self::DropSequence,
            10 => Self::SequenceValue,
            11 => Self::CreateMacro,
            12 => Self::DropMacro,
            13 => Self::CreateType,
            14 => Self::DropType,
            20 => Self::AlterInfo,
            21 => Self::CreateTableMacro,
            22 => Self::DropTableMacro,
            23 => Self::CreateIndex,
            24 => Self::DropIndex,
            25 => Self::UseTable,
            26 => Self::InsertTuple,
            27 => Self::DeleteTuple,
            28 => Self::UpdateTuple,
            29 => Self::RowGroupData,
            30 => Self::CreateTrigger,
            31 => Self::DropTrigger,
            98 => Self::WalVersion,
            99 => Self::Checkpoint,
            100 => Self::WalFlush,
            _ => return None,
        })
    }
}

fn io_error(message: impl Into<roastedduck_common::ByteString>) -> Error {
    Error::new_bytes(ErrorKind::Io, message.into())
}

/// The path of the WAL of the database file at `path` (`StorageManager::GetWALPath`).
pub fn wal_path(path: impl AsRef<[u8]>) -> roastedduck_common::ByteString {
    let path = path.as_ref();
    roastedduck_common::byte_format!("{path}.wal")
}

/// The path of the WAL written while a checkpoint runs (`GetCheckpointWALPath`).
pub fn checkpoint_wal_path(path: impl AsRef<[u8]>) -> roastedduck_common::ByteString {
    let path = path.as_ref();
    roastedduck_common::byte_format!("{path}.wal.checkpoint")
}

/// The path the WAL and the checkpoint WAL of a failed checkpoint are merged into before
/// they are replayed (`GetRecoveryWALPath`).
pub fn recovery_wal_path(path: impl AsRef<[u8]>) -> roastedduck_common::ByteString {
    let path = path.as_ref();
    roastedduck_common::byte_format!("{path}.wal.recovery")
}

// ------------------------------------------------------------------------------------
// Writing
// ------------------------------------------------------------------------------------

/// Stage at most one block of complete entries between writes. Framing
/// a single larger entry still needs space proportional to that entry.
const WAL_BUFFER_SIZE: usize = 256 * 1024;

trait WalSink: std::fmt::Debug {
    fn write_frames(&mut self, bytes: &[u8]) -> Result<()>;
}

/// Ordered records for a commit. During transaction commit the sink
/// writes framed bytes under the WAL lock, retaining the table context
/// and entry count across buffer boundaries.
#[derive(Debug)]
pub struct WalBatch<'a> {
    sink: Option<&'a mut dyn WalSink>,
    options: SerializationOptions,
    buffer: Vec<u8>,
    entries: u64,
    /// The table the last data entry referred to (`WALWriteState::current_table_info`).
    current_table: Option<Arc<DataTableInfo>>,
    /// How the entries are encrypted, for the WAL of an encrypted file.
    encryption: Option<FileEncryption>,
}

impl WalBatch<'_> {
    pub fn new(options: SerializationOptions) -> Self {
        Self {
            sink: None,
            options,
            buffer: Vec::new(),
            entries: 0,
            current_table: None,
            encryption: None,
        }
    }

    /// The serialization options of the entries.
    pub fn options(&self) -> &SerializationOptions {
        &self.options
    }

    /// Whether no entry was added.
    pub fn is_empty(&self) -> bool {
        self.entries == 0
    }

    /// Adds an entry of type `wal_type` whose remaining properties `write` writes
    /// (`WriteAheadLogSerializer`).
    pub fn entry(
        &mut self,
        wal_type: WalType,
        write: impl FnOnce(&mut dyn Serializer) -> Result<()>,
    ) -> Result<()> {
        let payload = serialize_entry(&self.options, wal_type, write)?;
        match &self.encryption {
            Some(encryption) => frame_encrypted_entry(&mut self.buffer, &payload, encryption)?,
            None => frame_entry(&mut self.buffer, &payload),
        }
        self.entries += 1;
        if self.buffer.len() >= WAL_BUFFER_SIZE {
            self.drain_frames()?;
        }
        Ok(())
    }

    fn drain_frames(&mut self) -> Result<()> {
        if let Some(sink) = &mut self.sink
            && !self.buffer.is_empty()
        {
            sink.write_frames(&self.buffer)?;
            if self.buffer.capacity() > 2 * WAL_BUFFER_SIZE {
                self.buffer = Vec::new();
            } else {
                self.buffer.clear();
            }
        }
        Ok(())
    }

    /// Makes `table` the target of the following data entries, writing `USE_TABLE` if it
    /// is not already (`WALWriteState::SwitchTable`).
    pub fn switch_table(&mut self, table: &Arc<DataTableInfo>) -> Result<()> {
        if self
            .current_table
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, table))
        {
            return Ok(());
        }
        self.use_table(table)
    }

    /// Writes `USE_TABLE` for `table` (`WriteSetTable`): the table's schema path (its
    /// schema key expanded) and its name.
    pub fn use_table(&mut self, table: &Arc<DataTableInfo>) -> Result<()> {
        let entry = WalUseTable {
            qualified_name: QualifiedName::from_qualification(table.schema_name().path(), table.table_name()),
        };
        self.entry(WalType::UseTable, |s| entry.serialize_fields(s))?;
        self.current_table = Some(Arc::clone(table));
        Ok(())
    }

    /// `INSERT_TUPLE` of `chunk` (`WriteInsert`).
    pub fn insert(&mut self, chunk: &DataChunk) -> Result<()> {
        self.entry(WalType::InsertTuple, |s| {
            s.write_object_property(101, "chunk", |s| serialize_chunk(s, chunk, VectorCompression::Flat))
        })
    }

    /// `ROW_GROUP_DATA` of row groups an optimistic write stored (`WriteRowGroupData`).
    pub fn row_group_data(&mut self, data: &PersistentCollectionData) -> Result<()> {
        if data.row_group_data.is_empty() {
            return Err(Error::internal("ROW_GROUP_DATA without row groups"));
        }
        self.entry(WalType::RowGroupData, |s| {
            s.write_object_property(101, "row_group_data", |s| data.serialize_fields(s))
        })
    }

    /// `DELETE_TUPLE` of the rows `row_ids` (`WriteDelete`).
    pub fn delete(&mut self, row_ids: &[i64]) -> Result<()> {
        let mut ids = Vector::flat(LogicalType::BIGINT, row_ids.len());
        ids.values_mut::<i64>()[..row_ids.len()].copy_from_slice(row_ids);
        let chunk = DataChunk::new(vec![ids], row_ids.len());
        self.entry(WalType::DeleteTuple, |s| {
            s.write_object_property(101, "chunk", |s| serialize_chunk(s, &chunk, VectorCompression::Flat))
        })
    }

    /// `UPDATE_TUPLE` of the column at `column_path`; `chunk` holds the new values and the
    /// row ids (`WriteUpdate`).
    pub fn update(&mut self, column_path: &[u64], chunk: &DataChunk) -> Result<()> {
        self.entry(WalType::UpdateTuple, |s| {
            s.write_list_property(101, "column_indexes", column_path.len(), |s, index| {
                s.write_u64(column_path[index]);
                Ok(())
            })?;
            s.write_object_property(102, "chunk", |s| serialize_chunk(s, chunk, VectorCompression::Flat))
        })
    }

    /// `SEQUENCE_VALUE` (`WriteSequenceValue`).
    pub fn sequence_value(
        &mut self,
        schema: &roastedduck_ast::SchemaKey,
        name: impl AsRef<[u8]>,
        usage_count: u64,
        counter: i64,
        last_value: Option<i64>,
    ) -> Result<()> {
        // The sequence's schema path (its schema key expanded) and its name.
        let entry = WalSequenceValue {
            qualified_name: QualifiedName::from_qualification(schema.path(), name.as_ref()),
            usage_count,
            counter,
            last_value,
        };
        self.entry(WalType::SequenceValue, |s| entry.serialize_fields(s))
    }
}

/// Row groups of one table an optimistic write stored and a commit moved into the table
/// (DuckDB's `OptimisticallyWrittenRowGroupData`).
#[derive(Debug)]
struct OptimisticallyWrittenRowGroupData {
    table: Arc<DataTable>,
    /// The row id of the first row.
    start: u64,
    count: u64,
    data: PersistentCollectionData,
}

/// What a commit logs differently because of optimistic writes (DuckDB's
/// `SingleFileStorageCommitState`): the row groups that moved into tables as they are,
/// logged as `ROW_GROUP_DATA` instead of their rows.
#[derive(Debug, Default)]
pub struct StorageCommitState {
    row_group_data: Vec<OptimisticallyWrittenRowGroupData>,
}

impl StorageCommitState {
    /// Records that `count` rows from row id `start` of `table` are the stored row groups
    /// `data` (`AddRowGroupData`).
    pub(crate) fn add_row_group_data(
        &mut self,
        table: &Arc<DataTable>,
        start: u64,
        count: u64,
        data: PersistentCollectionData,
    ) {
        self.row_group_data.push(OptimisticallyWrittenRowGroupData {
            table: Arc::clone(table),
            start,
            count,
            data,
        });
    }

    /// The stored row groups at row id `start` of `table`, with their row count
    /// (`GetRowGroupData`).
    pub fn row_group_data(
        &self,
        table: &Arc<DataTable>,
        start: u64,
    ) -> Option<(u64, &PersistentCollectionData)> {
        self.row_group_data
            .iter()
            .find(|entry| Arc::ptr_eq(&entry.table, table) && entry.start == start)
            .map(|entry| (entry.count, &entry.data))
    }

    /// Whether stored row groups were moved into tables (`HasRowGroupData`).
    pub fn has_row_group_data(&self) -> bool {
        !self.row_group_data.is_empty()
    }
}

/// Serializes one entry object.
fn serialize_entry(
    options: &SerializationOptions,
    wal_type: WalType,
    write: impl FnOnce(&mut dyn Serializer) -> Result<()>,
) -> Result<Vec<u8>> {
    let mut serializer = BinarySerializer::new(options.clone());
    serializer.begin();
    {
        let s: &mut dyn Serializer = &mut serializer;
        s.write_property(100, "wal_type", &(wal_type as u8))?;
        write(s)?;
    }
    serializer.end();
    Ok(serializer.into_bytes())
}

/// Appends `payload` with its size and checksum (`ChecksumWriter::Flush`).
fn frame_entry(buffer: &mut Vec<u8>, payload: &[u8]) {
    buffer.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    buffer.extend_from_slice(&checksum(payload).to_le_bytes());
    buffer.extend_from_slice(payload);
}

/// Appends `payload` framed as an entry of the encrypted WAL (`ChecksumWriter::
/// FlushEncrypted`): its size, the nonce, the encrypted checksum and payload, and the tag
/// of GCM. The nonce has the file's encryption version; the state is always version 1.
fn frame_encrypted_entry(buffer: &mut Vec<u8>, payload: &[u8], encryption: &FileEncryption) -> Result<()> {
    let state = EncryptionState::new(
        encryption.cipher,
        roastedduck_crypto::DEFAULT_ENCRYPTION_KEY_LENGTH,
        EncryptionVersion::V0_1,
    )?;
    let nonce = EncryptionNonce::random(encryption.cipher, encryption.version)?;
    buffer.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    buffer.extend_from_slice(nonce.stored());
    let start = buffer.len();
    buffer.extend_from_slice(&checksum(payload).to_le_bytes());
    buffer.extend_from_slice(payload);
    let tag = state.encrypt(&nonce, &encryption.key, &mut buffer[start..])?;
    if encryption.cipher == CipherType::Gcm {
        buffer.extend_from_slice(&tag.0);
    }
    Ok(())
}

#[derive(Debug, Default)]
struct WalState {
    /// The open file, opened by the first write (`Initialize`).
    file: Option<StorageFile>,
    /// While a checkpoint runs, commits are written to the checkpoint WAL
    /// (`.wal.checkpoint`), which becomes the WAL once the checkpoint completes: the
    /// checkpoint iteration it belongs to, the one after the checkpoint's start
    /// (`WriteAheadLog::checkpoint_iteration`).
    checkpoint_iteration: Option<u64>,
    /// The size of the WAL (`StorageManager::GetWALSize`).
    size: u64,
    /// Entries written since the WAL was last emptied (`GetWALEntriesCount`).
    entries: u64,
    /// The entries of the last commit.
    last_commit_entries: u64,
    /// The bytes the last commit appended.
    last_commit_size: u64,
    /// The file is cut to `size` when it is opened (`UNINITIALIZED_REQUIRES_TRUNCATE`):
    /// replay stopped at a torn or failed entry.
    requires_truncate: bool,
    /// Set when a checkpoint failed: the database is invalidated and nothing more is
    /// written (the WAL keeps the checkpoint marker last).
    failed: Option<roastedduck_common::ByteString>,
    /// `RECOVERY_MODE NO_WAL_WRITES`: commits are not logged, only their size counted so
    /// that checkpoints still happen (`AddWALSize`).
    no_writes: bool,
    /// `debug_checkpoint_abort = 'before_wal_flush'`: the next commit writes its entries
    /// without the `WAL_FLUSH` that commits them, and fails as if the process crashed.
    abort_before_flush: bool,
}

/// The WAL of a database file.
#[derive(Debug)]
pub struct WriteAheadLog {
    path: roastedduck_common::ByteString,
    /// The WAL commits are written to while a checkpoint runs (`GetCheckpointWALPath`).
    checkpoint_path: roastedduck_common::ByteString,
    block_manager: Arc<SingleFileBlockManager>,
    options: SerializationOptions,
    state: Mutex<WalState>,
}

impl WriteAheadLog {
    /// The WAL at `path` whose existing contents are `size` bytes; with
    /// `requires_truncate` anything after them is cut off before the next write.
    /// `checkpoint_path` is where commits go while a checkpoint runs.
    pub fn new(
        path: roastedduck_common::ByteString,
        checkpoint_path: roastedduck_common::ByteString,
        block_manager: Arc<SingleFileBlockManager>,
        options: SerializationOptions,
        size: u64,
        requires_truncate: bool,
    ) -> Self {
        Self {
            path,
            checkpoint_path,
            block_manager,
            options,
            state: Mutex::new(WalState {
                size,
                requires_truncate,
                ..WalState::default()
            }),
        }
    }

    pub fn path(&self) -> &[u8] {
        &self.path
    }

    /// The block manager of the database file the WAL belongs to.
    pub fn block_manager(&self) -> &Arc<SingleFileBlockManager> {
        &self.block_manager
    }

    /// A batch for the entries of one commit.
    pub fn batch<'a>(&self) -> WalBatch<'a> {
        WalBatch {
            encryption: self.block_manager.encryption().cloned(),
            ..WalBatch::new(self.options.clone())
        }
    }

    /// Whether commits crash before their `WAL_FLUSH` (`debug_checkpoint_abort =
    /// 'before_wal_flush'`).
    pub fn set_abort_before_flush(&self, abort: bool) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .abort_before_flush = abort;
    }

    /// Takes the WAL lock (`GetWALLock`): commits hold it while they write and publish
    /// their changes; checkpoints while they switch to the checkpoint WAL and back.
    pub fn lock(&self) -> WalGuard<'_> {
        WalGuard {
            wal: self,
            state: self.state.lock().unwrap_or_else(PoisonError::into_inner),
        }
    }

    /// The size of the WAL (`GetWALSize`).
    pub fn size(&self) -> u64 {
        self.lock().state.size
    }

    /// The header object (`WriteHeader`); it is not framed. A checkpoint WAL names its
    /// `checkpoint_iteration`, the WAL the iteration of the database file.
    fn header(&self, checkpoint_iteration: Option<u64>) -> Result<Vec<u8>> {
        let mut serializer = BinarySerializer::new(self.options.clone());
        serializer.begin();
        {
            let s: &mut dyn Serializer = &mut serializer;
            s.write_property(100, "wal_type", &(WalType::WalVersion as u8))?;
            let version = if self.block_manager.encryption().is_some() {
                WAL_ENCRYPTED_VERSION_NUMBER
            } else {
                WAL_VERSION_NUMBER
            };
            s.write_property(101, "version", &version)?;
            if self.block_manager.storage_version_number() >= StorageVersion::V1_3_0 {
                let identifier = self.block_manager.db_identifier();
                s.write_list_property(102, "db_identifier", DB_IDENTIFIER_LEN, |s, index| {
                    s.write_u8(identifier[index]);
                    Ok(())
                })?;
                let iteration =
                    checkpoint_iteration.unwrap_or_else(|| self.block_manager.checkpoint_iteration());
                s.write_property(103, "checkpoint_iteration", &iteration)?;
            }
        }
        serializer.end();
        Ok(serializer.into_bytes())
    }
}

/// The WAL, locked.
#[derive(Debug)]
pub struct WalGuard<'a> {
    wal: &'a WriteAheadLog,
    state: MutexGuard<'a, WalState>,
}

/// Exclusive access to the uncommitted suffix of a WAL. A partial
/// write, serialization failure or failed commit must leave no records
/// for the next transaction to commit accidentally.
#[derive(Debug)]
struct PendingWrite<'g, 'w> {
    guard: &'g mut WalGuard<'w>,
    start: Option<u64>,
    logical_size: u64,
}

impl WalSink for PendingWrite<'_, '_> {
    fn write_frames(&mut self, bytes: &[u8]) -> Result<()> {
        if let Some(message) = &self.guard.state.failed {
            return Err(Error::new_bytes(ErrorKind::Io, message.clone()));
        }
        if self.guard.no_writes() {
            // Recovery can count WAL bytes without writing a physical file.
            self.logical_size += bytes.len() as u64;
            return Ok(());
        }
        if self.start.is_none() {
            // Resolve any torn tail and the physical position before taking
            // the rollback offset. The previous size can be an estimate.
            self.guard.file()?;
            self.start = Some(self.guard.size());
            self.guard.write_header()?;
        }
        self.guard.append(bytes)
    }
}

impl PendingWrite<'_, '_> {
    fn finish(&mut self, entries: u64) -> Result<()> {
        if entries == 0 {
            return Ok(());
        }
        let Some(start) = self.start else {
            self.guard.state.size += self.logical_size;
            self.guard.state.last_commit_size = self.logical_size;
            return Ok(());
        };
        self.guard.sync()?;
        self.start = None;
        if self.guard.state.abort_before_flush {
            // The crash injection deliberately preserves a durable tail
            // without a commit marker. Recovery must ignore it.
            const MESSAGE: &str = "Simulated crash before WAL_FLUSH write";
            self.guard.invalidate(MESSAGE);
            return Err(Error::new(ErrorKind::Fatal, MESSAGE));
        }
        self.guard.state.entries += entries;
        self.guard.state.last_commit_entries = entries;
        self.guard.state.last_commit_size = self.guard.size() - start;
        Ok(())
    }

    fn rollback(&mut self) -> Result<()> {
        if let Some(start) = self.start.take()
            && let Err(error) = self.guard.truncate(start).and_then(|()| self.guard.sync())
        {
            let message = roastedduck_common::byte_format!(
                "Could not restore WAL after failed commit: {}",
                error.raw_message_bytes()
            );
            self.guard.invalidate(message.clone());
            return Err(Error::new_bytes(ErrorKind::Fatal, message));
        }
        Ok(())
    }
}

impl Drop for PendingWrite<'_, '_> {
    fn drop(&mut self) {
        // Also protect the next commit if an embedding callback unwinds.
        let _ = self.rollback();
    }
}

impl WalGuard<'_> {
    /// The size of the WAL (`GetWALSize`).
    pub fn size(&self) -> u64 {
        self.state.size
    }

    /// The size of the WAL before the last commit: the size
    /// `SingleFileStorageManager::AutomaticCheckpoint` sees when that commit starts.
    pub fn size_before_last_commit(&self) -> u64 {
        self.state.size - self.state.last_commit_size
    }

    /// Entries written since the WAL was last emptied (`GetWALEntriesCount`).
    pub fn entries(&self) -> u64 {
        self.state.entries
    }

    /// Entries written since the WAL was last emptied, before the last commit: the count
    /// `SingleFileStorageManager::AutomaticCheckpoint` sees when that commit starts.
    pub fn entries_before_last_commit(&self) -> u64 {
        self.state.entries - self.state.last_commit_entries
    }

    /// Whether commits are not logged.
    pub fn no_writes(&self) -> bool {
        self.state.no_writes
    }

    /// Stops logging commits (`RecoveryMode::NO_WAL_WRITES`).
    pub fn set_no_writes(&mut self) {
        self.state.no_writes = true;
    }

    /// Refuses every further commit with `message`, after a checkpoint failed and
    /// invalidated the database.
    pub fn invalidate(&mut self, message: impl Into<roastedduck_common::ByteString>) {
        self.state.failed = Some(message.into());
    }

    /// The file commits are written to.
    fn path(&self) -> &[u8] {
        if self.state.checkpoint_iteration.is_some() {
            &self.wal.checkpoint_path
        } else {
            &self.wal.path
        }
    }

    /// Opens the file for appending (`Initialize`).
    fn file(&mut self) -> Result<&mut StorageFile> {
        if self.state.file.is_none() {
            let path = self.path().to_owned();
            let mut file = self
                .wal
                .block_manager
                .file_system()
                .open(
                    &path,
                    OpenFlags {
                        read: false,
                        write: true,
                        create: true,
                        truncate: false,
                    },
                )
                .map_err(|error| {
                    if let Some(callback) = crate::file_system::callback_error(&error) {
                        return callback;
                    }
                    io_error(roastedduck_common::byte_format!(
                        "Cannot open file \"{path}\": {}",
                        roastedduck_common::os_error_text(&error)
                    ))
                })?;
            if self.state.requires_truncate {
                file.set_len(self.state.size).map_err(|error| {
                    if let Some(callback) = crate::file_system::callback_error(&error) {
                        return callback;
                    }
                    io_error(roastedduck_common::byte_format!(
                        "Could not truncate file \"{path}\": {error}"
                    ))
                })?;
                self.state.requires_truncate = false;
            }
            let size = file.seek(SeekFrom::End(0)).map_err(|error| {
                if let Some(callback) = crate::file_system::callback_error(&error) {
                    return callback;
                }
                io_error(roastedduck_common::byte_format!(
                    "Could not seek in file \"{path}\": {error}"
                ))
            })?;
            self.state.size = size;
            self.state.file = Some(file);
        }
        self.state
            .file
            .as_mut()
            .ok_or_else(|| Error::internal("WAL file not open"))
    }

    /// Writes `bytes` at the end of the WAL.
    fn append(&mut self, bytes: &[u8]) -> Result<()> {
        let path = self.path().to_owned();
        self.file()?.write_all(bytes).map_err(|error| {
            if let Some(callback) = crate::file_system::callback_error(&error) {
                return callback;
            }
            io_error(roastedduck_common::byte_format!(
                "Could not write file \"{path}\": {error}"
            ))
        })?;
        self.state.size += bytes.len() as u64;
        // Log writes have a separate latency metric. The storage I/O
        // counters measure data and metadata block writes.
        Ok(())
    }

    /// Writes the header if the WAL is empty (`WriteHeader`).
    fn write_header(&mut self) -> Result<()> {
        self.file()?;
        if self.state.size > 0 {
            return Ok(());
        }
        let header = self.wal.header(self.state.checkpoint_iteration)?;
        self.append(&header)
    }

    /// Commit an already framed batch, including a checkpoint marker.
    pub fn commit(&mut self, batch: WalBatch<'_>) -> Result<()> {
        self.write_transaction(|target| {
            target.options = batch.options;
            target.encryption = batch.encryption;
            target.buffer = batch.buffer;
            target.entries = batch.entries;
            Ok(())
        })
    }

    /// The callback emits records and stamps the undo log. A `WAL_FLUSH`
    /// is appended only after the callback succeeds. No other writer or
    /// checkpoint can interleave with these writes.
    pub(crate) fn write_transaction(
        &mut self,
        write: impl FnOnce(&mut WalBatch<'_>) -> Result<()>,
    ) -> Result<()> {
        self.state.last_commit_entries = 0;
        self.state.last_commit_size = 0;
        let add_marker = !self.no_writes() && !self.state.abort_before_flush;
        let mut pending = PendingWrite { guard: self, start: None, logical_size: 0 };
        let result = (|| {
            let mut batch = pending.guard.wal.batch();
            batch.sink = Some(&mut pending);
            write(&mut batch)?;
            if !batch.is_empty() && add_marker {
                batch.entry(WalType::WalFlush, |_| Ok(()))?;
            }
            batch.drain_frames()?;
            Ok(batch.entries)
        })()
        .and_then(|entries| pending.finish(entries));
        if result.is_err() {
            pending.rollback()?;
        }
        result
    }

    fn sync(&mut self) -> Result<()> {
        let path = self.path().to_owned();
        self.file()?.sync_data().map_err(|error| {
            if let Some(callback) = crate::file_system::callback_error(&error) {
                return callback;
            }
            io_error(roastedduck_common::byte_format!(
                "Could not fsync file \"{path}\": {error}"
            ))
        })
    }

    /// Cuts the WAL to `size` bytes (`WriteAheadLog::Truncate`).
    pub fn truncate(&mut self, size: u64) -> Result<()> {
        let path = self.path().to_owned();
        let file = self.file()?;
        file.set_len(size)
            .and_then(|()| file.seek(SeekFrom::Start(size)).map(|_| ()))
            .map_err(|error| {
                if let Some(callback) = crate::file_system::callback_error(&error) {
                    return callback;
                }
                io_error(roastedduck_common::byte_format!(
                    "Could not truncate file \"{path}\": {error}"
                ))
            })?;
        self.state.size = size;
        self.state.last_commit_size = 0;
        Ok(())
    }

    /// Records that a checkpoint with root `meta_block` started and switches commits to
    /// the checkpoint WAL (`WALStartCheckpoint`): if the process dies before the
    /// checkpoint finishes, replay sees whether it completed, and replays the commits it
    /// did not include from the checkpoint WAL. An empty WAL gets the marker too (a
    /// forced checkpoint), so that commits during the checkpoint go to the checkpoint WAL
    /// of the next iteration. Returns whether commits were switched.
    pub fn start_checkpoint(&mut self, meta_block: MetaBlockPointer) -> Result<bool> {
        if self.state.checkpoint_iteration.is_some() {
            return Err(Error::internal(roastedduck_common::byte_format!(
                "Current WAL path \"{}\" does not match base WAL path \"{}\" in WALStartCheckpoint",
                self.wal.checkpoint_path,
                self.wal.path
            )));
        }
        let mut batch = self.wal.batch();
        batch.entry(WalType::Checkpoint, |s| WalCheckpoint { meta_block }.serialize_fields(s))?;
        // The marker is written even when commits are not (`WriteCheckpoint`), and it is
        // written and synced with `WriteCheckpoint` + `Flush` (`storage_manager.cpp:292-293`),
        // not a commit's `FlushCommit`: `debug_checkpoint_abort = 'before_wal_flush'` does
        // not apply to it.
        let no_writes = std::mem::take(&mut self.state.no_writes);
        let abort_before_flush = std::mem::take(&mut self.state.abort_before_flush);
        let result = self.commit(batch);
        self.state.no_writes = no_writes;
        self.state.abort_before_flush = abort_before_flush;
        result?;
        // A checkpoint WAL left by an earlier checkpoint is obsolete; the new one is
        // created by the first commit.
        self.wal
            .block_manager
            .file_system()
            .remove_if_exists(&self.wal.checkpoint_path)?;
        self.state.file = None;
        self.state.checkpoint_iteration = Some(self.wal.block_manager.checkpoint_iteration() + 1);
        self.reset_size();
        self.wal.block_manager.start_checkpoint();
        Ok(true)
    }

    /// Ends a checkpoint that switched to the checkpoint WAL (`WALFinishCheckpoint`):
    /// the checkpoint WAL, if commits wrote to it, replaces the WAL; otherwise the WAL is
    /// removed.
    pub fn finish_checkpoint(&mut self) -> Result<()> {
        self.state.file = None;
        self.state.checkpoint_iteration = None;
        self.reset_size();
        let fs = self.wal.block_manager.file_system();
        if !fs.exists(&self.wal.checkpoint_path)? {
            return fs.remove_if_exists(&self.wal.path);
        }
        fs.rename(&self.wal.checkpoint_path, &self.wal.path)
            .map_err(|error| {
                if let Some(callback) = crate::file_system::callback_error(&error) {
                    return callback;
                }
                io_error(roastedduck_common::byte_format!(
                    "Could not move file \"{}\" to \"{}\": {error}",
                    self.wal.checkpoint_path,
                    self.wal.path
                ))
            })?;
        // Open what is now the WAL again; it keeps the checkpoint WAL's entries.
        self.file().map(|_| ())
    }

    /// An empty WAL (`WriteAheadLog(storage_manager, path)` resets the size and entry
    /// count).
    fn reset_size(&mut self) {
        self.state.size = 0;
        self.state.entries = 0;
        self.state.last_commit_entries = 0;
        self.state.last_commit_size = 0;
        self.state.requires_truncate = false;
    }
}

// ------------------------------------------------------------------------------------
// Reading
// ------------------------------------------------------------------------------------

/// The header of a WAL (`ReplayVersion`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalHeader {
    pub version: u64,
    pub db_identifier: Option<[u8; DB_IDENTIFIER_LEN]>,
    pub checkpoint_iteration: Option<u64>,
}

/// Reads a WAL entry by entry (DuckDB's `BufferedFileReader` with the framing of
/// `GetEntryDeserializer`).
#[derive(Debug)]
pub struct WalReader {
    path: roastedduck_common::ByteString,
    reader: BufReader<StorageFile>,
    offset: u64,
    file_size: u64,
    /// The WAL's version: 1 for WALs of DuckDB before v0.10, whose entries are neither
    /// sized nor checksummed, 3 for the encrypted WAL (`ReplayState::wal_version`).
    version: u64,
    /// How the entries of an encrypted WAL are encrypted: the encryption of its database
    /// file.
    encryption: Option<FileEncryption>,
    /// The storage version of the database the WAL belongs to, which the entries' parse
    /// trees see (`Deserializer::storage_version`).
    storage_version: Option<roastedduck_serde::StorageVersion>,
}

impl ReadStream for WalReader {
    fn read_data(&mut self, buffer: &mut [u8]) -> Result<()> {
        if self.offset + buffer.len() as u64 > self.file_size {
            return Err(Error::serialization(
                "not enough data in file to deserialize result",
            ));
        }
        self.reader.read_exact(buffer).map_err(|error| {
            if let Some(callback) = crate::file_system::callback_error(&error) {
                return callback;
            }
            io_error(roastedduck_common::byte_format!(
                "Could not read file \"{}\": {error}",
                self.path
            ))
        })?;
        self.offset += buffer.len() as u64;
        Ok(())
    }
}

impl WalReader {
    /// Opens the WAL at `path`; `None` if there is none.
    pub fn open(path: impl AsRef<[u8]>) -> Result<Option<Self>> {
        let path = path.as_ref();
        Self::open_with_file_system(path, &DatabaseFileSystem::for_path(path))
    }

    fn open_with_file_system(path: &[u8], fs: &DatabaseFileSystem) -> Result<Option<Self>> {
        if fs.is_registered() && !fs.exists(path)? {
            return Ok(None);
        }
        let file = match fs.open(
            path,
            OpenFlags {
                read: true,
                write: false,
                create: false,
                truncate: false,
            },
        ) {
            Ok(file) => file,
            Err(error) if error.kind() == IoErrorKind::NotFound => return Ok(None),
            Err(error) => {
                if let Some(callback) = crate::file_system::callback_error(&error) {
                    return Err(callback);
                }
                return Err(io_error(roastedduck_common::byte_format!(
                    "Cannot open file \"{path}\": {}",
                    roastedduck_common::os_error_text(&error)
                )));
            }
        };
        let file_size = file.size().map_err(|error| {
            if let Some(callback) = crate::file_system::callback_error(&error) {
                return callback;
            }
            io_error(roastedduck_common::byte_format!(
                "Cannot open file \"{path}\": {}",
                roastedduck_common::os_error_text(&error)
            ))
        })?;
        Ok(Some(Self {
            path: path.into(),
            reader: BufReader::new(file),
            offset: 0,
            file_size,
            version: WAL_VERSION_NUMBER,
            encryption: None,
            storage_version: None,
        }))
    }

    /// Opens the WAL at `path` of the database file `block_manager`, whose encryption
    /// decrypts the entries of an encrypted WAL; `None` if there is no WAL.
    pub fn open_for(path: impl AsRef<[u8]>, block_manager: &SingleFileBlockManager) -> Result<Option<Self>> {
        let path = path.as_ref();
        Ok(
            Self::open_with_file_system(path, block_manager.file_system())?.map(|reader| Self {
                encryption: block_manager.encryption().cloned(),
                storage_version: Some(block_manager.storage_version()),
                ..reader
            }),
        )
    }

    pub fn path(&self) -> &[u8] {
        &self.path
    }

    /// The byte position of the next entry.
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// Whether everything was read.
    pub fn finished(&self) -> bool {
        self.offset >= self.file_size
    }

    /// Goes back to the start of the file.
    pub fn reset(&mut self) -> Result<()> {
        self.reader.seek(SeekFrom::Start(0)).map_err(|error| {
            if let Some(callback) = crate::file_system::callback_error(&error) {
                return callback;
            }
            io_error(roastedduck_common::byte_format!(
                "Could not seek in file \"{}\": {error}",
                self.path
            ))
        })?;
        self.offset = 0;
        Ok(())
    }

    /// Reads the header object (the first, unframed entry).
    pub fn read_header(&mut self) -> Result<WalHeader> {
        self.read_header_checked(|_| Ok(()))
    }

    /// [`WalReader::read_header`] that runs `check` on the header's fields before the end
    /// of the entry is read, as `ReplayVersion` checks them inside `ReplayEntry`: a header
    /// that does not belong to the database is that error, not a torn entry.
    pub fn read_header_checked(&mut self, check: impl FnOnce(&WalHeader) -> Result<()>) -> Result<WalHeader> {
        let mut deserializer = StreamDeserializer::new(self);
        deserializer.begin()?;
        let d: &mut dyn Deserializer = &mut deserializer;
        let wal_type: u8 = d.read_property(100, "wal_type")?;
        if wal_type != WalType::WalVersion as u8 {
            // DuckDB before v0.10 wrote no version entry: the first entry is data.
            self.reset()?;
            self.version = 1;
            return Ok(WalHeader {
                version: 1,
                db_identifier: None,
                checkpoint_iteration: None,
            });
        }
        let version: u64 = d.read_property(101, "version")?;
        let mut identifier = [0u8; DB_IDENTIFIER_LEN];
        let mut has_identifier = false;
        if d.on_optional_property_begin(102, "db_identifier")? {
            let count = d.on_list_begin()?;
            for index in 0..count {
                let Some(slot) = identifier.get_mut(index) else {
                    return Err(Error::new(
                        ErrorKind::DataCorruption,
                        "Corrupt file - database identifier in header out of range",
                    ));
                };
                *slot = d.read_u8()?;
                has_identifier = true;
            }
            d.on_list_end()?;
            d.on_optional_property_end(true)?;
        }
        let checkpoint_iteration: Option<u64> = d.read_optional(103, "checkpoint_iteration")?;
        let header = WalHeader {
            version,
            db_identifier: has_identifier.then_some(identifier),
            checkpoint_iteration,
        };
        check(&header)?;
        deserializer.end()?;
        self.version = version;
        Ok(header)
    }

    /// The WAL's version (1 for WALs written before v0.10).
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Reads the next entry with `read` (`GetEntryDeserializer`): from its sized and
    /// checksummed frame, or straight from the file for version 1.
    pub fn read_entry<R>(&mut self, read: impl FnOnce(&mut dyn Deserializer) -> Result<R>) -> Result<R> {
        let storage_version = self.storage_version;
        if self.version == 1 {
            let deserializer = StreamDeserializer::new(self);
            return match storage_version {
                Some(version) => read(&mut deserializer.with_storage_version(version)),
                None => read(&mut { deserializer }),
            };
        }
        let payload = self.next_entry()?;
        let deserializer = roastedduck_serde::binary::BinaryDeserializer::new(&payload);
        match storage_version {
            Some(version) => read(&mut deserializer.with_storage_version(version)),
            None => read(&mut { deserializer }),
        }
    }

    /// Reads the payload of the next entry and verifies its checksum
    /// (`GetEntryDeserializer`). A torn or empty entry is a serialization error, a checksum
    /// mismatch data corruption.
    pub fn next_entry(&mut self) -> Result<Vec<u8>> {
        if self.version == WAL_ENCRYPTED_VERSION_NUMBER {
            return self.next_encrypted_entry();
        }
        let mut size = [0u8; 8];
        self.read_data(&mut size)?;
        let mut stored = [0u8; 8];
        self.read_data(&mut stored)?;
        let size = u64::from_le_bytes(size);
        let stored = u64::from_le_bytes(stored);
        let offset = self.offset;
        if offset + size > self.file_size {
            return Err(Error::serialization(roastedduck_common::byte_format!(
                "Corrupt WAL file: entry size exceeded remaining data in file at byte position {offset} (found \
                 entry with size {size} bytes, file size {} bytes)",
                self.file_size
            )));
        }
        let mut payload = allocate_entry_buffer(size)?;
        self.read_data(&mut payload)?;
        let computed = checksum(&payload);
        if computed != stored {
            return Err(checksum_mismatch(offset, computed, stored));
        }
        Ok(payload)
    }

    /// Reads and decrypts the payload of the next entry of an encrypted WAL
    /// (`GetEntryDeserializer` of version 3): `[size][nonce][encrypted checksum and
    /// payload][tag of GCM]`. A torn entry is a serialization error, a wrong tag an
    /// invalid input error, a checksum mismatch data corruption.
    fn next_encrypted_entry(&mut self) -> Result<Vec<u8>> {
        let Some(encryption) = self.encryption.clone() else {
            return Err(io_error(roastedduck_common::byte_format!(
                "Cannot read the encrypted WAL \"{}\" of a database that is not encrypted",
                self.path
            )));
        };
        let mut size = [0u8; 8];
        self.read_data(&mut size)?;
        let size = u64::from_le_bytes(size);
        let ciphertext_size = size + 8;
        let offset = self.offset;
        let mut nonce = EncryptionNonce::new(encryption.cipher, encryption.version);
        self.read_data(nonce.stored_mut())?;
        let tag_size = if encryption.cipher == CipherType::Ctr {
            0
        } else {
            roastedduck_crypto::AES_TAG_LEN as u64
        };
        if offset + nonce.size() as u64 + ciphertext_size + tag_size > self.file_size {
            return Err(Error::serialization(roastedduck_common::byte_format!(
                "Corrupt Encrypted WAL file: entry size exceeded remaining data in file at byte position {offset} \
                 (found entry with size {size} bytes, file size {} bytes)",
                self.file_size
            )));
        }
        let state = EncryptionState::new(
            encryption.cipher,
            roastedduck_crypto::DEFAULT_ENCRYPTION_KEY_LENGTH,
            encryption.version,
        )?;
        let mut buffer = allocate_entry_buffer(ciphertext_size)?;
        // `AllocateEntryBuffer(state_p, size)` for the decrypted payload: an empty entry is
        // a torn tail here too.
        if size == 0 {
            return Err(empty_entry());
        }
        self.read_data(&mut buffer)?;
        if encryption.cipher == CipherType::Gcm {
            let mut tag = EncryptionTag::default();
            self.read_data(&mut tag.0)?;
            state.decrypt(&nonce, &encryption.key, &mut buffer, Some(&tag))?;
        } else {
            state.decrypt(&nonce, &encryption.key, &mut buffer, None)?;
        }
        let mut stored = [0u8; 8];
        stored.copy_from_slice(&buffer[..8]);
        let stored = u64::from_le_bytes(stored);
        let payload = buffer.split_off(8);
        let computed = checksum(&payload);
        if computed != stored {
            return Err(checksum_mismatch(offset, computed, stored));
        }
        Ok(payload)
    }
}

/// The error of an entry whose frame says it is empty (`AllocateEntryBuffer`,
/// `wal_replay.cpp:102-105`). A crash can leave zeroed bytes after the last complete
/// entry (a file system that extended the file before the data reached it), so this is a
/// serialization error: replay treats it as a torn tail and recovers up to the last
/// `WAL_FLUSH`, as it does for an entry cut short.
fn empty_entry() -> Error {
    Error::serialization("Corrupt WAL file: found an empty entry")
}

/// The buffer an entry of `size` bytes is read into (`AllocateEntryBuffer`): an empty
/// entry is a torn tail.
fn allocate_entry_buffer(size: u64) -> Result<Vec<u8>> {
    if size == 0 {
        return Err(empty_entry());
    }
    let size = usize::try_from(size).map_err(|_| Error::serialization("WAL entry too large"))?;
    Ok(vec![0u8; size])
}

/// A stored checksum that does not match the entry: data corruption, which replay never
/// skips (`wal_replay.cpp:137`, `:219`).
fn checksum_mismatch(offset: u64, computed: u64, stored: u64) -> Error {
    Error::new_bytes(
        ErrorKind::DataCorruption,
        roastedduck_common::byte_format!(
            "Corrupt WAL file: entry at byte position {offset} computed checksum {computed} does not match stored \
             checksum {stored}"
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use roastedduck_serde::binary::BinaryDeserializer;

    #[test]
    fn draining_keeps_record_bytes_and_counts() -> Result<()> {
        #[derive(Debug, Default)]
        struct Capture {
            bytes: Vec<u8>,
            writes: usize,
        }
        impl WalSink for Capture {
            fn write_frames(&mut self, bytes: &[u8]) -> Result<()> {
                self.writes += 1;
                self.bytes.extend_from_slice(bytes);
                Ok(())
            }
        }

        let mut expected = WalBatch::new(SerializationOptions::default());
        let mut capture = Capture::default();
        {
            let mut streamed = WalBatch::new(SerializationOptions::default());
            streamed.sink = Some(&mut capture);
            for n in 0..80 {
                let rows = (0..2048).map(|i| i + n * 2048).collect::<Vec<i64>>();
                expected.delete(&rows)?;
                streamed.delete(&rows)?;
                assert!(streamed.buffer.len() < WAL_BUFFER_SIZE);
            }
            expected.entry(WalType::WalFlush, |_| Ok(()))?;
            streamed.entry(WalType::WalFlush, |_| Ok(()))?;
            streamed.drain_frames()?;
            assert_eq!(streamed.entries, expected.entries);
            assert_eq!(streamed.buffer.len(), 0);
            assert!(!streamed.is_empty());
        }
        assert!(capture.writes > 1);
        assert_eq!(capture.bytes, expected.buffer);
        Ok(())
    }

    #[test]
    fn entries_are_framed_with_their_checksum() {
        let mut batch = WalBatch::new(SerializationOptions::default());
        batch.delete(&[1, 5]).unwrap();
        assert_eq!(batch.entries, 1);
        let size = u64::from_le_bytes(batch.buffer[..8].try_into().unwrap()) as usize;
        let stored = u64::from_le_bytes(batch.buffer[8..16].try_into().unwrap());
        let payload = &batch.buffer[16..];
        assert_eq!(payload.len(), size);
        assert_eq!(stored, checksum(payload));
        let mut deserializer = BinaryDeserializer::new(payload);
        deserializer.begin().unwrap();
        let wal_type: u8 = (&mut deserializer as &mut dyn Deserializer)
            .read_property(100, "wal_type")
            .unwrap();
        assert_eq!(WalType::from_u8(wal_type), Some(WalType::DeleteTuple));
    }

    /// The bytes of `entry` written for storage version `version`.
    fn entry_bytes(entry: &dyn SerializeObject, version: &str) -> Vec<u8> {
        let options = SerializationOptions {
            compatibility: roastedduck_serde::StorageCompatibility::from_version_name(version).unwrap(),
            ..SerializationOptions::default()
        };
        let mut serializer = BinarySerializer::new(options);
        serializer.begin();
        entry.serialize_fields(&mut serializer).unwrap();
        serializer.end();
        serializer.into_bytes()
    }

    fn read_entry<T: roastedduck_serde::DeserializeObject>(bytes: &[u8]) -> T {
        let mut deserializer = BinaryDeserializer::new(bytes);
        deserializer.begin().unwrap();
        let entry = T::deserialize_fields(&mut deserializer).unwrap();
        deserializer.end().unwrap();
        entry
    }

    #[test]
    fn entries_keep_their_whole_qualified_name() {
        // A nested schema path (`a.b`) survives from v2.0.0 on; older versions write the
        // innermost schema and the name (`LegacySchema()`, `LegacyName()`).
        let entry = WalDropTable {
            qualified_name: QualifiedName {
                path: vec!["a".into(), "b".into(), "t".into()],
            },
        };
        let read: WalDropTable = read_entry(&entry_bytes(&entry, "v2.0.0"));
        assert_eq!(read.qualified_name.path, entry.qualified_name.path);
        let read: WalDropTable = read_entry(&entry_bytes(&entry, "v1.5.0"));
        assert_eq!(read.qualified_name.path, vec!["b", "t"]);
        let schema = WalCreateSchema {
            schema: "b".into(),
            qualified_name: QualifiedName {
                path: vec!["a".into(), "b".into()],
            },
        };
        let read: WalCreateSchema = read_entry(&entry_bytes(&schema, "v2.0.0"));
        assert_eq!(read.qualified_name.path, vec!["a", "b"]);
        let read: WalCreateSchema = read_entry(&entry_bytes(&schema, "v1.5.0"));
        assert_eq!(read.qualified_name.path, Vec::<roastedduck_common::ByteString>::new());
        assert_eq!(read.schema, "b");
    }

    #[test]
    fn sequence_values_write_their_last_value_from_v2() {
        let entry = WalSequenceValue {
            qualified_name: QualifiedName {
                path: vec!["main".into(), "s".into()],
            },
            usage_count: 3,
            counter: 7,
            last_value: Some(6),
        };
        let read: WalSequenceValue = read_entry(&entry_bytes(&entry, "v2.0.0"));
        assert_eq!((read.usage_count, read.counter, read.last_value), (3, 7, Some(6)));
        assert_eq!(read.qualified_name.path, vec!["main", "s"]);
        let read: WalSequenceValue = read_entry(&entry_bytes(&entry, "v1.5.0"));
        assert_eq!((read.usage_count, read.counter, read.last_value), (3, 7, None));
        assert_eq!(read.qualified_name.path, vec!["main", "s"]);
        let unset = WalSequenceValue {
            last_value: None,
            ..entry
        };
        let read: WalSequenceValue = read_entry(&entry_bytes(&unset, "v2.0.0"));
        assert_eq!(read.last_value, None);
    }
}
