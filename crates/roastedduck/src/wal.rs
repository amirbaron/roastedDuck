//! Replaying the write-ahead log when a database file is opened (DuckDB's
//! `WriteAheadLogReplayer` and `WriteAheadLogDeserializer`).
//!
//! The WAL is read twice. The first pass only looks at the entries: it finds the end of
//! the last complete commit and a checkpoint marker, if a checkpoint was interrupted. If
//! that checkpoint completed, the WAL is obsolete, except for the commits made while it
//! ran, which are in the checkpoint WAL (`.wal.checkpoint`). Otherwise the second pass
//! applies the entries, committing at every `WAL_FLUSH`; a torn tail (a serialization
//! error) ends the replay and is cut off before the next write.

use std::sync::Arc;

use roastedduck_ast::{
    AlterInfo, AlterInfoKind, AlterTableInfo, CatalogType as AstCatalogType, CreateInfo, DropInfo,
    OnEntryNotFound, QualifiedName, SchemaKey, SqlStatement, SqlStatementKind,
};
use roastedduck_catalog::checkpoint::{read_create_info_property, replay_create_index};
use roastedduck_catalog::{Catalog, CatalogType, EntryKind, Transaction};
use roastedduck_common::{ByteString, Error, ErrorKind, Result};
use roastedduck_execution::operators::{
    CatalogTableCreator, CreateEntryAction, CreateSchemaAction, CreateSequenceAction, CreateViewAction,
    DdlAction, DropAction, TableCreator,
};
use roastedduck_function::registered_files::OpenFlags;
use roastedduck_serde::{DeserializeObject, Deserializer};
use roastedduck_storage::DataTable;
use roastedduck_storage::checkpoint::pointers::{PersistentCollectionData, deserialize_index_storage_info};
use roastedduck_storage::checkpoint::vector_serde::deserialize_chunk;
use roastedduck_storage::file_system::StorageFile;
use roastedduck_storage::index::{IndexBufferWriter, UnboundIndexStorage};
use roastedduck_storage::metadata::MetaBlockPointer;
use roastedduck_storage::storage_manager::{CheckpointAbort, StorageManager};
use roastedduck_storage::wal::{
    WAL_ENCRYPTED_VERSION_NUMBER, WAL_VERSION_NUMBER, WalCheckpoint, WalCreateMacro, WalCreateSchema,
    WalCreateSequence, WalCreateTable, WalCreateTableMacro, WalCreateType, WalCreateView, WalDropIndex,
    WalDropMacro, WalDropSchema, WalDropSequence, WalDropTable, WalDropTableMacro, WalDropType, WalDropView,
    WalReader, WalSequenceValue, WalType, WalUseTable,
};
use roastedduck_types::DataChunk;

use crate::attached::AttachedDatabase;
use crate::{Connection, Database};

fn io_error(message: impl Into<roastedduck_common::ByteString>) -> Error {
    Error::new_bytes(ErrorKind::Io, message.into())
}

/// `WriteAheadLogDeserializer::ThrowVersionError`.
fn version_error(checkpoint_iteration: u64, expected: u64) -> Error {
    let relation = if checkpoint_iteration < expected {
        "an older"
    } else {
        "a newer"
    };
    io_error(roastedduck_common::byte_format!(
        "This WAL was created for this database file, but the WAL checkpoint iteration does not match the \
         database file. That means the WAL was created for {relation} version of this database. File checkpoint \
         iteration: {expected}, WAL checkpoint iteration: {checkpoint_iteration}"
    ))
}

/// Which WAL a replay reads (DuckDB's `WALReplayState`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WalFile {
    /// The WAL of the database file.
    Main,
    /// The checkpoint WAL of a checkpoint that ran concurrently with commits, or the WAL
    /// it was moved or merged into: it may belong to the next checkpoint iteration.
    Checkpoint,
}

/// Replays the WAL of the database's file, if any, and sets up the WAL that commits are
/// logged to from now on (`WriteAheadLog::Replay`).
pub(crate) fn replay(database: &Database, attached: &Arc<AttachedDatabase>) -> Result<()> {
    let Some(storage) = attached.storage.file().cloned() else {
        return Ok(());
    };
    // `SingleFileStorageManager::LoadDatabase` times the replay.
    let _timer = roastedduck_common::profiling::start_timer(
        roastedduck_common::profiling::metric::STORAGE_ATTACH_REPLAY_WAL_LATENCY,
    );
    let replayed = match WalReader::open_for(storage.wal_path(), storage.block_manager())? {
        None => None,
        Some(reader) => replay_log(database, attached, &storage, reader, WalFile::Main)?,
    };
    let (size, requires_truncate) = if let Some(kept) = replayed {
        kept
    } else {
        // Nothing in the WAL is needed any more.
        if !storage.is_read_only() {
            storage
                .block_manager()
                .file_system()
                .remove_if_exists(&storage.wal_path())?;
        }
        (0, false)
    };
    let wal = storage.init_wal(size, requires_truncate)?;
    if !storage.is_read_only() {
        attached.catalog.set_wal(wal)?;
    }
    Ok(())
}

/// What the first pass found.
#[derive(Debug, Default)]
struct ScanState {
    /// The root of an interrupted checkpoint, with where its marker starts and ends.
    checkpoint: Option<(MetaBlockPointer, u64, u64)>,
    /// The end of the last complete commit before the checkpoint marker.
    checkpoint_truncate_offset: u64,
    /// The start of the last entry read.
    current_position: u64,
    /// The WAL belongs to the previous checkpoint iteration: a checkpoint must have
    /// completed (`expected_checkpoint_id`).
    expected_checkpoint: Option<u64>,
    /// The end of the last `WAL_FLUSH` (`last_wal_flush_end`): the replay stops there, as
    /// the entries after it belong to a commit that never completed.
    last_flush_end: u64,
    /// The blocks the `ROW_GROUP_DATA` entries of the completed commits refer to
    /// (`row_group_blocks`, cut to `last_wal_flush_row_group_blocks`).
    row_group_blocks: Vec<roastedduck_buffer::BlockId>,
}

/// Checks the header against the database file (`ReplayVersion`); returns the WAL's
/// version.
fn check_header(
    reader: &mut WalReader,
    storage: &StorageManager,
    file: WalFile,
    state: &mut ScanState,
) -> Result<u64> {
    // The header is checked before the end of its entry is read (`ReplayVersion` within
    // `ReplayEntry`): a WAL of another file or checkpoint iteration is that error, never a
    // torn entry the replay would cut off.
    let header = reader.read_header_checked(|header| {
        let (Some(identifier), Some(iteration)) = (header.db_identifier, header.checkpoint_iteration) else {
            return Ok(());
        };
        let block_manager = storage.block_manager();
        if identifier != block_manager.db_identifier() {
            return Err(io_error("WAL does not match database file."));
        }
        let expected = block_manager.checkpoint_iteration();
        if expected != iteration {
            if iteration.wrapping_add(1) == expected {
                // The WAL was checkpointed, but not removed before the process stopped.
                state.expected_checkpoint = Some(expected);
                return Ok(());
            }
            // The checkpoint WAL of a checkpoint that did not write its header yet.
            if file == WalFile::Checkpoint && iteration == expected.wrapping_add(1) {
                return Ok(());
            }
            return Err(version_error(iteration, expected));
        }
        Ok(())
    })?;
    if !matches!(
        header.version,
        1 | WAL_VERSION_NUMBER | WAL_ENCRYPTED_VERSION_NUMBER
    ) {
        return Err(io_error(roastedduck_common::byte_format!(
            "Failed to read WAL of version {} - can only read version 1, 2 and 3 (encrypted)",
            header.version
        )));
    }
    Ok(header.version)
}

/// The schema and name of the catalog entry a WAL entry names by its `qualified_name`: the
/// schema path, which has no catalog, and the name (`ReplayEntryName`).
fn wal_entry_name(qualified_name: QualifiedName) -> (SchemaKey, ByteString) {
    let mut path = qualified_name.path;
    let name = path.pop().unwrap_or_default();
    (SchemaKey::from_path(&path), name)
}

/// The schema a `CREATE SCHEMA` or `DROP SCHEMA` entry names: the legacy `schema` property
/// before v2.0.0, else the schema's path, parents first (`ReplayCreateSchema`,
/// `ReplayDropSchema`).
fn wal_schema_name(schema: ByteString, qualified_name: QualifiedName) -> SchemaKey {
    let mut path = qualified_name.path;
    if path.is_empty() {
        path.push(schema);
    }
    SchemaKey::from_path(&path)
}

/// The `CreateInfo` of a `CREATE` entry, which must be there and create an entry of type
/// `expected` (`CheckedCreateInfo`).
fn checked_create_info(info: Option<Box<CreateInfo>>, expected: AstCatalogType) -> Result<CreateInfo> {
    let info = info.ok_or_else(|| {
        Error::new(
            ErrorKind::DataCorruption,
            "Corrupt WAL file: entry is missing its catalog information",
        )
    })?;
    if info.catalog_type() != expected {
        return Err(Error::new(
            ErrorKind::DataCorruption,
            "Corrupt WAL file: entry carries catalog information of an unexpected type",
        ));
    }
    Ok(*info)
}

/// Opens an entry and reads its type.
fn entry_type(d: &mut dyn Deserializer) -> Result<WalType> {
    d.on_object_begin()?;
    let value: u8 = d.read_property(100, "wal_type")?;
    // `ReplayEntry`'s default case (`wal_replay.cpp:795`).
    WalType::from_u8(value).ok_or_else(|| {
        Error::new_bytes(
            ErrorKind::DataCorruption,
            roastedduck_common::byte_format!("Invalid WAL entry type {value} - corrupt WAL?"),
        )
    })
}

/// What the first pass needs of an entry.
enum ScannedEntry {
    Flush,
    /// A checkpoint marker with the root it announces.
    Checkpoint(MetaBlockPointer),
    /// Row groups an optimistic write stored, whose blocks are in use.
    RowGroupData(PersistentCollectionData),
    Other,
}

/// Reads an entry for the first pass. A framed entry is read only up to what the pass
/// needs (its frame skips the rest); an unframed one (`whole`, WAL version 1) is read to
/// its end.
fn scan_entry(d: &mut dyn Deserializer, whole: bool) -> Result<ScannedEntry> {
    if whole {
        return Ok(match parse_entry(d, b"", None)? {
            WalEntry::Flush => ScannedEntry::Flush,
            WalEntry::Checkpoint(meta_block) => ScannedEntry::Checkpoint(meta_block),
            WalEntry::RowGroupData(data) => ScannedEntry::RowGroupData(data),
            _ => ScannedEntry::Other,
        });
    }
    Ok(match entry_type(d)? {
        WalType::WalFlush => ScannedEntry::Flush,
        WalType::Checkpoint => ScannedEntry::Checkpoint(WalCheckpoint::deserialize_fields(d)?.meta_block),
        WalType::RowGroupData => ScannedEntry::RowGroupData(read_row_group_data(d)?),
        _ => ScannedEntry::Other,
    })
}

/// Reads the row groups of a `ROW_GROUP_DATA` entry.
fn read_row_group_data(d: &mut dyn Deserializer) -> Result<PersistentCollectionData> {
    d.read_object_property(
        101,
        "row_group_data",
        PersistentCollectionData::deserialize_fields,
    )
}

/// The first pass (`ReplayLog` with `deserialize_only`).
fn scan_log(
    reader: &mut WalReader,
    storage: &StorageManager,
    file: WalFile,
    abort_on_failure: bool,
) -> Result<ScanState> {
    let mut state = ScanState::default();
    // The blocks of the `ROW_GROUP_DATA` entries since the last `WAL_FLUSH`.
    let mut pending_blocks = Vec::new();
    // DuckDB's loop also counts the version entry `check_header` reads.
    let mut replay_entry_count = 1;
    let outcome = (|| -> Result<()> {
        check_header(reader, storage, file, &mut state)?;
        loop {
            replay_entry_count += 1;
            state.current_position = reader.offset();
            let whole = reader.version() == 1;
            match reader.read_entry(|d| scan_entry(d, whole))? {
                ScannedEntry::Checkpoint(meta_block) => {
                    if state.checkpoint.is_some() {
                        return Err(Error::new(
                            ErrorKind::DataCorruption,
                            "WAL cannot contain more than one checkpoint marker",
                        ));
                    }
                    state.checkpoint = Some((meta_block, state.current_position, reader.offset()));
                    state.checkpoint_truncate_offset = state.last_flush_end;
                }
                ScannedEntry::RowGroupData(data) => pending_blocks.extend(data.block_ids()),
                ScannedEntry::Flush => {
                    state.last_flush_end = reader.offset();
                    state.row_group_blocks.append(&mut pending_blocks);
                    if reader.finished() {
                        roastedduck_common::profiling::add_to_counter(
                            roastedduck_common::profiling::metric::STORAGE_WAL_REPLAY_ENTRY_COUNT,
                            replay_entry_count,
                        );
                        return Ok(());
                    }
                }
                ScannedEntry::Other => {}
            }
        }
    })();
    match outcome {
        Ok(()) => Ok(state),
        // A torn tail: everything before it is replayed, unless `debug_abort_on_wal_failure`
        // says to fail.
        Err(error) if error.kind() == ErrorKind::Serialization && !abort_on_failure => Ok(state),
        Err(error) => Err(error),
    }
}

/// Opens the WAL at `path` of `storage`'s file, which exists.
fn open_wal(storage: &StorageManager, path: &[u8]) -> Result<WalReader> {
    WalReader::open_for(path, storage.block_manager())?
        .ok_or_else(|| io_error(roastedduck_common::byte_format!("Cannot open file \"{path}\"")))
}

/// Replays the WAL read by `reader`; returns the size of the WAL to keep and whether the
/// rest must be cut off, or `None` when the WAL is not needed any more
/// (`WriteAheadLogReplayer::ReplayLog`).
///
/// A checkpoint marker shows a checkpoint that did not finish. If commits ran
/// concurrently with it, their entries are in the checkpoint WAL: when the checkpoint
/// wrote its header, only the checkpoint WAL is replayed (it becomes the WAL); otherwise
/// the WAL up to the marker and the checkpoint WAL are merged into the WAL and replayed.
/// A read-only database replays the files as they are.
fn replay_log(
    database: &Database,
    attached: &AttachedDatabase,
    storage: &Arc<StorageManager>,
    mut reader: WalReader,
    file: WalFile,
) -> Result<Option<(u64, bool)>> {
    let path = reader.path().to_owned();
    let read_only = storage.is_read_only();
    if reader.finished() {
        // An empty WAL.
        return Ok(None);
    }
    let prefix = |error: Error| {
        Error::new_bytes(
            error.kind(),
            roastedduck_common::byte_format!(
                "Failure while replaying WAL file \"{path}\": {}",
                error.raw_message_bytes()
            ),
        )
    };
    // `debug_abort_on_wal_failure` (`DBConfigOptions::abort_on_wal_failure`): a torn WAL
    // fails the replay instead of being cut off.
    let abort_on_failure = database.instance().global_flag("debug_abort_on_wal_failure");
    let scan = scan_log(&mut reader, storage, file, abort_on_failure).map_err(prefix)?;
    let mut truncate_failed_checkpoint = false;
    // The checkpoint WAL a read-only database replays after this one.
    let mut checkpoint_wal = None;
    if let Some((meta_block, checkpoint_position, checkpoint_end)) = scan.checkpoint {
        if file == WalFile::Checkpoint {
            return Err(Error::invalid_input(roastedduck_common::byte_format!(
                "Failure while replaying checkpoint WAL file \"{path}\": checkpoint WAL cannot contain a \
                 checkpoint marker"
            )));
        }
        if scan.current_position != checkpoint_end {
            return Err(Error::new(
                ErrorKind::DataCorruption,
                "WAL checkpoint marker must be at the end of the WAL",
            ));
        }
        // `IsCheckpointClean`: the header points at the checkpoint the marker announced.
        let checkpoint_succeeded = storage.meta_block().block_pointer == meta_block.block_pointer;
        let checkpoint_wal_path = storage.checkpoint_wal_path();
        if !storage
            .block_manager()
            .file_system()
            .exists(&checkpoint_wal_path)?
        {
            if checkpoint_succeeded {
                return Ok(None);
            }
            truncate_failed_checkpoint = !read_only;
        } else if checkpoint_succeeded {
            // Only the commits made while the checkpoint ran are not in the file.
            if read_only {
                return replay_log(
                    database,
                    attached,
                    storage,
                    open_wal(storage, &checkpoint_wal_path)?,
                    WalFile::Checkpoint,
                );
            }
            drop(reader);
            storage
                .block_manager()
                .file_system()
                .rename(&checkpoint_wal_path, &path)
                .map_err(|error| {
                    if let Some(callback) = roastedduck_storage::file_system::callback_error(&error) {
                        return callback;
                    }
                    io_error(roastedduck_common::byte_format!(
                        "Could not move file \"{checkpoint_wal_path}\" to \"{path}\": {error}"
                    ))
                })?;
            return replay_log(
                database,
                attached,
                storage,
                open_wal(storage, &path)?,
                WalFile::Checkpoint,
            );
        } else if read_only {
            checkpoint_wal = Some(checkpoint_wal_path);
        } else {
            drop(reader);
            merge_into_recovery_wal(storage, &path, checkpoint_position, &checkpoint_wal_path)?;
            return replay_log(
                database,
                attached,
                storage,
                open_wal(storage, &path)?,
                WalFile::Checkpoint,
            );
        }
    }
    if let Some(expected) = scan.expected_checkpoint {
        return Err(version_error(expected - 1, expected));
    }
    if truncate_failed_checkpoint {
        // The marker of the failed checkpoint ends the WAL; cut it off.
        let file = storage
            .block_manager()
            .file_system()
            .open(
                &path,
                OpenFlags {
                    read: false,
                    write: true,
                    create: false,
                    truncate: false,
                },
            )
            .map_err(|error| {
                if let Some(callback) = roastedduck_storage::file_system::callback_error(&error) {
                    return callback;
                }
                io_error(roastedduck_common::byte_format!(
                    "Cannot open file \"{path}\": {}",
                    roastedduck_common::os_error_text(&error)
                ))
            })?;
        file.set_len(scan.checkpoint_truncate_offset)
            .and_then(|()| file.sync_all())
            .map_err(|error| {
                if let Some(callback) = roastedduck_storage::file_system::callback_error(&error) {
                    return callback;
                }
                io_error(roastedduck_common::byte_format!(
                    "Could not truncate file \"{path}\": {error}"
                ))
            })?;
        if scan.checkpoint_truncate_offset == 0 {
            return Ok(Some((0, false)));
        }
        reader = open_wal(storage, &path)?;
    }
    // The blocks the replayed `ROW_GROUP_DATA` entries refer to are in use, marked before
    // the replay so that nothing it writes reuses them; those of the commit that never
    // completed stay free.
    let block_manager = storage.block_manager();
    for &block in &scan.row_group_blocks {
        block_manager.mark_block_as_used(block);
        block_manager.mark_block_as_checkpointed(block);
    }
    if scan.last_flush_end == 0 {
        // No commit completed: the WAL is cut off entirely.
        return Ok(Some((0, true)));
    }
    reader.reset()?;
    let mut connection = database.connect()?;
    connection.set_replaying_wal();
    let mut replayer = Replayer {
        catalog: Arc::clone(&attached.catalog),
        storage: Arc::clone(storage),
        current_table: None,
        pending_indexes: Vec::new(),
    };
    let mut successful_offset = 0;
    let mut all_succeeded = false;
    connection.query("BEGIN TRANSACTION")?;
    let outcome = (|| -> Result<()> {
        reader.read_header()?;
        loop {
            if reader.read_entry(|d| replayer.replay_entry(&mut connection, d))? {
                connection.query("COMMIT")?;
                for pending in replayer.pending_indexes.drain(..) {
                    pending.table.indexes().publish_replayed(pending.index);
                }
                successful_offset = reader.offset();
                // The entries after the last `WAL_FLUSH` never committed: they are not
                // replayed, and the WAL is cut off after the last commit.
                if reader.finished() || successful_offset >= scan.last_flush_end {
                    all_succeeded = reader.finished();
                    return Ok(());
                }
                connection.query("BEGIN TRANSACTION")?;
            }
        }
    })();
    if let Err(error) = outcome {
        let _ = connection.query("ROLLBACK");
        // A serialization error is a torn tail, which is cut off unless
        // `abort_on_wal_failure` is on.
        if abort_on_failure || error.kind() != ErrorKind::Serialization {
            return Err(prefix(error));
        }
    }
    if all_succeeded && let Some(checkpoint_wal) = checkpoint_wal {
        return replay_log(
            database,
            attached,
            storage,
            open_wal(storage, &checkpoint_wal)?,
            WalFile::Checkpoint,
        );
    }
    Ok(Some((successful_offset, !all_succeeded)))
}

/// Copies `count` bytes from the position of `source` to the end of `target`
/// (`CopyOverWAL`).
fn copy_wal(
    source: &mut StorageFile,
    source_path: &[u8],
    count: u64,
    target: &mut StorageFile,
    target_path: &[u8],
) -> Result<()> {
    use std::io::Read;
    let copied = std::io::copy(&mut Read::by_ref(source).take(count), target).map_err(|error| {
        if let Some(callback) = roastedduck_storage::file_system::callback_error(&error) {
            return callback;
        }
        io_error(roastedduck_common::byte_format!(
            "Could not copy \"{source_path}\" to \"{target_path}\": {error}"
        ))
    })?;
    if copied != count {
        return Err(io_error(roastedduck_common::byte_format!(
            "Could not read file \"{source_path}\": unexpected end of file"
        )));
    }
    Ok(())
}

/// Merges the WAL at `wal_path` up to its checkpoint marker at `checkpoint_position` and
/// the entries of the checkpoint WAL into the recovery WAL, which then replaces the WAL;
/// the checkpoint WAL is removed (`MergeIntoRecoveryWAL`).
fn merge_into_recovery_wal(
    storage: &StorageManager,
    wal_path: &[u8],
    checkpoint_position: u64,
    checkpoint_wal_path: &[u8],
) -> Result<()> {
    let recovery_path = storage.recovery_wal_path();
    let open = |path: &[u8]| {
        storage
            .block_manager()
            .file_system()
            .open(
                path,
                OpenFlags {
                    read: true,
                    write: false,
                    create: false,
                    truncate: false,
                },
            )
            .map_err(|error| {
                if let Some(callback) = roastedduck_storage::file_system::callback_error(&error) {
                    return callback;
                }
                io_error(roastedduck_common::byte_format!(
                    "Cannot open file \"{path}\": {}",
                    roastedduck_common::os_error_text(&error)
                ))
            })
    };
    let mut recovery = storage
        .block_manager()
        .file_system()
        .open(
            &recovery_path,
            OpenFlags {
                read: false,
                write: true,
                create: true,
                truncate: true,
            },
        )
        .map_err(|error| {
            if let Some(callback) = roastedduck_storage::file_system::callback_error(&error) {
                return callback;
            }
            io_error(roastedduck_common::byte_format!(
                "Cannot open file \"{recovery_path}\": {error}"
            ))
        })?;
    let mut main = open(wal_path)?;
    copy_wal(
        &mut main,
        wal_path,
        checkpoint_position,
        &mut recovery,
        &recovery_path,
    )?;
    drop(main);
    let mut checkpoint_reader = open_wal(storage, checkpoint_wal_path)?;
    if !checkpoint_reader.finished() {
        // The checkpoint WAL's version entry is not copied; the versions must match.
        let mut state = ScanState::default();
        let version = check_header(&mut checkpoint_reader, storage, WalFile::Checkpoint, &mut state)?;
        let main_version = open_wal(storage, wal_path)?.read_header()?.version;
        if version != main_version {
            return Err(Error::invalid_input(roastedduck_common::byte_format!(
                "Failure while replaying checkpoint WAL file \"{checkpoint_wal_path}\": checkpoint WAL version is \
                 different from main WAL version"
            )));
        }
        let header_end = checkpoint_reader.offset();
        let mut checkpoint = open(checkpoint_wal_path)?;
        let size = checkpoint.size().map_err(|error| {
            if let Some(callback) = roastedduck_storage::file_system::callback_error(&error) {
                return callback;
            }
            io_error(roastedduck_common::byte_format!(
                "Cannot open file \"{checkpoint_wal_path}\": {error}"
            ))
        })?;
        std::io::Seek::seek(&mut checkpoint, std::io::SeekFrom::Start(header_end)).map_err(|error| {
            if let Some(callback) = roastedduck_storage::file_system::callback_error(&error) {
                return callback;
            }
            io_error(roastedduck_common::byte_format!(
                "Could not seek in file \"{checkpoint_wal_path}\": {error}"
            ))
        })?;
        copy_wal(
            &mut checkpoint,
            checkpoint_wal_path,
            size - header_end,
            &mut recovery,
            &recovery_path,
        )?;
    }
    recovery.sync_all().map_err(|error| {
        if let Some(callback) = roastedduck_storage::file_system::callback_error(&error) {
            return callback;
        }
        io_error(roastedduck_common::byte_format!(
            "Could not fsync file \"{recovery_path}\": {error}"
        ))
    })?;
    drop(recovery);
    let abort = storage.checkpoint_config().abort;
    abort.check(CheckpointAbort::BeforeMovingRecovery)?;
    storage
        .block_manager()
        .file_system()
        .rename(&recovery_path, wal_path)
        .map_err(|error| {
            if let Some(callback) = roastedduck_storage::file_system::callback_error(&error) {
                return callback;
            }
            io_error(roastedduck_common::byte_format!(
                "Could not move file \"{recovery_path}\" to \"{wal_path}\": {error}"
            ))
        })?;
    abort.check(CheckpointAbort::BeforeDeletingCheckpointWal)?;
    storage
        .block_manager()
        .file_system()
        .remove(checkpoint_wal_path)
        .map_err(|error| {
            if let Some(callback) = roastedduck_storage::file_system::callback_error(&error) {
                return callback;
            }
            io_error(roastedduck_common::byte_format!(
                "Could not remove file \"{checkpoint_wal_path}\": {error}"
            ))
        })
}

/// A WAL entry as read, before it is applied (the reading half of DuckDB's `Replay*`
/// functions, which their `deserialize_only` mode runs alone).
enum WalEntry {
    Flush,
    CreateTable(CreateInfo),
    CreateView(CreateInfo),
    CreateSequence(CreateInfo),
    CreateSchema(SchemaKey),
    CreateIndex(CreateInfo, UnboundIndexStorage),
    /// Macros, table macros and types.
    CreateEntry(CreateInfo),
    /// `CREATE_TRIGGER`: a trigger, created on its table.
    CreateTrigger(CreateInfo),
    /// `DROP_TRIGGER`: trigger `name` of table `table` of the schema with key `schema`.
    DropTrigger {
        schema: SchemaKey,
        table: ByteString,
        name: ByteString,
    },
    Drop {
        catalog_type: AstCatalogType,
        schema: SchemaKey,
        name: ByteString,
    },
    Alter(
        Box<AlterInfo>,
        Option<roastedduck_storage::index::art::ArtStorageInfo>,
    ),
    SequenceValue {
        schema: SchemaKey,
        name: ByteString,
        usage_count: u64,
        counter: i64,
        last_value: Option<i64>,
    },
    UseTable {
        schema: SchemaKey,
        name: ByteString,
    },
    Insert(DataChunk),
    RowGroupData(PersistentCollectionData),
    Delete(DataChunk),
    Update {
        column_path: Vec<u64>,
        chunk: DataChunk,
    },
    Checkpoint(MetaBlockPointer),
}

/// Reads one entry; `CREATE` entries go to the catalog `catalog` whatever the catalog
/// name they were logged with.
fn parse_entry(
    d: &mut dyn Deserializer,
    catalog: &[u8],
    storage: Option<&StorageManager>,
) -> Result<WalEntry> {
    let wal_type = entry_type(d)?;
    // The `CreateInfo` of a `CREATE` entry goes to `catalog`, keeping its (possibly nested)
    // schema path (`ReplayQualifiedName`).
    let create = |info: Option<Box<CreateInfo>>, expected: AstCatalogType| {
        let mut info = checked_create_info(info, expected)?;
        info.catalog = catalog.into();
        // The dependencies are read into the replayed catalog too.
        info.dependencies.set =
            roastedduck_catalog::dependencies::read_dependencies(&info.dependencies.set, catalog);
        Ok::<_, Error>(info)
    };
    let entry = match wal_type {
        WalType::WalFlush => WalEntry::Flush,
        WalType::CreateTable => {
            WalEntry::CreateTable(create(WalCreateTable::deserialize_fields(d)?.table, AstCatalogType::TableEntry)?)
        }
        WalType::CreateView => {
            WalEntry::CreateView(create(WalCreateView::deserialize_fields(d)?.view, AstCatalogType::ViewEntry)?)
        }
        WalType::CreateSequence => WalEntry::CreateSequence(create(
            WalCreateSequence::deserialize_fields(d)?.sequence,
            AstCatalogType::SequenceEntry,
        )?),
        WalType::CreateSchema => {
            let entry = WalCreateSchema::deserialize_fields(d)?;
            WalEntry::CreateSchema(wal_schema_name(entry.schema, entry.qualified_name))
        }
        WalType::CreateIndex => {
            let mut info = read_create_info_property(d, 101, AstCatalogType::IndexEntry, "index_catalog_entry")?;
            info.catalog = catalog.into();
            info.dependencies.set =
                roastedduck_catalog::dependencies::read_dependencies(&info.dependencies.set, catalog);
            WalEntry::CreateIndex(info, read_index_storage(d, storage)?)
        }
        // `ReplayCreateMacro`, `ReplayCreateTableMacro` and `ReplayCreateType`.
        WalType::CreateMacro => {
            WalEntry::CreateEntry(create(WalCreateMacro::deserialize_fields(d)?.info, AstCatalogType::MacroEntry)?)
        }
        WalType::CreateTableMacro => WalEntry::CreateEntry(create(
            WalCreateTableMacro::deserialize_fields(d)?.table_macro,
            AstCatalogType::TableMacroEntry,
        )?),
        WalType::CreateType => {
            WalEntry::CreateEntry(create(WalCreateType::deserialize_fields(d)?.info, AstCatalogType::TypeEntry)?)
        }
        // `ReplayCreateTrigger`: the trigger goes into the schema of its base table.
        WalType::CreateTrigger => {
            let mut info = create(
                roastedduck_storage::wal::WalCreateTrigger::deserialize_fields(d)?.trigger,
                AstCatalogType::TriggerEntry,
            )?;
            info.on_conflict = roastedduck_ast::OnCreateConflict::IgnoreOnConflict;
            WalEntry::CreateTrigger(info)
        }
        // `ReplayDropTrigger`.
        WalType::DropTrigger => {
            let entry = roastedduck_storage::wal::WalDropTrigger::deserialize_fields(d)?;
            let (schema, name) = wal_entry_name(entry.qualified_name);
            if entry.table.is_empty() {
                return Err(Error::internal(roastedduck_common::byte_format!(
                    "WAL replay: DROP TRIGGER entry has an empty table name for trigger {name}"
                )));
            }
            WalEntry::DropTrigger {
                schema,
                table: entry.table,
                name,
            }
        }
        WalType::DropTable
        | WalType::DropView
        | WalType::DropSequence
        | WalType::DropIndex
        | WalType::DropMacro
        | WalType::DropTableMacro
        | WalType::DropType => {
            let (catalog_type, qualified_name) = match wal_type {
                WalType::DropTable => (
                    AstCatalogType::TableEntry,
                    WalDropTable::deserialize_fields(d)?.qualified_name,
                ),
                WalType::DropView => (AstCatalogType::ViewEntry, WalDropView::deserialize_fields(d)?.qualified_name),
                WalType::DropSequence => (
                    AstCatalogType::SequenceEntry,
                    WalDropSequence::deserialize_fields(d)?.qualified_name,
                ),
                WalType::DropIndex => (
                    AstCatalogType::IndexEntry,
                    WalDropIndex::deserialize_fields(d)?.qualified_name,
                ),
                WalType::DropMacro => (
                    AstCatalogType::MacroEntry,
                    WalDropMacro::deserialize_fields(d)?.qualified_name,
                ),
                WalType::DropTableMacro => (
                    AstCatalogType::TableMacroEntry,
                    WalDropTableMacro::deserialize_fields(d)?.qualified_name,
                ),
                _ => (AstCatalogType::TypeEntry, WalDropType::deserialize_fields(d)?.qualified_name),
            };
            let (schema, name) = wal_entry_name(qualified_name);
            WalEntry::Drop {
                catalog_type,
                schema,
                name,
            }
        }
        WalType::DropSchema => {
            let entry = WalDropSchema::deserialize_fields(d)?;
            // The schema by its parent and its own name, as `DropInfo` names it.
            let schema = wal_schema_name(entry.schema, entry.qualified_name);
            WalEntry::Drop {
                catalog_type: AstCatalogType::SchemaEntry,
                name: schema.leaf(),
                schema: schema.parent().unwrap_or_default(),
            }
        }
        WalType::AlterInfo => {
            d.on_property_begin(101, "info")?;
            if !d.on_nullable_begin()? {
                return Err(Error::serialization("ALTER entry without info"));
            }
            let info: roastedduck_ast::ParseInfo = d.read_object()?;
            d.on_nullable_end()?;
            d.on_property_end()?;
            let roastedduck_ast::ParseInfo::Alter(alter) = info else {
                return Err(Error::serialization("ALTER entry with another statement"));
            };
            // An index kept in memory (a read-only database) is built from the table again.
            let index = if is_add_unique_constraint(&alter) {
                match read_index_storage(d, storage)? {
                    UnboundIndexStorage::Disk(info) => Some(info),
                    _ => None,
                }
            } else {
                None
            };
            WalEntry::Alter(alter, index)
        }
        WalType::SequenceValue => {
            let entry = WalSequenceValue::deserialize_fields(d)?;
            let (schema, name) = wal_entry_name(entry.qualified_name);
            WalEntry::SequenceValue {
                schema,
                name,
                usage_count: entry.usage_count,
                counter: entry.counter,
                last_value: entry.last_value,
            }
        }
        WalType::UseTable => {
            let (schema, name) = wal_entry_name(WalUseTable::deserialize_fields(d)?.qualified_name);
            WalEntry::UseTable { schema, name }
        }
        WalType::InsertTuple => WalEntry::Insert(d.read_object_property(101, "chunk", deserialize_chunk)?),
        WalType::DeleteTuple => WalEntry::Delete(d.read_object_property(101, "chunk", deserialize_chunk)?),
        WalType::UpdateTuple => WalEntry::Update {
            column_path: d.read_property(101, "column_indexes")?,
            chunk: d.read_object_property(102, "chunk", deserialize_chunk)?,
        },
        WalType::Checkpoint => WalEntry::Checkpoint(WalCheckpoint::deserialize_fields(d)?.meta_block),
        WalType::RowGroupData => WalEntry::RowGroupData(read_row_group_data(d)?),
        WalType::WalVersion => return Err(Error::internal("Invalid WAL entry type!")),
    };
    d.on_object_end()?;
    Ok(entry)
}

/// The state of the second pass (`ReplayState`).
struct Replayer {
    catalog: Arc<Catalog>,
    storage: Arc<StorageManager>,
    /// The table of the last `USE_TABLE`.
    current_table: Option<Arc<DataTable>>,
    pending_indexes: Vec<PendingIndex>,
}

struct PendingIndex {
    table: Arc<roastedduck_storage::DataTableInfo>,
    index: roastedduck_storage::index::IndexSlot,
    schema: SchemaKey,
    table_name: roastedduck_common::ByteString,
}

impl Replayer {
    /// Reads and applies one entry; returns whether it was a `WAL_FLUSH` (`ReplayEntry`).
    /// Creating an entry copies the trees it stores and dropping it recurses along them,
    /// on the stack they take ([`roastedduck_ast::visit::create_info_depth`]); rows of the
    /// current table are read and appended on the stack its nested columns add
    /// ([`DataTable::stack_size`]).
    fn replay_entry(&mut self, connection: &mut Connection, d: &mut dyn Deserializer) -> Result<bool> {
        let rows = self.current_table.as_ref().map_or(0, |table| table.stack_size());
        let catalog = self.catalog.name();
        let mut entry =
            roastedduck_common::stack::grow_to(rows, || parse_entry(d, &catalog, Some(&self.storage)))?;
        let stack = match &mut entry {
            WalEntry::CreateTable(info)
            | WalEntry::CreateView(info)
            | WalEntry::CreateSequence(info)
            | WalEntry::CreateIndex(info, _)
            | WalEntry::CreateEntry(info)
            | WalEntry::CreateTrigger(info) => roastedduck_ast::visit::create_info_depth(info).stack_size(),
            _ => rows,
        };
        roastedduck_common::stack::grow_to(stack, move || self.apply(connection, entry))
    }

    /// Applies a parsed entry; returns whether it was a `WAL_FLUSH`.
    fn apply(&mut self, connection: &mut Connection, entry: WalEntry) -> Result<bool> {
        let transaction = connection.current_transaction();
        match entry {
            WalEntry::Flush => return Ok(true),
            WalEntry::CreateTable(info) => {
                let creator = CatalogTableCreator {
                    catalog: Arc::clone(&self.catalog),
                    schema: info.schema.clone(),
                    info,
                    io: Arc::clone(self.storage.io()),
                    replaced: Vec::new(),
                };
                creator.create(&transaction)?;
            }
            WalEntry::CreateView(info) => {
                CreateViewAction {
                    catalog: Arc::clone(&self.catalog),
                    info,
                }
                .execute(&transaction)?;
            }
            WalEntry::CreateSequence(info) => {
                CreateSequenceAction {
                    catalog: Arc::clone(&self.catalog),
                    info,
                }
                .execute(&transaction)?;
            }
            WalEntry::CreateSchema(schema) => {
                let mut info =
                    roastedduck_catalog::checkpoint::schema_create_info(self.catalog.name(), &schema);
                info.on_conflict = roastedduck_ast::OnCreateConflict::ErrorOnConflict;
                CreateSchemaAction {
                    catalog: Arc::clone(&self.catalog),
                    info,
                }
                .execute(&transaction)?;
            }
            WalEntry::CreateIndex(info, stored) => {
                let roastedduck_ast::CreateInfoKind::Index(definition) = &info.kind else {
                    return Err(Error::serialization(
                        "CREATE INDEX WAL entry has invalid definition",
                    ));
                };
                let (table, index) = replay_create_index(&self.catalog, &transaction, &info, stored)?;
                self.pending_indexes.push(PendingIndex {
                    table,
                    index,
                    schema: info.schema.clone(),
                    table_name: definition.table.clone(),
                });
            }
            WalEntry::CreateEntry(info) => {
                CreateEntryAction {
                    catalog: Arc::clone(&self.catalog),
                    info,
                }
                .execute(&transaction)?;
            }
            WalEntry::CreateTrigger(info) => {
                if !matches!(&info.kind, roastedduck_ast::CreateInfoKind::Trigger(_)) {
                    return Err(Error::new_bytes(
                        ErrorKind::DataCorruption,
                        &b"Corrupt WAL file: trigger entry is missing its base table"[..],
                    ));
                }
                self.catalog.create_trigger(&transaction, &info.schema, &info)?;
            }
            WalEntry::DropTrigger { schema, table, name } => {
                self.catalog.drop_trigger(&transaction, &schema, &table, &name)?;
            }
            WalEntry::Drop {
                catalog_type,
                schema,
                name,
            } => {
                let dropped_index = if catalog_type == AstCatalogType::IndexEntry {
                    self.catalog
                        .get_entry(&transaction, CatalogType::Index, &schema, &name)
                        .map(|entry| roastedduck_storage::index::IndexId::Catalog(entry.oid))
                } else {
                    None
                };
                self.pending_indexes.retain(|pending| {
                    if !pending.schema.eq_ignore_ascii_case(&schema) {
                        return true;
                    }
                    match catalog_type {
                        AstCatalogType::TableEntry => !pending.table_name.eq_ignore_ascii_case(&name),
                        AstCatalogType::IndexEntry => Some(pending.index.id()) != dropped_index,
                        _ => true,
                    }
                });
                if catalog_type == AstCatalogType::TableEntry
                    && self
                        .current_table
                        .as_ref()
                        .is_some_and(|table| table.info().table_name().eq_ignore_ascii_case(&name))
                {
                    self.current_table = None;
                }
                self.drop(connection, &transaction, catalog_type, schema, name)?;
            }
            WalEntry::Alter(mut alter, index) => self.alter(connection, &mut alter, index)?,
            WalEntry::SequenceValue {
                schema,
                name,
                usage_count,
                counter,
                last_value,
            } => {
                let entry = self
                    .catalog
                    .get_entry(&transaction, CatalogType::Sequence, &schema, &name)
                    .ok_or_else(|| {
                        Error::catalog(roastedduck_common::byte_format!(
                            "Sequence with name {name} does not exist!"
                        ))
                    })?;
                let EntryKind::Sequence(sequence) = &entry.kind else {
                    return Err(Error::internal("expected a sequence"));
                };
                sequence.replay_value(usage_count, counter, last_value);
                // `ReplaySequenceValue`: logs before v2.0.0 do not record the value
                // `currval` returns.
                if self.storage.block_manager().storage_version() < roastedduck_serde::StorageVersion::V2_0_0
                {
                    sequence.derive_last_value();
                }
            }
            WalEntry::UseTable { schema, name } => {
                let entry = self
                    .catalog
                    .get_entry(&transaction, CatalogType::Table, &schema, &name)
                    .ok_or_else(|| {
                        Error::catalog(roastedduck_common::byte_format!(
                            "Table with name {name} does not exist!"
                        ))
                    })?;
                let EntryKind::Table(table) = &entry.kind else {
                    return Err(Error::catalog(roastedduck_common::byte_format!(
                        "{name} is not a table"
                    )));
                };
                self.current_table.clone_from(&table.storage);
            }
            WalEntry::Insert(chunk) => {
                let table = self.current_table("insert")?;
                // Appended without verifying constraints (`LocalWALAppend`).
                table.append_wal_chunk(&transaction, &chunk)?;
                table.indexes().note_replayed_changes();
            }
            WalEntry::RowGroupData(data) => {
                // The stored row groups join the table directly (`ReplayRowGroupData`).
                let table = self.current_table("insert")?;
                table.replay_row_group_data(data)?;
                table.indexes().note_replayed_changes();
            }
            WalEntry::Delete(chunk) => {
                let table = self.current_table("delete")?;
                let ids = chunk.column(0).flattened(chunk.len());
                let row_ids = &ids.values::<i64>()[..chunk.len()];
                // Row ids address the table's rows, row-id gaps included.
                let next_row_id = table.next_row_id();
                if row_ids.iter().any(|&id| id < 0 || id as u64 >= next_row_id) {
                    return Err(Error::new(
                        roastedduck_common::ErrorKind::DataCorruption,
                        "Corrupt WAL: row ID for delete out of bounds",
                    ));
                }
                table.delete(&transaction, row_ids)?;
                table.indexes().note_replayed_changes();
            }
            WalEntry::Update { column_path, chunk } => {
                let table = self.current_table("update")?;
                if column_path
                    .first()
                    .is_none_or(|&column| column as usize >= table.columns().len())
                {
                    return Err(Error::internal(
                        "Corrupt WAL: column index for update out of bounds",
                    ));
                }
                let mut columns = chunk.columns().to_vec();
                let ids = columns
                    .pop()
                    .ok_or_else(|| Error::internal("Corrupt WAL: update without row ids"))?
                    .flattened(chunk.len());
                let values = columns
                    .pop()
                    .ok_or_else(|| Error::internal("Corrupt WAL: update without values"))?;
                let path: Vec<usize> = column_path.iter().map(|&index| index as usize).collect();
                table.update_column(&transaction, &ids.values::<i64>()[..chunk.len()], &path, &values)?;
            }
            WalEntry::Checkpoint(_) => {}
        }
        Ok(false)
    }

    fn current_table(&self, action: &str) -> Result<&Arc<DataTable>> {
        self.current_table.as_ref().ok_or_else(|| {
            Error::internal(roastedduck_common::byte_format!(
                "Corrupt WAL: {action} without table"
            ))
        })
    }

    fn drop(
        &self,
        connection: &Connection,
        transaction: &Arc<Transaction>,
        catalog_type: AstCatalogType,
        schema: SchemaKey,
        name: ByteString,
    ) -> Result<()> {
        let info = DropInfo {
            catalog_type,
            catalog: (&*self.catalog.name()).into(),
            schema,
            name,
            if_not_found: OnEntryNotFound::ThrowException,
            cascade: false,
            allow_drop_internal: false,
            extra_drop_info: None,
            qualified_name: roastedduck_ast::QualifiedName::default(),
        };
        let referenced_dependencies = roastedduck_execution::operators::dropped_table_references(
            &connection.client_context(Arc::clone(transaction)),
            &self.catalog,
            transaction,
            &info,
        )?;
        DropAction {
            catalog: Arc::clone(&self.catalog),
            info,
            referenced_dependencies,
        }
        .execute(transaction)
    }

    /// Replays an `ALTER` (`Catalog::Alter` with `AlterBindMode::SKIP_BINDING`): through
    /// the binder, except the foreign key changes of a referenced table, which go to the
    /// catalog as they are; like DuckDB, the reference is added again although replaying
    /// the referencing table's `CREATE` already added it.
    fn alter(
        &mut self,
        connection: &mut Connection,
        info: &mut AlterInfo,
        index: Option<roastedduck_storage::index::art::ArtStorageInfo>,
    ) -> Result<()> {
        info.catalog = (&*self.catalog.name()).into();
        if let AlterInfoKind::AlterTable(AlterTableInfo::ForeignKeyConstraint(fk)) = &info.kind {
            let transaction = connection.current_transaction();
            let rebound = match fk.alter_fk_type {
                roastedduck_ast::AlterForeignKeyType::AftAdd => None,
                roastedduck_ast::AlterForeignKeyType::AftDelete => self
                    .catalog
                    .get_entry(&transaction, CatalogType::Table, &info.schema, &info.name)
                    .map(|parent| match &parent.kind {
                        EntryKind::Table(table) => roastedduck_planner::rebind_table_dependencies(
                            &connection.client_context(Arc::clone(&transaction)),
                            &self.catalog.name(),
                            &info.schema,
                            parent.name(),
                            table,
                            parent.temporary,
                            true,
                            true,
                        ),
                        _ => Ok(parent.logical_dependencies.clone()),
                    })
                    .transpose()?,
            };
            return self.catalog.alter_foreign_key(Some(&transaction), info, rebound);
        }
        // Missing legacy storage retains the ordinary rebuild/commit append path.
        if let Some(index) = index.filter(|index| !index.allocator_infos.is_empty()) {
            let (table, index) = connection.replay_unique_constraint(info.clone(), &index)?;
            self.pending_indexes.push(PendingIndex {
                table,
                index,
                schema: info.schema.clone(),
                table_name: info.name.clone(),
            });
            return Ok(());
        }
        let statement = SqlStatement::new(SqlStatementKind::Alter(Box::new(info.clone())));
        connection.execute_statement("", statement)?;
        Ok(())
    }
}

/// Whether `info` is `ADD PRIMARY KEY or ADD UNIQUE` (`AlterInfo::IsAddUniqueConstraint`).
fn is_add_unique_constraint(info: &AlterInfo) -> bool {
    matches!(
        &info.kind,
        AlterInfoKind::AlterTable(AlterTableInfo::AddConstraint(add))
            if matches!(add.constraint.as_ref(), roastedduck_ast::Constraint::Unique(_))
    )
}

/// Reads the stored index data of an index entry: its description and the bytes of its
/// buffers per allocator (`ReplayIndexData`). The buffers are written to new blocks; a
/// database opened read-only keeps them in memory instead, as 2.0.1 keeps them in
/// transient blocks.
fn read_index_storage(d: &mut dyn Deserializer, storage: Option<&StorageManager>) -> Result<UnboundIndexStorage> {
    let mut info = d.read_object_property(102, "index_storage_info", deserialize_index_storage_info)?;
    d.on_property_begin(103, "index_storage")?;
    let count = d.on_list_begin()?;
    if count != info.allocator_infos.len() {
        return Err(Error::serialization("index WAL allocator count mismatch"));
    }
    let read_only = storage.is_some_and(|storage| storage.block_manager().is_read_only());
    let mut writer = storage.filter(|_| !read_only).map(|storage| {
        roastedduck_storage::checkpoint::table_writer::BlockWriter::new(Arc::clone(storage.block_manager()))
    });
    let mut buffers = Vec::new();
    for allocator in &mut info.allocator_infos {
        let mut allocator_buffers = Vec::new();
        for (position, &size) in allocator.allocation_sizes.iter().enumerate() {
            let size = usize::try_from(size).map_err(|_| Error::serialization("index buffer too large"))?;
            let bytes = d.read_data(size)?;
            if let Some(writer) = &mut writer {
                let pointer = writer.write(&bytes)?;
                match allocator.block_pointers.get_mut(position) {
                    Some(slot) => *slot = pointer,
                    None => allocator.block_pointers.push(pointer),
                }
            } else if read_only {
                allocator_buffers.push(bytes);
            }
        }
        buffers.push(allocator_buffers);
    }
    d.on_list_end()?;
    d.on_property_end()?;
    if let Some(writer) = &mut writer {
        writer.flush()?;
        // The blocks hold the index's data as the checkpoint on disk holds its own: once
        // a checkpoint writes the index elsewhere (it was bound and changed), they are
        // freed, as DuckDB's allocator marks the blocks of rewritten buffers modified.
        if let Some(storage) = storage {
            for &block in writer.take_references().used_blocks.keys() {
                storage.block_manager().mark_block_as_checkpointed(block);
            }
        }
    }
    if read_only {
        return Ok(UnboundIndexStorage::Wal(info, buffers));
    }
    Ok(UnboundIndexStorage::Disk(info))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(path: &[&str]) -> QualifiedName {
        QualifiedName {
            path: path.iter().map(|part| ByteString::from(*part)).collect(),
        }
    }

    #[test]
    fn nested_schema_paths_replay_as_schema_keys() {
        let (schema, entry) = wal_entry_name(name(&["s", "t"]));
        assert_eq!((schema, entry.as_bytes()), (SchemaKey::new("s"), &b"t"[..]));
        let (schema, entry) = wal_entry_name(name(&["a", "b", "t"]));
        assert_eq!(
            (schema, entry.as_bytes()),
            (SchemaKey::from_path(&["a", "b"]), &b"t"[..])
        );
        assert_eq!(wal_schema_name("b".into(), name(&[])), SchemaKey::new("b"));
        assert_eq!(
            wal_schema_name(ByteString::new(), name(&["b"])),
            SchemaKey::new("b")
        );
        assert_eq!(
            wal_schema_name(ByteString::new(), name(&["a", "b"])),
            SchemaKey::from_path(&["a", "b"])
        );
        // A name holding a NUL is one schema.
        assert_eq!(
            wal_schema_name(ByteString::new(), name(&["a\0b"])),
            SchemaKey::new("a\0b")
        );
    }

    #[test]
    fn create_entries_need_their_catalog_information() {
        let error = checked_create_info(None, AstCatalogType::TableEntry).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::DataCorruption);
        assert!(error.to_string().contains("entry is missing its catalog information"));
    }
}
