//! The block manager of a database file (DuckDB's `SingleFileBlockManager`): headers,
//! checksummed blocks and the free list.
//!
//! Blocks freed by a checkpoint only become reusable after the next checkpoint wrote a
//! header that no longer references them (`modified_blocks`); blocks allocated since the
//! last checkpoint (`newly_used_blocks`) are still free as far as the file on disk is
//! concerned and are written into the free list as such.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use roastedduck_buffer::{BlockId, BlockManager, BlockRegistry, FileBuffer};

use crate::unordered_map::BlockIdMap;
use roastedduck_common::profiling::{track_read, track_write};
use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_crypto::{CipherType, EncryptionKeyManager, EncryptionVersion};
use roastedduck_function::logging::FileSystemLogger;
use roastedduck_function::registered_files::OpenFlags;

use crate::database_io::{FileIoMode, FileIoOptions, Mapping};
use crate::file_system::{DatabaseFileSystem, StorageFile};

use crate::compression::CompressionConfig;
use crate::encryption::{
    ENCRYPTION_BLOCK_HEADER_SIZE, EncryptionOptions, FileEncryption, decrypt_canary, encrypt_canary,
    encryption_metadata, wrong_key,
};
use crate::metadata::{MetaBlockPointer, MetadataManager, MetadataReader, MetadataWriter};
use crate::storage_info::{
    BLOCK_START, DB_IDENTIFIER_LEN, DEFAULT_BLOCK_HEADER_SIZE, DEPRECATED_VERSION_NUMBER, DatabaseHeader,
    FILE_HEADER_SIZE, INVALID_BLOCK_INDEX, MAGIC_BYTE_OFFSET, MAGIC_BYTES, MainHeader, STANDARD_VECTOR_SIZE,
    StorageVersion, VERSION_NUMBER, checksum,
};

fn io_error(message: impl Into<roastedduck_common::ByteString>) -> Error {
    Error::new_bytes(ErrorKind::Io, message.into())
}

/// Positional file I/O (DuckDB's `FileHandle::Read/Write` at a location).
#[derive(Debug)]
struct FileHandle {
    mapping: Option<Mutex<Mapping>>,
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd", windows))]
    direct: bool,
    file: StorageFile,
    file_system: DatabaseFileSystem,
    path: roastedduck_common::ByteString,
    /// The `FileSystem` log of the connection that opened the file.
    logger: Option<FileSystemLogger>,
}

impl FileHandle {
    /// A handle of `file`, opened now at `path`.
    fn new(
        file: StorageFile,
        path: impl AsRef<[u8]>,
        file_system: DatabaseFileSystem,
        _mode: FileIoMode,
    ) -> Self {
        let path = path.as_ref();
        Self {
            mapping: None,
            #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd", windows))]
            direct: _mode == FileIoMode::Direct,
            file,
            file_system,
            path: path.into(),
            logger: FileSystemLogger::open(path),
        }
    }

    fn enable_mapping(&mut self, options: BlockManagerOptions) -> Result<()> {
        if options.file_io.mode == FileIoMode::Mmap {
            let StorageFile::Local(file) = &self.file else {
                return Err(Error::not_implemented("MMAP requires a local database"));
            };
            let mapping = Mapping::open(file, options.read_only, options.file_io.mmap_reserve_size)
                .map_err(|error| self.error("map", 0, &error))?;
            self.mapping = Some(Mutex::new(mapping));
        }
        Ok(())
    }

    /// Reads `buffer.len()` bytes at `location`, counted for the running query
    /// (`FileHandle::Read`).
    fn read_at(&self, buffer: &mut [u8], location: u64) -> Result<()> {
        let started = Instant::now();
        roastedduck_function::debug_fs::delay()?;
        self.read_untracked(buffer, location)?;
        track_read(buffer.len() as u64, started.elapsed());
        Ok(())
    }

    fn read_untracked(&self, buffer: &mut [u8], location: u64) -> Result<()> {
        if let Some(logger) = &self.logger {
            logger.read(buffer.len() as u64, location);
        }
        let file = match &self.file {
            StorageFile::Local(file) => file,
            StorageFile::Registered(cursor) => {
                let mut done = 0;
                while done < buffer.len() {
                    let n = cursor
                        .handle
                        .read_at(location + done as u64, &mut buffer[done..])?;
                    if n == 0 || n > buffer.len() - done {
                        return Err(io_error(roastedduck_common::byte_format!(
                            "Could not read enough bytes from file \"{}\"",
                            self.path
                        )));
                    }
                    done += n;
                }
                return Ok(());
            }
        };
        // `LocalFileSystem::Read`: a read that ends before the buffer is full is DuckDB's
        // short-read error, naming the bytes and location left.
        if let Some(mapping) = &self.mapping {
            return mapping
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .read(location, buffer)
                .map_err(|error| self.error("read from", location, &error));
        }
        #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd", windows))]
        if self.direct {
            return crate::database_io::direct::read(file, location, buffer)
                .map_err(|error| self.error("read from", location, &error));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            let mut done = 0;
            while done < buffer.len() {
                let position = location + done as u64;
                let read = match file.read_at(&mut buffer[done..], position) {
                    Ok(read) => read,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(self.error("read from", position, &error)),
                };
                if read == 0 {
                    return Err(io_error(roastedduck_common::byte_format!(
                        "Could not read enough bytes from file \"{}\": attempted to read {} bytes from location {position}",
                        self.path,
                        buffer.len() - done
                    )));
                }
                done += read;
            }
            Ok(())
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileExt;
            let mut done = 0;
            while done < buffer.len() {
                let read = file
                    .seek_read(&mut buffer[done..], location + done as u64)
                    .map_err(|error| self.error("read from", location, &error))?;
                if read == 0 {
                    return Err(io_error(roastedduck_common::byte_format!(
                        "Could not read enough bytes from file \"{}\"",
                        self.path
                    )));
                }
                done += read;
            }
            Ok(())
        }
    }

    /// Writes `buffer` at `location`.
    fn write_at(&self, buffer: &[u8], location: u64) -> Result<()> {
        roastedduck_function::debug_fs::delay()?;
        self.write_parts_at(&[], buffer, location)
    }

    /// Writes `header` followed by `data` at `location` as one write, as DuckDB writes a
    /// block together with the checksum in front of it. The running query counts it
    /// (`FileHandle::Write`).
    fn write_parts_at(&self, header: &[u8], data: &[u8], location: u64) -> Result<()> {
        let started = Instant::now();
        self.write_untracked(header, data, location)?;
        track_write((header.len() + data.len()) as u64, started.elapsed());
        Ok(())
    }

    fn write_untracked(&self, header: &[u8], data: &[u8], location: u64) -> Result<()> {
        let total = header.len() + data.len();
        if let Some(logger) = &self.logger {
            logger.write(total as u64, location);
        }
        let file = match &self.file {
            StorageFile::Local(file) => file,
            StorageFile::Registered(cursor) => {
                let mut position = location;
                for mut bytes in [header, data] {
                    while !bytes.is_empty() {
                        let n = cursor.handle.write_at(position, bytes)?;
                        if n == 0 || n > bytes.len() {
                            return Err(io_error(roastedduck_common::byte_format!(
                                "Could not write enough bytes to file \"{}\"",
                                self.path
                            )));
                        }
                        bytes = &bytes[n..];
                        position += n as u64;
                    }
                }
                return Ok(());
            }
        };
        if let Some(mapping) = &self.mapping {
            return mapping
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .write(&self.path, location, header, data);
        }
        #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd", windows))]
        if self.direct {
            return crate::database_io::direct::write(file, location, header, data)
                .map_err(|error| self.error("write to", location, &error));
        }
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let mut written = 0;
            while written < total {
                // The parts not written yet.
                let (header_rest, data_rest) = if written < header.len() {
                    (&header[written..], data)
                } else {
                    (&[][..], &data[written - header.len()..])
                };
                let parts = [
                    libc::iovec {
                        iov_base: header_rest.as_ptr().cast_mut().cast(),
                        iov_len: header_rest.len(),
                    },
                    libc::iovec {
                        iov_base: data_rest.as_ptr().cast_mut().cast(),
                        iov_len: data_rest.len(),
                    },
                ];
                let skip = usize::from(header_rest.is_empty());
                let offset = libc::off_t::try_from(location + written as u64).map_err(|_| {
                    io_error(roastedduck_common::byte_format!(
                        "Could not write to file \"{}\": offset too large",
                        self.path
                    ))
                })?;
                // SAFETY: the iovecs point into `header` and `data`, which outlive the call.
                let result = unsafe {
                    libc::pwritev(
                        file.as_raw_fd(),
                        parts[skip..].as_ptr(),
                        (parts.len() - skip) as libc::c_int,
                        offset,
                    )
                };
                match result {
                    0 => {
                        let error = std::io::Error::from(std::io::ErrorKind::WriteZero);
                        return Err(self.error("write to", location, &error));
                    }
                    written_now if written_now > 0 => written += written_now.unsigned_abs(),
                    _ => {
                        let error = std::io::Error::last_os_error();
                        if error.kind() != std::io::ErrorKind::Interrupted {
                            return Err(self.error("write to", location, &error));
                        }
                    }
                }
            }
            Ok(())
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileExt;
            let buffer = [header, data].concat();
            let mut done = 0;
            while done < buffer.len() {
                done += file
                    .seek_write(&buffer[done..], location + done as u64)
                    .map_err(|error| self.error("write to", location, &error))?;
            }
            Ok(())
        }
    }

    fn error(&self, action: &str, location: u64, error: &std::io::Error) -> Error {
        io_error(roastedduck_common::byte_format!(
            "Could not {action} file \"{}\" at location {location}: {error}",
            self.path
        ))
    }

    fn size(&self) -> Result<u64> {
        self.file.size().map_err(|error| {
            if let Some(callback) = crate::file_system::callback_error(&error) {
                return callback;
            }
            io_error(roastedduck_common::byte_format!(
                "Could not get size of file \"{}\": {error}",
                self.path
            ))
        })
    }

    fn sync(&self) -> Result<()> {
        if let Some(mapping) = &self.mapping {
            mapping
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .sync()
                .map_err(|error| self.error("sync mapping for", 0, &error))?;
        }
        self.file.sync_data().map_err(|error| {
            if let Some(callback) = crate::file_system::callback_error(&error) {
                return callback;
            }
            io_error(roastedduck_common::byte_format!(
                "Could not fsync file \"{}\": {error}",
                self.path
            ))
        })
    }

    fn truncate(&self, size: u64) -> Result<()> {
        if let (Some(mapping), StorageFile::Local(file)) = (&self.mapping, &self.file) {
            mapping
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .trim(file, size);
            return Ok(());
        }
        self.file.set_len(size).map_err(|error| {
            if let Some(callback) = crate::file_system::callback_error(&error) {
                return callback;
            }
            io_error(roastedduck_common::byte_format!(
                "Could not truncate file \"{}\": {error}",
                self.path
            ))
        })
    }
}

impl Drop for FileHandle {
    fn drop(&mut self) {
        if let Some(logger) = &self.logger {
            logger.close();
        }
    }
}

/// The free-list bookkeeping (the members DuckDB guards with `single_file_block_lock`).
#[derive(Debug, Default)]
struct BlockState {
    /// Blocks that can be allocated.
    free_list: BTreeSet<BlockId>,
    /// Free blocks that still have a live handle; they join the free list on unregister.
    free_blocks_in_use: BTreeSet<BlockId>,
    /// Blocks referenced more than once, with their reference count.
    /// Blocks several segments share, with their number of references, in DuckDB's (libc++)
    /// `unordered_map` order, the order the free list lists them in.
    multi_use_blocks: BlockIdMap<u32>,
    /// Blocks freed since the last checkpoint: reusable once the next header is written.
    modified_blocks: BTreeSet<BlockId>,
    /// Blocks allocated since the last checkpoint.
    newly_used_blocks: BTreeSet<BlockId>,
    /// The number of blocks in the file.
    max_block: BlockId,
    iteration_count: u64,
    /// Which database header (0 or 1) is active.
    active_header: u8,
    /// The metadata pointer of the catalog.
    meta_block: u64,
    /// The metadata pointer of the free list.
    free_list_id: u64,
    /// The data blocks the checkpoint on disk references (they become free once a
    /// newer checkpoint no longer does).
    checkpoint_blocks: BTreeSet<BlockId>,
    /// While a checkpoint runs, the blocks of optimistic writes commits logged since it
    /// started: the checkpoint does not write their rows, but they stay in use.
    committed_during_checkpoint: Option<BTreeSet<BlockId>>,
}

/// How a block id is taken (`FreeBlockType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FreeBlockType {
    NewlyUsedBlock,
    CheckpointedBlock,
}

/// The main header version of a new file written for `storage_version`
/// (`SingleFileBlockManager::GetVersionNumber`): 64 before v1.2.0, otherwise the storage
/// version of the release that introduced it (written as 999 from v2.0.0 on).
fn main_header_version(storage_version: StorageVersion) -> StorageVersion {
    if storage_version < StorageVersion::V1_2_0 {
        return StorageVersion::V0_10_2;
    }
    StorageVersion::from_name(storage_version.name(false)).unwrap_or(StorageVersion::INVALID)
}

/// Options of a database file (DuckDB's `StorageManagerOptions`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockManagerOptions {
    pub file_io: FileIoOptions,
    pub read_only: bool,
    pub block_alloc_size: usize,
    /// The storage version to write (`storage_version`); `None` keeps the file's (and
    /// gives a new file the latest).
    pub storage_version: Option<StorageVersion>,
}

/// The block manager of a database file.
#[derive(Debug)]
pub struct SingleFileBlockManager {
    handle: FileHandle,
    block_alloc_size: usize,
    read_only: bool,
    /// `MainHeader::version_number` (999 from v2.0.0 on); a checkpoint upgrading the
    /// file from 64 raises it.
    version_number: AtomicU64,
    storage_version: StorageVersion,
    /// The random identity of the file, matched by its WAL (`MainHeader::db_identifier`);
    /// the salt of the key of an encrypted file.
    db_identifier: [u8; DB_IDENTIFIER_LEN],
    /// The block header: the checksum, behind the nonce and tag in an encrypted file.
    block_header_size: usize,
    /// How the blocks are encrypted, for an encrypted file.
    encryption: Option<FileEncryption>,
    registry: BlockRegistry,
    state: Mutex<BlockState>,
    /// How checkpoints compress segments (`force_compression` and related settings).
    compression: Mutex<CompressionConfig>,
}

impl SingleFileBlockManager {
    fn lock(&self) -> MutexGuard<'_, BlockState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The bytes in front of a block's checksum (`delta`): the nonce and tag of an
    /// encrypted file.
    fn delta(&self) -> usize {
        self.block_header_size - DEFAULT_BLOCK_HEADER_SIZE
    }

    /// Writes the main header: an 8-byte checksum followed by `content` zero-padded to
    /// 4 KiB, plaintext in an encrypted file too (`ChecksumAndWrite` skipping the block
    /// header).
    fn write_main_header_block(&self, content: &[u8]) -> Result<()> {
        let mut block = vec![0u8; FILE_HEADER_SIZE];
        block[DEFAULT_BLOCK_HEADER_SIZE..DEFAULT_BLOCK_HEADER_SIZE + content.len()].copy_from_slice(content);
        let sum = checksum(&block[DEFAULT_BLOCK_HEADER_SIZE..]);
        block[..DEFAULT_BLOCK_HEADER_SIZE].copy_from_slice(&sum.to_le_bytes());
        self.handle.write_at(&block, 0)
    }

    /// Writes a database header: `content` zero-padded to 4 KiB behind the block header,
    /// checksummed and, in an encrypted file, encrypted (`ChecksumAndWrite`).
    fn write_header_block(&self, content: &[u8], location: u64) -> Result<()> {
        let mut block = vec![0u8; FILE_HEADER_SIZE];
        let header = self.block_header_size;
        block[header..header + content.len()].copy_from_slice(content);
        self.seal_block(&mut block)?;
        self.handle.write_at(&block, location)
    }

    /// Stores the checksum of the data of `block` in front of it and, in an encrypted
    /// file, encrypts both behind their nonce and tag.
    fn seal_block(&self, block: &mut [u8]) -> Result<()> {
        let delta = self.delta();
        let sum = checksum(&block[self.block_header_size..]);
        block[delta..self.block_header_size].copy_from_slice(&sum.to_le_bytes());
        if let Some(encryption) = &self.encryption {
            encryption.encrypt_block(block, delta)?;
        }
        Ok(())
    }

    /// Decrypts a block read from an encrypted file and verifies its checksum
    /// (`ReadAndChecksum`).
    fn unseal_block(&self, block: &mut [u8], location: u64) -> Result<()> {
        if let Some(encryption) = &self.encryption {
            encryption.decrypt_block(block, self.delta())?;
        }
        verify_checksum(block, self.delta(), location)
    }

    /// Reads the main header and verifies its checksum; returns the bytes after the
    /// checksum.
    fn read_main_header_block(&self) -> Result<Vec<u8>> {
        let mut block = vec![0u8; FILE_HEADER_SIZE];
        self.handle.read_at(&mut block, 0)?;
        verify_checksum(&block, 0, 0)?;
        Ok(block.split_off(DEFAULT_BLOCK_HEADER_SIZE))
    }

    /// Reads a database header (`ReadAndChecksum`); returns the bytes after the block
    /// header.
    fn read_header_block(&self, location: u64) -> Result<Vec<u8>> {
        let mut block = vec![0u8; FILE_HEADER_SIZE];
        self.handle.read_at(&mut block, location)?;
        self.unseal_block(&mut block, location)?;
        Ok(block.split_off(self.block_header_size))
    }

    /// Creates a new database file (`CreateNewDatabase`), encrypted with the key of
    /// `encryption` (derived with a new salt and added to `keys`) if given.
    pub fn create_new(
        path: impl AsRef<[u8]>,
        options: BlockManagerOptions,
        encryption: Option<EncryptionOptions>,
        keys: &EncryptionKeyManager,
    ) -> Result<Self> {
        let path = path.as_ref();
        let file_system = DatabaseFileSystem::for_path(path);
        let file = file_system
            .open_with_io(
                path,
                OpenFlags {
                    read: true,
                    write: true,
                    create: true,
                    truncate: true,
                },
                options.file_io.mode,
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
        let storage_version = options.storage_version.unwrap_or(StorageVersion::LATEST);
        let version_number = main_header_version(storage_version).raw();
        let mut main_header = MainHeader::new(version_number);
        // The identifier is the salt of an encrypted file's key.
        if encryption.is_some() || StorageVersion::from_raw(version_number) >= StorageVersion::V1_4_0 {
            main_header.db_identifier = random_identifier()?;
        }
        let mut file_encryption = None;
        if let Some(mut encryption) = encryption {
            let mut derived = encryption.user_key.derive(&main_header.db_identifier);
            let cipher = if encryption.cipher == CipherType::Invalid {
                CipherType::Gcm
            } else {
                encryption.cipher
            };
            main_header.set_encrypted();
            if encryption.version == EncryptionVersion::None {
                roastedduck_crypto::Zeroize::zeroize(&mut derived);
                return Err(Error::new(
                    ErrorKind::InvalidConfiguration,
                    "No Encryption type set",
                ));
            }
            let key_id = keys.add_key_with_random_id(&mut derived)?;
            let key = keys
                .get_key(&key_id)
                .ok_or_else(|| Error::internal("the derived key was not added"))?;
            main_header.encryption_metadata = encryption_metadata(cipher, encryption.version);
            encrypt_canary(&mut main_header, &key)?;
            file_encryption = Some(FileEncryption {
                cipher,
                version: encryption.version,
                key_id,
                key,
            });
        }
        let block_header_size = if file_encryption.is_some() {
            ENCRYPTION_BLOCK_HEADER_SIZE
        } else {
            DEFAULT_BLOCK_HEADER_SIZE
        };
        let mut handle = FileHandle::new(file, path, file_system, options.file_io.mode);
        handle.enable_mapping(options)?;
        let manager = Self {
            handle,
            block_alloc_size: options.block_alloc_size,
            read_only: false,
            version_number: AtomicU64::new(version_number),
            storage_version,
            db_identifier: main_header.db_identifier,
            block_header_size,
            encryption: file_encryption,
            registry: BlockRegistry::default(),
            compression: Mutex::default(),
            state: Mutex::new(BlockState {
                active_header: 1,
                meta_block: INVALID_BLOCK_INDEX,
                free_list_id: INVALID_BLOCK_INDEX,
                ..BlockState::default()
            }),
        };
        let mut content = Vec::with_capacity(FILE_HEADER_SIZE);
        main_header.write(&mut content);
        manager.write_main_header_block(&content)?;
        // Each database header is serialized into a cleared buffer.
        let header = DatabaseHeader {
            iteration: 0,
            meta_block: INVALID_BLOCK_INDEX,
            free_list: INVALID_BLOCK_INDEX,
            block_count: 0,
            block_alloc_size: options.block_alloc_size as u64,
            vector_size: STANDARD_VECTOR_SIZE,
            storage_compatibility: storage_version,
        };
        let mut header_bytes = Vec::new();
        header.write(&mut header_bytes);
        manager.write_header_block(&header_bytes, FILE_HEADER_SIZE as u64)?;
        manager.write_header_block(&header_bytes, 2 * FILE_HEADER_SIZE as u64)?;
        manager.handle.sync()?;
        Ok(manager)
    }

    /// Opens an existing database file (`LoadExistingDatabase`); the free list is read
    /// with [`SingleFileBlockManager::load_free_list`] once the metadata manager exists.
    /// An encrypted file needs the key of `encryption`, whose derived key is added to
    /// `keys`.
    pub fn load_existing(
        path: impl AsRef<[u8]>,
        options: BlockManagerOptions,
        encryption: Option<EncryptionOptions>,
        keys: &EncryptionKeyManager,
    ) -> Result<Self> {
        let path = path.as_ref();
        let file_system = DatabaseFileSystem::for_path(path);
        if options.read_only && file_system.is_registered() && !file_system.exists(path)? {
            return Err(io_error(roastedduck_common::byte_format!(
                "Cannot open database \"{path}\" in read-only mode: database does not exist"
            )));
        }
        let file = file_system
            .open_with_io(
                path,
                OpenFlags {
                    read: true,
                    write: !options.read_only,
                    create: false,
                    truncate: false,
                },
                options.file_io.mode,
            )
            .map_err(|error| {
                if let Some(callback) = crate::file_system::callback_error(&error) {
                    return callback;
                }
                if options.read_only && error.kind() == std::io::ErrorKind::NotFound {
                    io_error(roastedduck_common::byte_format!(
                        "Cannot open database \"{path}\" in read-only mode: database does not exist"
                    ))
                } else {
                    io_error(roastedduck_common::byte_format!(
                        "Cannot open file \"{path}\": {}",
                        roastedduck_common::os_error_text(&error)
                    ))
                }
            })?;
        let handle = FileHandle::new(file, path, file_system, options.file_io.mode);
        // `MainHeader::CheckMagicBytes`.
        let not_a_database = || {
            io_error(roastedduck_common::byte_format!(
                "The file \"{path}\" exists, but it is not a valid DuckDB database file!"
            ))
        };
        if handle.size()? < (MAGIC_BYTE_OFFSET + MAGIC_BYTES.len()) as u64 {
            return Err(not_a_database());
        }
        let mut magic = [0u8; 4];
        handle.read_at(&mut magic, MAGIC_BYTE_OFFSET as u64)?;
        if &magic != MAGIC_BYTES {
            return Err(not_a_database());
        }
        let mut manager = Self {
            handle,
            block_alloc_size: options.block_alloc_size,
            read_only: options.read_only,
            version_number: AtomicU64::new(VERSION_NUMBER),
            storage_version: StorageVersion::V0_10_2,
            db_identifier: [0; DB_IDENTIFIER_LEN],
            // A key implies the block header of an encrypted file.
            block_header_size: if encryption.is_some() {
                ENCRYPTION_BLOCK_HEADER_SIZE
            } else {
                DEFAULT_BLOCK_HEADER_SIZE
            },
            encryption: None,
            registry: BlockRegistry::default(),
            compression: Mutex::default(),
            state: Mutex::new(BlockState::default()),
        };
        let main_bytes = manager.read_main_header_block()?;
        let main_header = MainHeader::read(&main_bytes)?;
        manager.db_identifier = main_header.db_identifier;
        if !main_header.is_encrypted() && encryption.is_some() {
            return Err(Error::catalog(roastedduck_common::byte_format!(
                "A key is explicitly specified, but database \"{path}\" is not encrypted"
            )));
        }
        if main_header.is_encrypted() {
            let Some(encryption) = encryption else {
                return Err(Error::catalog(roastedduck_common::byte_format!(
                    "Cannot open encrypted database \"{path}\" without a key"
                )));
            };
            manager.encryption = Some(check_encryption_key(path, &main_header, encryption, keys)?);
        }
        *manager.version_number.get_mut() = main_header.version_number;
        let h1 = DatabaseHeader::read(&main_header, &manager.read_header_block(FILE_HEADER_SIZE as u64)?)?;
        let h2 = DatabaseHeader::read(
            &main_header,
            &manager.read_header_block(2 * FILE_HEADER_SIZE as u64)?,
        )?;
        let (active_header, header) = if h1.iteration > h2.iteration {
            (0, h1)
        } else {
            (1, h2)
        };
        manager.initialize(&header, options)?;
        // Validate the existing headers before extending the reservation.
        manager.handle.enable_mapping(options)?;
        manager.lock().active_header = active_header;
        Ok(manager)
    }

    /// `Initialize`: adopts the active header.
    fn initialize(&mut self, header: &DatabaseHeader, options: BlockManagerOptions) -> Result<()> {
        // `Storage::VerifyBlockAllocSize`, failing as corruption.
        let alloc_size = header.block_alloc_size;
        if !alloc_size.is_power_of_two()
            || alloc_size < crate::storage_info::MIN_BLOCK_ALLOC_SIZE as u64
            || alloc_size > crate::storage_info::MAX_BLOCK_ALLOC_SIZE as u64
        {
            return Err(Error::new(
                ErrorKind::DataCorruption,
                format!("Corrupt database file: invalid block allocation size {alloc_size}"),
            ));
        }
        if i64::try_from(header.block_count).is_err() {
            return Err(Error::new(
                ErrorKind::DataCorruption,
                format!("Corrupt database file: invalid block count {}", header.block_count),
            ));
        }
        let path = &self.handle.path;
        if let Some(requested) = options.storage_version {
            if requested < header.storage_compatibility {
                return Err(Error::invalid_input(roastedduck_common::byte_format!(
                    "Error opening \"{path}\": cannot initialize database with storage version {requested} - which \
                     is lower than what the database itself uses ({}). The storage version of an existing database \
                     cannot be lowered.",
                    header.storage_compatibility
                )));
            }
            self.storage_version = requested;
        } else {
            self.storage_version = header.storage_compatibility;
        }
        if header.storage_compatibility > StorageVersion::LATEST {
            return Err(Error::invalid_input(roastedduck_common::byte_format!(
                "Error opening \"{path}\": file was written with a storage version greater than the latest version \
                 supported by this DuckDB instance. Try opening the file with a newer version of DuckDB."
            )));
        }
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        state.free_list_id = header.free_list;
        state.meta_block = header.meta_block;
        state.iteration_count = header.iteration;
        state.max_block = i64::try_from(header.block_count).map_err(|_| io_error("invalid block count"))?;
        self.block_alloc_size =
            usize::try_from(header.block_alloc_size).map_err(|_| io_error("invalid block size"))?;
        Ok(())
    }

    pub fn path(&self) -> &[u8] {
        &self.handle.path
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// The backend retained by this database and its WAL after registry removal.
    pub fn file_system(&self) -> &DatabaseFileSystem {
        &self.handle.file_system
    }

    /// Writes a new main header of `version_number` (`RewriteMainHeader`): like
    /// DuckDB's, it keeps neither the identifier nor the encryption metadata.
    fn rewrite_main_header(&self, version_number: StorageVersion) -> Result<()> {
        self.version_number.store(version_number.raw(), Ordering::Relaxed);
        let mut main_header = Vec::with_capacity(FILE_HEADER_SIZE);
        MainHeader::new(version_number.raw()).write(&mut main_header);
        self.write_main_header_block(&main_header)?;
        // avoid having the sync at the end write two blocks
        self.handle.sync()
    }

    /// The version number of the storage version reads and writes follow
    /// (`SingleFileBlockManager::GetVersionNumber`; unlike the main header's, never 999).
    pub fn storage_version_number(&self) -> StorageVersion {
        main_header_version(self.storage_version)
    }

    /// The file's version number (`MainHeader::version_number`).
    pub fn version_number(&self) -> u64 {
        self.version_number.load(Ordering::Relaxed)
    }

    /// The storage version reads and writes follow (`StorageManager::GetStorageVersion`).
    pub fn storage_version(&self) -> StorageVersion {
        self.storage_version
    }

    /// How checkpoints compress segments.
    pub fn compression_config(&self) -> CompressionConfig {
        *self.compression.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sets how checkpoints compress segments (`force_compression`).
    pub fn set_compression_config(&self, config: CompressionConfig) {
        *self.compression.lock().unwrap_or_else(PoisonError::into_inner) = config;
    }

    /// The identity of the file (`GetDBIdentifier`).
    pub fn db_identifier(&self) -> [u8; DB_IDENTIFIER_LEN] {
        self.db_identifier
    }

    /// The iteration of the active database header (`GetCheckpointIteration`).
    pub fn checkpoint_iteration(&self) -> u64 {
        self.lock().iteration_count
    }

    /// The metadata pointer of the catalog (`GetMetaBlock`).
    pub fn meta_block(&self) -> u64 {
        self.lock().meta_block
    }

    /// The number of blocks in the file (`TotalBlocks`).
    pub fn total_blocks(&self) -> u64 {
        u64::try_from(self.lock().max_block).unwrap_or(0)
    }

    /// The number of free blocks (`FreeBlocks`).
    pub fn free_blocks(&self) -> u64 {
        self.lock().free_list.len() as u64
    }

    /// Reads the free list and the metadata block list (`LoadFreeList`). Every other block
    /// of the file holds data the checkpoint on disk references.
    pub fn load_free_list(&self, metadata: &MetadataManager) -> Result<()> {
        // The data blocks of the checkpoint lie in the file: a block count beyond its end (a
        // corrupt header) adds none, and costs no memory, as DuckDB keeps no list of them.
        let blocks_in_file =
            BlockId::try_from(self.handle.size()?.saturating_sub(BLOCK_START) / self.block_alloc_size as u64)
                .unwrap_or(BlockId::MAX);
        let free_pointer = MetaBlockPointer::new(self.lock().free_list_id, 0);
        if !free_pointer.is_valid() {
            let mut state = self.lock();
            state.checkpoint_blocks = (0..state.max_block.min(blocks_in_file)).collect();
            return Ok(());
        }
        let mut reader = MetadataReader::new(metadata, free_pointer, true)?;
        let free_count = reader.read_u64()?;
        let mut free_list = BTreeSet::new();
        for _ in 0..free_count {
            free_list.insert(reader.read_i64()?);
        }
        let multi_use_count = reader.read_u64()?;
        let mut multi_use = Vec::new();
        for _ in 0..multi_use_count {
            let block = reader.read_i64()?;
            let count = reader.read_u32()?;
            multi_use.push((block, count));
        }
        metadata.read_block_list(&mut reader)?;
        let metadata_blocks: BTreeSet<BlockId> = metadata
            .metadata_info()
            .iter()
            .map(|block| block.block_id)
            .collect();
        {
            let mut state = self.lock();
            state.checkpoint_blocks = (0..state.max_block.min(blocks_in_file))
                .filter(|block| !free_list.contains(block) && !metadata_blocks.contains(block))
                .collect();
            state.free_list = free_list;
            state.multi_use_blocks.clear();
            for (block, count) in multi_use {
                state.multi_use_blocks.insert(block, count);
            }
        }
        metadata.mark_blocks_as_modified();
        Ok(())
    }

    fn free_block_id_internal(&self, kind: FreeBlockType) -> Result<BlockId> {
        let mut state = self.lock();
        let block_id = if let Some(&first) = state.free_list.iter().next() {
            state.free_list.remove(&first);
            first
        } else {
            let id = state.max_block;
            state.max_block += 1;
            id
        };
        if kind == FreeBlockType::NewlyUsedBlock {
            state.newly_used_blocks.insert(block_id);
        }
        drop(state);
        if self.registry.is_registered(block_id) {
            return Err(Error::internal(roastedduck_common::byte_format!(
                "Free block {block_id} is already registered"
            )));
        }
        Ok(block_id)
    }

    /// A block id to write new data to (`GetFreeBlockId`).
    pub fn get_free_block_id(&self) -> Result<BlockId> {
        self.free_block_id_internal(FreeBlockType::NewlyUsedBlock)
    }

    /// A block id for checkpoint data (`GetFreeBlockIdForCheckpoint`).
    pub fn get_free_block_id_for_checkpoint(&self) -> Result<BlockId> {
        self.free_block_id_internal(FreeBlockType::CheckpointedBlock)
    }

    /// The block id the next allocation returns (`PeekFreeBlockId`).
    pub fn peek_free_block_id(&self) -> BlockId {
        let state = self.lock();
        state.free_list.iter().next().copied().unwrap_or(state.max_block)
    }

    /// Marks a block written by an optimistic write as part of the persisted data once a
    /// commit logged it to the WAL (`MarkBlockAsCheckpointed`): it is no longer free in
    /// the free list the next checkpoint writes, and is freed once a checkpoint no longer
    /// references it, like the blocks of the checkpoint on disk.
    pub fn mark_block_as_checkpointed(&self, block_id: BlockId) {
        let mut state = self.lock();
        state.newly_used_blocks.remove(&block_id);
        state.checkpoint_blocks.insert(block_id);
        if let Some(committed) = &mut state.committed_during_checkpoint {
            committed.insert(block_id);
        }
    }

    /// Records that a checkpoint started while commits continue: the blocks they log
    /// until it writes its header stay in use, although the checkpoint does not reference
    /// them.
    pub fn start_checkpoint(&self) {
        self.lock().committed_during_checkpoint = Some(BTreeSet::new());
    }

    /// Marks a block read from the file as in use (`MarkBlockAsUsed`).
    pub fn mark_block_as_used(&self, block_id: BlockId) {
        let mut state = self.lock();
        if state.max_block <= block_id {
            while state.max_block < block_id {
                let free = state.max_block;
                state.free_list.insert(free);
                state.max_block += 1;
            }
            state.max_block += 1;
        } else if state.free_list.remove(&block_id) {
        } else {
            Self::increase_reference_count(&mut state, block_id);
        }
    }

    fn increase_reference_count(state: &mut BlockState, block_id: BlockId) {
        *state.multi_use_blocks.entry_or_insert_with(block_id, || 1) += 1;
    }

    /// `IncreaseBlockReferenceCount`.
    pub fn increase_block_reference_count(&self, block_id: BlockId) {
        Self::increase_reference_count(&mut self.lock(), block_id);
    }

    /// Marks a block as no longer needed (`MarkBlockAsModified`): blocks of this
    /// checkpoint are freed at once, blocks on disk after the next checkpoint.
    pub fn mark_block_as_modified(&self, block_id: BlockId) -> Result<()> {
        let mut state = self.lock();
        if let Some(count) = state.multi_use_blocks.get_mut(block_id) {
            *count -= 1;
            if *count <= 1 {
                state.multi_use_blocks.remove(block_id);
            }
            return Ok(());
        }
        if state.modified_blocks.contains(&block_id) {
            return Err(Error::internal(roastedduck_common::byte_format!(
                "MarkBlockAsModified called with already modified block id {block_id}"
            )));
        }
        if state.free_list.contains(&block_id) {
            return Err(Error::internal(roastedduck_common::byte_format!(
                "MarkBlockAsModified called with already freed block id {block_id}"
            )));
        }
        if state.newly_used_blocks.remove(&block_id) {
            self.add_free_block(&mut state, block_id);
        } else {
            state.modified_blocks.insert(block_id);
        }
        Ok(())
    }

    /// `AddFreeBlock`: a block with a live handle is freed when the handle goes away.
    fn add_free_block(&self, state: &mut BlockState, block_id: BlockId) -> bool {
        if self.registry.is_registered(block_id) {
            state.free_blocks_in_use.insert(block_id);
            false
        } else {
            state.free_list.insert(block_id);
            true
        }
    }

    /// `VerifyBlocks` (`debug_verify_blocks`): every block of the file is either used by
    /// the checkpoint (`usage`: how often it is referenced), newly used, free, or free but
    /// still in use; blocks used more than once are multi-use blocks with that count, and
    /// blocks used once are not free.
    pub fn verify_blocks(&self, usage: &BTreeMap<BlockId, u64>) -> Result<()> {
        let state = self.lock();
        let mut referenced = BTreeSet::new();
        for (&block, &count) in usage {
            if block == roastedduck_buffer::INVALID_BLOCK {
                continue;
            }
            if block >= state.max_block {
                return Err(Error::internal(format!(
                    "Block {block} is used, but it is bigger than the max block {}",
                    state.max_block
                )));
            }
            referenced.insert(block);
            if count > 1 {
                match state.multi_use_blocks.get(block) {
                    None => {
                        return Err(Error::internal(format!(
                            "Block {block} was used {count} times, but not present in multi_use_blocks"
                        )));
                    }
                    Some(&uses) if u64::from(uses) != count => {
                        return Err(Error::internal(format!(
                            "Block {block} was used {count} times, but multi_use_blocks says it is used {uses} times"
                        )));
                    }
                    Some(_) => {}
                }
            } else if state.free_list.contains(&block) {
                return Err(Error::internal(format!(
                    "Block {block} was used, but it is present in the free list"
                )));
            }
        }
        referenced.extend(state.newly_used_blocks.iter().copied());
        referenced.extend(state.free_list.iter().copied());
        referenced.extend(state.free_blocks_in_use.iter().copied());
        if referenced.len() as u64 != u64::try_from(state.max_block).unwrap_or(0) {
            let list = |blocks: &mut dyn Iterator<Item = BlockId>| {
                blocks
                    .map(|block| block.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let missing = list(&mut (0..state.max_block).filter(|block| !referenced.contains(block)));
            return Err(Error::internal(format!(
                "Block verification failed - blocks \"{missing}\" were not found as being used OR marked as free\nMax \
                 block: {}\nBlock usage: {}\nFree list: {}\nMulti-use blocks: {}\nNewly used blocks: {}",
                state.max_block,
                list(&mut usage.keys().copied()),
                list(&mut state.free_list.iter().copied()),
                list(&mut state.multi_use_blocks.keys()),
                list(&mut state.newly_used_blocks.iter().copied()),
            )));
        }
        Ok(())
    }

    /// Writes the free list and the database header of a checkpoint (`WriteHeader`).
    /// `data_blocks` are the data blocks the new checkpoint references; those of the
    /// previous checkpoint it no longer uses are freed, except blocks commits logged
    /// while it ran.
    pub fn write_header(
        &self,
        metadata: &MetadataManager,
        mut header: DatabaseHeader,
        data_blocks: &BTreeMap<BlockId, u32>,
        reference_order: &[BlockId],
        abort: crate::storage_manager::CheckpointAbort,
    ) -> Result<()> {
        let released: Vec<BlockId> = {
            let mut state = self.lock();
            let mut new_blocks: BTreeSet<BlockId> = data_blocks.keys().copied().collect();
            new_blocks.extend(state.committed_during_checkpoint.take().unwrap_or_default());
            let previous = std::mem::replace(&mut state.checkpoint_blocks, new_blocks);
            let released: Vec<BlockId> = previous.difference(&state.checkpoint_blocks).copied().collect();
            for &block in &released {
                state.multi_use_blocks.remove(block);
            }
            // Blocks optimistic writes added that the checkpoint keeps are in use now
            // (`CheckpointBlockIdMarker`).
            for block in data_blocks.keys() {
                state.newly_used_blocks.remove(block);
            }
            // Blocks shared by several segments are multi-use blocks. Those of segments
            // this checkpoint keeps (or that optimistic writes shared) take their count
            // now; a block left with one segment is one no longer.
            let raised: BTreeSet<BlockId> = reference_order.iter().copied().collect();
            for (&block, &uses) in data_blocks {
                if raised.contains(&block) {
                    continue;
                }
                if uses > 1 {
                    state.multi_use_blocks.insert(block, uses);
                } else {
                    state.multi_use_blocks.remove(block);
                }
            }
            // Blocks this checkpoint shared, in the order it shared them
            // (`IncreaseBlockReferenceCount`).
            for &block in reference_order {
                Self::increase_reference_count(&mut state, block);
            }
            released
        };
        for block in released {
            self.mark_block_as_modified(block)?;
        }
        let free_list_blocks = self.free_list_blocks(metadata)?;
        metadata.mark_blocks_as_modified();
        // The blocks this checkpoint frees are written as free, but they become usable only
        // once the new header is durable: the header on disk still points at them, and an
        // optimistic write that claimed one meanwhile would overwrite it (2.0.1's
        // `checkpoint_freed_blocks`).
        let (all_free_blocks, written_multi_use, checkpoint_freed) = {
            let mut state = self.lock();
            state.iteration_count += 1;
            header.iteration = state.iteration_count;
            let mut all_free = state.free_list.clone();
            all_free.extend(state.free_blocks_in_use.iter().copied());
            let checkpoint_freed: Vec<BlockId> = state.modified_blocks.iter().copied().collect();
            all_free.extend(checkpoint_freed.iter().copied());
            let mut written_multi_use = state.multi_use_blocks.copy();
            // Newly used blocks are still free for this checkpoint.
            let newly_used: Vec<BlockId> = state.newly_used_blocks.iter().copied().collect();
            for block in newly_used {
                all_free.insert(block);
                written_multi_use.remove(block);
            }
            (all_free, written_multi_use, checkpoint_freed)
        };
        if free_list_blocks.is_empty() {
            header.free_list = INVALID_BLOCK_INDEX;
        } else {
            let mut writer = MetadataWriter::with_handles(metadata, free_list_blocks);
            header.free_list = writer.meta_block_pointer()?.block_pointer;
            writer.write_u64(all_free_blocks.len() as u64)?;
            for block in &all_free_blocks {
                writer.write_i64(*block)?;
            }
            writer.write_u64(written_multi_use.len() as u64)?;
            for (block, &count) in written_multi_use.iter() {
                writer.write_i64(block)?;
                writer.write_u32(count)?;
            }
            metadata.write_block_list(&mut writer)?;
            writer.flush()?;
        }
        metadata.flush()?;
        header.block_count = self.total_blocks();
        header.storage_compatibility = self.storage_version;
        abort.check(crate::storage_manager::CheckpointAbort::AfterFreeListWrite)?;
        self.handle.sync()?;
        // A file of version 64 upgraded to a storage version that stores its
        // compatibility in the database header gets a version 65 main header.
        if self.version_number() == StorageVersion::V0_10_2.raw()
            && self.storage_version >= StorageVersion::V1_2_0
        {
            self.rewrite_main_header(StorageVersion::V1_2_0)?;
        }
        // A file of v2.0.0 or later written for an earlier version gets that version's
        // main header again.
        if self.version_number() == DEPRECATED_VERSION_NUMBER && self.storage_version < StorageVersion::V2_0_0
        {
            self.rewrite_main_header(self.storage_version)?;
        }
        let mut content = Vec::with_capacity(FILE_HEADER_SIZE);
        header.write(&mut content);
        let location = {
            let state = self.lock();
            if state.active_header == 1 {
                FILE_HEADER_SIZE as u64
            } else {
                2 * FILE_HEADER_SIZE as u64
            }
        };
        self.write_header_block(&content, location)?;
        {
            let mut state = self.lock();
            state.active_header = 1 - state.active_header;
            state.meta_block = header.meta_block;
            state.free_list_id = header.free_list;
        }
        self.handle.sync()?;
        let mut state = self.lock();
        for block in checkpoint_freed {
            state.modified_blocks.remove(&block);
            self.add_free_block(&mut state, block);
        }
        Ok(())
    }

    /// Reserves the metadata blocks the free list is written to (`GetFreeListBlocks`).
    fn free_list_blocks(&self, metadata: &MetadataManager) -> Result<Vec<crate::metadata::MetadataHandle>> {
        let block_size = metadata.metadata_block_size() - 8;
        let mut blocks = Vec::new();
        let mut allocated = 0;
        loop {
            let (free_count, multi_use_count) = {
                let state = self.lock();
                (
                    state.free_list.len()
                        + state.modified_blocks.len()
                        + state.free_blocks_in_use.len()
                        + state.newly_used_blocks.len(),
                    state.multi_use_blocks.len(),
                )
            };
            let free_list_size = 8 + 8 * free_count;
            let multi_use_size = 8 + 12 * multi_use_count;
            let metadata_blocks = 8 + 16 * metadata.block_count();
            let total = free_list_size + multi_use_size + metadata_blocks;
            if total < allocated {
                break;
            }
            blocks.push(metadata.allocate_handle()?);
            allocated += block_size;
        }
        Ok(blocks)
    }

    /// Syncs the database file (`FileSync`): the blocks optimistic writes added must be
    /// durable before a WAL entry refers to them.
    pub fn file_sync(&self) -> Result<()> {
        self.handle.sync()
    }

    /// Cuts free blocks off the end of the file (`Truncate`), and whatever lies beyond the
    /// last block, such as the blocks of a checkpoint that was aborted.
    pub fn truncate(&self) -> Result<()> {
        let mut state = self.lock();
        let mut truncated = false;
        while let Some(&last) = state.free_list.iter().next_back() {
            if last + 1 != state.max_block {
                break;
            }
            state.free_list.remove(&last);
            state.max_block -= 1;
            truncated = true;
        }
        let size = BLOCK_START + u64::try_from(state.max_block).unwrap_or(0) * self.block_alloc_size as u64;
        // The lock is held until the file is cut (`single_file_block_lock` in `Truncate`): a
        // block allocated meanwhile would lie past `size`, and its optimistic write could be
        // cut off.
        if truncated || self.handle.size()? > size {
            self.handle.truncate(size)?;
        }
        drop(state);
        Ok(())
    }

    /// Writes the data of block `block_id` behind its checksum, encrypted in an encrypted
    /// file (`ChecksumAndWrite`).
    pub fn write_block(&self, block_id: BlockId, data: &[u8]) -> Result<()> {
        if self.read_only {
            return Err(io_error("Cannot write to a database opened in read-only mode"));
        }
        let location = self.block_location(block_id)?;
        if self.encryption.is_some() {
            let mut block = vec![0u8; self.block_header_size + data.len()];
            block[self.block_header_size..].copy_from_slice(data);
            self.seal_block(&mut block)?;
            return self.handle.write_at(&block, location);
        }
        let sum = checksum(data);
        self.handle.write_parts_at(&sum.to_le_bytes(), data, location)
    }

    /// How the file is encrypted, if it is.
    pub fn encryption(&self) -> Option<&FileEncryption> {
        self.encryption.as_ref()
    }

    fn block_location(&self, block_id: BlockId) -> Result<u64> {
        let id = u64::try_from(block_id)
            .map_err(|_| Error::internal(roastedduck_common::byte_format!("invalid block id {block_id}")))?;
        Ok(BLOCK_START + id * self.block_alloc_size as u64)
    }
}

/// Verifies the checksum stored `delta` bytes into `block` against the data after it
/// (`CheckChecksum`).
fn verify_checksum(block: &[u8], delta: usize, location: u64) -> Result<()> {
    let mut stored = [0u8; 8];
    stored.copy_from_slice(&block[delta..delta + DEFAULT_BLOCK_HEADER_SIZE]);
    let stored = u64::from_le_bytes(stored);
    let computed = checksum(&block[delta + DEFAULT_BLOCK_HEADER_SIZE..]);
    if stored != computed {
        // 2.0.1 raises a `DataCorruptionException` (1.5.6 an `IOException`).
        return Err(Error::new_bytes(
            ErrorKind::DataCorruption,
            roastedduck_common::byte_format!(
                "Corrupt database file: computed checksum {computed} does not match stored checksum {stored} in \
                 block at location {location}"
            ),
        ));
    }
    Ok(())
}

/// Checks that the key of `encryption` opens the encrypted file at `path` and adds its
/// derived key to `keys` (`CheckAndAddEncryptionKey`), then checks the cipher: one given
/// must be the file's, and a file not encrypted with GCM needs it given, so that an
/// attacker cannot downgrade the cipher to one without integrity checks.
fn check_encryption_key(
    path: impl AsRef<[u8]>,
    header: &MainHeader,
    mut encryption: EncryptionOptions,
    keys: &EncryptionKeyManager,
) -> Result<FileEncryption> {
    let path = path.as_ref();
    let key = roastedduck_crypto::EncryptionKey::new(&mut encryption.user_key.derive(&header.db_identifier));
    if !decrypt_canary(header, &key)? {
        return Err(wrong_key());
    }
    let key_id = EncryptionKeyManager::generate_random_key_id()?;
    let key = keys.insert_key(&key_id, key);
    let stored = CipherType::from_u8(header.encryption_cipher());
    let given = encryption.cipher;
    if given != CipherType::Invalid && given != stored {
        return Err(Error::catalog(roastedduck_common::byte_format!(
            "Cannot open encrypted database \"{path}\" with a different cipher ({}) than the one used to create it \
             ({})",
            given.name(),
            stored.name()
        )));
    }
    if stored != CipherType::Gcm && given == CipherType::Invalid {
        return Err(Error::catalog(roastedduck_common::byte_format!(
            "Cannot open encrypted database \"{path}\" without explicitly specifying the encryption cipher for \
             security reasons. Please make sure you understand the security implications and re-attach the \
             database specifying the desired cipher."
        )));
    }
    if stored == CipherType::Cbc {
        return Err(Error::invalid_input("CBC cipher is disabled"));
    }
    // The serialized encryption version overrides the one asked for.
    let version = EncryptionVersion::from_u8(header.encryption_version()).unwrap_or_default();
    Ok(FileEncryption {
        cipher: stored,
        version,
        key_id,
        key,
    })
}

/// A random database identifier (`GenerateDBIdentifier`).
fn random_identifier() -> Result<[u8; DB_IDENTIFIER_LEN]> {
    let mut result = [0u8; DB_IDENTIFIER_LEN];
    roastedduck_crypto::generate_random_data(&mut result)?;
    Ok(result)
}

impl BlockManager for SingleFileBlockManager {
    fn block_alloc_size(&self) -> usize {
        self.block_alloc_size
    }

    fn total_blocks(&self) -> u64 {
        Self::total_blocks(self)
    }

    fn free_blocks(&self) -> u64 {
        Self::free_blocks(self)
    }

    fn block_header_size(&self) -> usize {
        self.block_header_size
    }

    fn in_memory(&self) -> bool {
        false
    }

    fn read(&self, block_id: BlockId, buffer: &mut FileBuffer) -> Result<()> {
        let location = self.block_location(block_id)?;
        let bytes = buffer.internal_mut();
        self.handle.read_at(bytes, location)?;
        self.unseal_block(bytes, location)
    }

    fn read_contiguous(&self, first: BlockId, bytes: &mut [u8]) -> Result<bool> {
        if !bytes.len().is_multiple_of(self.block_alloc_size) {
            return Err(Error::internal("partial block in native prefetch"));
        }
        let location = self.block_location(first)?;
        self.handle.read_at(bytes, location)?;
        for (offset, block) in bytes.chunks_exact_mut(self.block_alloc_size).enumerate() {
            self.unseal_block(block, location + (offset * self.block_alloc_size) as u64)?;
        }
        Ok(true)
    }

    /// Blocks are immutable while their handle lives (a rewritten block gets a new
    /// handle), so the checksum verified by the first read is not computed again when a
    /// released table block is read back; an encrypted block is decrypted (and its tag
    /// checked) again.
    fn reread(&self, block_id: BlockId, buffer: &mut FileBuffer) -> Result<()> {
        let location = self.block_location(block_id)?;
        let bytes = buffer.internal_mut();
        self.handle.read_at(bytes, location)?;
        if let Some(encryption) = &self.encryption {
            encryption.decrypt_block(bytes, self.delta())?;
        }
        Ok(())
    }

    fn write(&self, block_id: BlockId, buffer: &FileBuffer) -> Result<()> {
        // SAFETY: blocks are written while no one modifies them (checkpoints write
        // blocks they own).
        let bytes = unsafe { buffer.internal() };
        self.write_block(block_id, &bytes[self.block_header_size..])
    }

    fn registry(&self) -> &BlockRegistry {
        &self.registry
    }

    /// `UnregisterBlock`: a freed block whose handle went away becomes reusable.
    fn unregister_block(&self, block_id: BlockId) {
        self.registry().unregister(block_id);
        let mut state = self.lock();
        if state.free_blocks_in_use.remove(&block_id) {
            state.free_list.insert(block_id);
        }
    }
}

/// Whether `path` looks like a database file that exists.
pub fn database_exists(path: impl AsRef<[u8]>) -> bool {
    roastedduck_common::native_file_path(path.as_ref()).is_ok_and(|path| path.exists())
}
