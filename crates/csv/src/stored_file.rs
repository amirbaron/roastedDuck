//! The stored bytes of a CSV file, read by position so that threads can share the file
//! (the `FileHandle` a `CSVFileHandle` owns). Remote files are read through the external
//! file cache (`CachingMode::CACHE_REMOTE_ONLY`).

use std::fs::File;
use std::io::{Error as IoError, Read, Result as IoResult};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use roastedduck_common::Result;
use roastedduck_function::caching_file_system::CachingFileHandle;
use roastedduck_function::external_file_cache::CacheValidationMode;
use roastedduck_function::logging::FileSystemLogger;
use roastedduck_function::registered_files::{self, FileHandle};

use crate::buffer::{is_a_directory, open_error};

#[derive(Debug)]
enum Storage {
    Local {
        file: File,
        logger: Option<FileSystemLogger>,
    },
    Memory(Arc<[u8]>),
    Registered(Arc<dyn FileHandle>),
    Remote(CachingFileHandle),
}

/// An open file. A pipe has no positions: its bytes come in order, whatever is asked for.
#[derive(Debug)]
pub(crate) struct StoredFile {
    storage: Storage,
    size: u64,
    can_seek: bool,
    /// The bytes read that no scan has counted yet, before they are decompressed or
    /// decoded (`TakeStoredBytesRead`).
    pub(crate) unread_count: AtomicU64,
}

impl StoredFile {
    /// `FileSystem::OpenFile` of a file to read.
    pub(crate) fn open(path: &[u8]) -> Result<Self> {
        roastedduck_function::file_system::verify_can_access_file(path)?;
        let (storage, size, can_seek) = if let Some(fs) = registered_files::lookup(path) {
            if fs.is_remote() {
                let client = roastedduck_function::file_system::opener();
                let handle = CachingFileHandle::open_direct(
                    client.as_ref().and_then(|client| client.external_file_cache()),
                    path,
                    CacheValidationMode::of_client(client.as_deref()),
                )?;
                let size = handle.file_size()?;
                (Storage::Remote(handle), size, true)
            } else {
                let handle = fs.open(path, false)?;
                let size = handle.size()?;
                (Storage::Registered(handle), size, true)
            }
        } else if let Some(file) = roastedduck_function::object_store::lookup(path) {
            let size = file.bytes.len() as u64;
            (Storage::Memory(Arc::clone(&file.bytes)), size, true)
        } else {
            roastedduck_function::debug_fs::delay()?;
            let file = File::open(roastedduck_function::file_system::local_reader_path(path)?)
                .map_err(|error| open_error(path, &error))?;
            let metadata = file.metadata().map_err(|error| open_error(path, &error))?;
            if metadata.is_dir() {
                return Err(is_a_directory(path));
            }
            let logger = FileSystemLogger::open(path);
            (
                Storage::Local { file, logger },
                metadata.len(),
                metadata.is_file(),
            )
        };
        Ok(Self {
            storage,
            size,
            can_seek,
            unread_count: AtomicU64::new(0),
        })
    }

    pub(crate) fn size(&self) -> u64 {
        self.size
    }

    pub(crate) fn can_seek(&self) -> bool {
        self.can_seek
    }

    fn is_remote(&self) -> bool {
        matches!(self.storage, Storage::Remote(_))
    }

    /// Reads up to `buffer.len()` bytes at `location`; 0 at the end of the file.
    pub(crate) fn read_at(&self, buffer: &mut [u8], location: u64) -> IoResult<usize> {
        let started = std::time::Instant::now();
        let read = match &self.storage {
            Storage::Local { file, logger } => {
                roastedduck_function::debug_fs::delay().map_err(IoError::other)?;
                let read = if self.can_seek {
                    read_local(file, buffer, location)?
                } else {
                    let mut pipe = file;
                    pipe.read(buffer)?
                };
                if let Some(logger) = logger {
                    logger.read(read as u64, location);
                }
                read
            }
            Storage::Memory(bytes) => {
                let rest = usize::try_from(location)
                    .ok()
                    .and_then(|start| bytes.get(start..))
                    .unwrap_or_default();
                let count = rest.len().min(buffer.len());
                buffer[..count].copy_from_slice(&rest[..count]);
                count
            }
            Storage::Registered(handle) => {
                let read = handle.read_at(location, buffer).map_err(IoError::other)?;
                if read > buffer.len() {
                    return Err(IoError::new(
                        std::io::ErrorKind::InvalidData,
                        "Registered filesystem returned an invalid read count",
                    ));
                }
                read
            }
            Storage::Remote(handle) => {
                let left = usize::try_from(self.size.saturating_sub(location)).unwrap_or(usize::MAX);
                let count = left.min(buffer.len());
                handle
                    .read_into(&mut buffer[..count], location)
                    .map_err(IoError::other)?;
                count
            }
        };
        // The cache counts what it really reads from a remote file.
        if !self.is_remote() {
            roastedduck_common::profiling::track_read(read as u64, started.elapsed());
        }
        self.unread_count.fetch_add(read as u64, Ordering::Relaxed);
        Ok(read)
    }
}

impl Drop for StoredFile {
    fn drop(&mut self) {
        if let Storage::Local {
            logger: Some(logger), ..
        } = &self.storage
        {
            logger.close();
        }
    }
}

#[cfg(unix)]
fn read_local(file: &File, buffer: &mut [u8], location: u64) -> IoResult<usize> {
    std::os::unix::fs::FileExt::read_at(file, buffer, location)
}

#[cfg(windows)]
fn read_local(file: &File, buffer: &mut [u8], location: u64) -> IoResult<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buffer, location)
}

/// A stored file read from its start to its end, for a decompressor or a decoder. Those
/// ask for little at a time, so a remote file is read in windows that grow as the reads go
/// on: the parts of a large window are fetched in parallel.
#[derive(Debug)]
pub(crate) struct StoredStream {
    file: Arc<StoredFile>,
    position: u64,
    window: Vec<u8>,
    /// Where the next read of the window starts.
    window_position: usize,
    window_size: usize,
}

impl StoredStream {
    const FIRST_WINDOW: usize = 1 << 20;
    const LARGEST_WINDOW: usize = 1 << 24;

    pub(crate) fn new(file: Arc<StoredFile>) -> Self {
        Self {
            file,
            position: 0,
            window: Vec::new(),
            window_position: 0,
            window_size: Self::FIRST_WINDOW,
        }
    }

    /// Reads the next window of the file.
    fn advance(&mut self) -> IoResult<()> {
        let left = usize::try_from(self.file.size().saturating_sub(self.position)).unwrap_or(usize::MAX);
        self.window.resize(left.min(self.window_size), 0);
        self.window_position = 0;
        let read = self.file.read_at(&mut self.window, self.position);
        self.window.truncate(*read.as_ref().unwrap_or(&0));
        self.position += read? as u64;
        self.window_size = (self.window_size * 2).min(Self::LARGEST_WINDOW);
        Ok(())
    }
}

impl Read for StoredStream {
    fn read(&mut self, buffer: &mut [u8]) -> IoResult<usize> {
        if !self.file.is_remote() {
            let read = self.file.read_at(buffer, self.position)?;
            self.position += read as u64;
            return Ok(read);
        }
        if self.window_position == self.window.len() {
            self.advance()?;
        }
        let rest = &self.window[self.window_position..];
        let count = rest.len().min(buffer.len());
        buffer[..count].copy_from_slice(&rest[..count]);
        self.window_position += count;
        Ok(count)
    }
}
