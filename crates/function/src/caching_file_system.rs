//! Reading files through the external file cache (DuckDB's `CachingFileSystem` and
//! `CachingFileHandle`, `caching_file_system.cpp`). A range read pins the
//! relevant blocks and fills only missing or dropped blocks.
//!
//! The handle opens the file lazily: with validation off and the file cached, it serves
//! reads, size and modification time from the cache without touching the file.

use std::fs::File;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use roastedduck_buffer::{BufferHandle, DestroyBufferUpon, MemoryTag};
use roastedduck_common::{Error, ErrorKind, Result};

use crate::external_file_cache::{
    CacheValidationMode, CachedFile, CachedFileRange, ExternalFileCache, Freshness, ValidationInfo,
};

fn io_error(message: impl Into<roastedduck_common::ByteString>) -> Error {
    Error::new_bytes(ErrorKind::Io, message.into())
}

#[cfg(unix)]
fn native_io_reason(error: &std::io::Error) -> roastedduck_common::ByteString {
    unsafe extern "C" {
        #[cfg_attr(target_env = "gnu", link_name = "__xpg_strerror_r")]
        fn strerror_r(
            error: std::ffi::c_int,
            buffer: *mut std::ffi::c_char,
            length: usize,
        ) -> std::ffi::c_int;
    }
    if let Some(errno) = error.raw_os_error() {
        let mut buffer = [0u8; 1024];
        // SAFETY: the POSIX function writes at most buffer.len() bytes to this
        // caller-owned allocation, including its terminating NUL.
        if unsafe { strerror_r(errno, buffer.as_mut_ptr().cast(), buffer.len()) } == 0 {
            let length = buffer.iter().position(|byte| *byte == 0).unwrap_or(buffer.len());
            return buffer[..length].into();
        }
    }
    error.to_string().into()
}
#[cfg(not(unix))]
fn native_io_reason(error: &std::io::Error) -> roastedduck_common::ByteString {
    error.to_string().into()
}

/// An open local file with what the cache validates it by.
#[derive(Debug)]
struct OpenFile {
    file: ReadFile,
    /// The version when the file was opened. The tag of a local file is its device, inode,
    /// size and modification time (`GetPosixVersionTag`), hex-encoded.
    version: ValidationInfo,
}

#[derive(Debug)]
enum ReadFile {
    Local {
        file: File,
        delay_ms: u64,
        logger: Option<crate::logging::FileSystemLogger>,
    },
    Memory(Arc<[u8]>),
    Registered(Arc<dyn crate::registered_files::FileHandle>),
}

/// Apply the local filesystem test delay to physical operations only.
/// A statement deadline can expire while the underlying call is delayed.
fn local_delay(mut millis: u64) -> Result<()> {
    if millis == 0 {
        return Ok(());
    }
    let client = crate::file_system::opener();
    while millis != 0 {
        let step = millis.min(10);
        std::thread::sleep(std::time::Duration::from_millis(step));
        millis -= step;
        if let Some(client) = &client {
            client.interrupt_check()?;
        }
    }
    Ok(())
}

impl OpenFile {
    /// `LocalFileSystem::OpenFile` for reading, with its errors.
    fn open(path: &[u8], direct_io: bool) -> Result<Self> {
        crate::file_system::verify_can_access_file(path)?;
        crate::debug_fs::delay()?;
        if let Some(fs) = crate::registered_files::lookup(path) {
            let handle = if direct_io {
                fs.open_read_direct(path)?
            } else {
                fs.open(path, false)?
            };
            let size = handle.size()?;
            let last_modified = handle.modified()?;
            let version_tag = handle.version_tag()?;
            return Ok(Self {
                file: ReadFile::Registered(handle),
                version: ValidationInfo { file_size: size, last_modified, version_tag, freshness: None },
            });
        }
        if let Some(file) = crate::object_store::lookup(path) {
            return Ok(Self {
                file: ReadFile::Memory(Arc::clone(&file.bytes)),
                version: ValidationInfo {
                    file_size: file.bytes.len() as u64,
                    ..ValidationInfo::default()
                },
            });
        }
        let delay_ms = crate::file_system::opener()
            .and_then(|client| client.settings())
            .and_then(|settings| settings.current_setting("debug_local_file_system_delay_ms").ok())
            .and_then(|value| value.as_u64())
            .unwrap_or_default();
        local_delay(delay_ms)?;
        // POSIX open receives path.c_str(); retain the full native path in diagnostics.
        let local = path.split(|byte| *byte == 0).next().unwrap_or_default();
        let file = File::open(crate::file_system::native_path(local)?).map_err(|error| {
            let reason = native_io_reason(&error);
            let result = io_error(roastedduck_common::byte_format!(
                "Cannot open file \"{path}\": {reason}"
            ));
            match error.raw_os_error() {
                Some(errno) => result.with_extra_info("errno", errno.to_string()),
                None => result,
            }
        })?;
        let metadata = file.metadata().map_err(|error| {
            io_error(roastedduck_common::byte_format!(
                "Could not get file size of \"{path}\": {error}"
            ))
        })?;
        let (last_modified, version_tag) = file_version(&metadata);
        Ok(Self {
            file: ReadFile::Local {
                file,
                delay_ms,
                logger: crate::logging::FileSystemLogger::open(path),
            },
            version: ValidationInfo {
                file_size: metadata.len(),
                last_modified,
                version_tag,
                freshness: None,
            },
        })
    }

    /// The version that is read, with what the reads so far say about using their data again.
    fn validation(&self) -> ValidationInfo {
        ValidationInfo { freshness: self.freshness(), ..self.version.clone() }
    }

    fn freshness(&self) -> Option<Freshness> {
        match &self.file {
            ReadFile::Registered(handle) => handle.freshness(),
            _ => None,
        }
    }

    /// Reads `buffer.len()` bytes at `location`, counted for the running query
    /// (`FileHandle::Read`).
    fn read_exact_at(&self, path: &[u8], buffer: &mut [u8], location: u64) -> Result<()> {
        let started = std::time::Instant::now();
        self.read_untracked(path, buffer, location)?;
        roastedduck_common::profiling::track_read(buffer.len() as u64, started.elapsed());
        Ok(())
    }

    /// `LocalFileSystem::Read` of `buffer.len()` bytes at `location`.
    fn read_untracked(&self, path: &[u8], buffer: &mut [u8], location: u64) -> Result<()> {
        let end = location.checked_add(buffer.len() as u64);
        if end.is_none_or(|end| end > self.version.file_size) {
            return Err(io_error(roastedduck_common::byte_format!(
                "Could not read enough bytes from file \"{path}\": attempted to read {} bytes from location {location}",
                buffer.len()
            )));
        }
        crate::debug_fs::delay()?;
        if let ReadFile::Registered(handle) = &self.file {
            let n = handle.read_at(location, buffer)?;
            if n != buffer.len() {
                return Err(io_error("Registered filesystem returned a short read"));
            }
            return Ok(());
        }
        if let ReadFile::Memory(bytes) = &self.file {
            let start =
                usize::try_from(location).map_err(|_| io_error("File offset exceeds addressable memory"))?;
            buffer.copy_from_slice(&bytes[start..start + buffer.len()]);
            return Ok(());
        }
        let ReadFile::Local { file, logger, delay_ms } = &self.file else {
            return Err(Error::internal("Missing local file handle"));
        };
        local_delay(*delay_ms)?;
        read_exact_at(file, buffer, location).map_err(|error| {
            io_error(roastedduck_common::byte_format!(
                "Could not read from file \"{path}\": {error}"
            ))
        })?;
        // Log the actual local read, after cache lookup and any gap
        // expansion. Registered handles are responsible for their own IO.
        if let Some(logger) = logger {
            logger.read(buffer.len() as u64, location);
        }
        Ok(())
    }
}

impl Drop for OpenFile {
    fn drop(&mut self) {
        if let ReadFile::Local {
            logger: Some(logger), ..
        } = &self.file
        {
            logger.close();
        }
    }
}

/// The modification time in microseconds and the version tag of a file.
#[cfg(unix)]
pub fn file_version(metadata: &std::fs::Metadata) -> (i64, String) {
    use std::fmt::Write as _;
    use std::os::unix::fs::MetadataExt;
    let last_modified = metadata
        .mtime()
        .saturating_mul(1_000_000)
        .saturating_add(metadata.mtime_nsec() / 1_000);
    let mut version_tag = String::with_capacity(64);
    for part in [
        metadata.dev(),
        metadata.ino(),
        metadata.size(),
        last_modified as u64,
    ] {
        for byte in part.to_le_bytes() {
            let _ = write!(version_tag, "{byte:02x}");
        }
    }
    (last_modified, version_tag)
}

/// The modification time of a file; Windows has no version tag (`GetVersionTag`).
#[cfg(not(unix))]
pub fn file_version(metadata: &std::fs::Metadata) -> (i64, String) {
    let last_modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX / 1_000_000) * 1_000_000
        });
    (last_modified, String::new())
}

#[cfg(unix)]
fn read_exact_at(file: &File, buffer: &mut [u8], offset: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buffer, offset)
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut buffer: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    while !buffer.is_empty() {
        let read = std::os::windows::fs::FileExt::seek_read(file, buffer, offset)?;
        if read == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        buffer = &mut buffer[read..];
        offset += read as u64;
    }
    Ok(())
}

/// A read pins its cache blocks and, for reads spanning multiple blocks,
/// the contiguous view. Uncached reads release their charge on unpin.
#[derive(Debug)]
pub struct CachedRead {
    data: ReadData,
    offset: usize,
    len: usize,
}

#[derive(Debug)]
enum ReadData {
    Pinned(BufferHandle),
    Combined { merged: BufferHandle, _pins: Vec<BufferHandle> },
    Owned(Vec<u8>),
}

impl CachedRead {
    fn pinned(handle: BufferHandle, offset: usize, len: usize) -> Self {
        Self {
            data: ReadData::Pinned(handle),
            offset,
            len,
        }
    }

    /// The bytes read.
    pub fn bytes(&self) -> &[u8] {
        match &self.data {
            // SAFETY: a cached range is written only before it enters the cache, by the
            // thread that allocated it; afterwards every pin only reads it.
            ReadData::Pinned(handle) | ReadData::Combined { merged: handle, .. } => unsafe {
                &handle.as_slice()[self.offset..self.offset + self.len]
            },
            ReadData::Owned(bytes) => &bytes[self.offset..self.offset + self.len],
        }
    }
}

/// Copies the part of `blocks` from `location` on that fills `target`.
fn copy_blocks(blocks: &[(Arc<CachedFileRange>, BufferHandle)], target: &mut [u8], location: u64) {
    let end = location + target.len() as u64;
    for (block, pin) in blocks {
        let start = block.location.max(location);
        let stop = block.end().min(end);
        if start >= stop {
            continue;
        }
        let dest = (start - location) as usize;
        let src = (start - block.location) as usize;
        let count = (stop - start) as usize;
        // SAFETY: every pin references a completed block. Its contents
        // are immutable while in the cache.
        target[dest..dest + count].copy_from_slice(unsafe { &pin.as_slice()[src..src + count] });
    }
}

/// Sufficient statistics for fitting fixed read latency and seconds/byte.
/// Cache hits never reach the physical handle and contribute no samples.
#[derive(Default, Debug)]
struct ReadThroughput {
    samples: u64,
    bytes: f64,
    seconds: f64,
    squares: f64,
    products: f64,
}

impl ReadThroughput {
    fn record(&mut self, bytes: usize, seconds: f64) {
        if bytes == 0 || seconds <= 0.0 {
            return;
        }
        let bytes = bytes as f64;
        self.samples += 1;
        self.bytes += bytes;
        self.seconds += seconds;
        self.squares += bytes * bytes;
        self.products += bytes * seconds;
    }

    fn estimate(&self) -> Option<(f64, f64)> {
        if self.samples < 2 {
            return None;
        }
        let n = self.samples as f64;
        let variance = self.squares - self.bytes * self.bytes / n;
        if variance <= 0.0 {
            return None;
        }
        let slope = (self.products - self.bytes * self.seconds / n) / variance;
        let latency = (self.seconds - slope * self.bytes) / n;
        (slope > 0.0 && latency > 0.0).then(|| (latency, 1.0 / slope))
    }
}

/// A file read through the external file cache (DuckDB's `CachingFileHandle`). Every
/// method takes `&self`: threads share a handle and read positionally.
#[derive(Debug)]
pub struct CachingFileHandle {
    throughput: Mutex<ReadThroughput>,
    reader_sized: bool,
    direct_io: bool,
    /// The database's cache; `None` outside a database, where reads go to the file.
    cache: Option<Arc<ExternalFileCache>>,
    path: roastedduck_common::ByteString,
    /// Whether cached data is checked against the file (`Validate()`).
    validate: bool,
    /// The file's entry in the cache (`cached_file`).
    cached_file: Mutex<Option<Arc<CachedFile>>>,
    /// The file, once opened (`file_handle`).
    file: Mutex<Option<Arc<OpenFile>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl CachingFileHandle {
    /// Opens `path` for reading through `cache` (`CachingFileSystem::OpenFile`); the
    /// file itself is opened now unless validation is off and the cache holds some of it.
    pub fn open(
        cache: Option<Arc<ExternalFileCache>>,
        path: impl AsRef<[u8]>,
        validation: CacheValidationMode,
    ) -> Result<Self> {
        Self::open_with_mode(cache, path.as_ref(), validation, false)
    }

    pub fn open_direct(
        cache: Option<Arc<ExternalFileCache>>,
        path: &[u8],
        validation: CacheValidationMode,
    ) -> Result<Self> {
        Self::open_with_mode(cache, path, validation, true)
    }

    fn open_with_mode(
        cache: Option<Arc<ExternalFileCache>>,
        path: &[u8],
        validation: CacheValidationMode,
        direct_io: bool,
    ) -> Result<Self> {
        // A validated cache hit can avoid opening the file. Check access
        // before looking it up and keep different connection homes apart.
        crate::file_system::verify_access_settings(path, false)?;
        let resolved = crate::file_system::expand_path_bytes(path);
        let path = resolved.as_bytes();
        let cached_file = cache
            .as_ref()
            .filter(|cache| cache.should_cache_file(path))
            .map(|cache| cache.get_or_create_cached_file(path));
        let handle = Self {
            throughput: Mutex::default(),
            reader_sized: false,
            direct_io,
            validate: validation.should_validate(path),
            path: path.into(),
            cached_file: Mutex::new(cached_file.clone()),
            file: Mutex::new(None),
            cache,
        };
        let cached_ranges = cached_file.is_some_and(|file| !file.read().ranges.is_empty());
        if !handle.cache_enabled() || handle.validate() || !cached_ranges {
            handle.file_handle()?;
        }
        Ok(handle)
    }

    /// Use the reader's coalesced ranges under automatic request sizing.
    #[must_use]
    pub fn with_reader_sizing(mut self) -> Self {
        self.reader_sized = true;
        self
    }

    pub fn path(&self) -> &[u8] {
        &self.path
    }

    fn cache_enabled(&self) -> bool {
        self.cache
            .as_ref()
            .is_some_and(|cache| cache.is_enabled() && cache.should_cache_file(&self.path))
    }

    /// Whether cached data is checked against the file (`Validate`).
    pub fn validate(&self) -> bool {
        self.validate
            || self
                .cache
                .as_ref()
                .is_none_or(|cache| !cache.should_cache_file(&self.path))
    }

    fn current_cached_file(&self) -> Option<Arc<CachedFile>> {
        lock(&self.cached_file).clone()
    }

    /// The open file, opening it (and checking the cached data against it) if needed
    /// (`GetFileHandle`).
    fn file_handle(&self) -> Result<Arc<OpenFile>> {
        let cached_file = self.current_cached_file();
        let mut file = lock(&self.file);
        if let Some(open) = &*file {
            return Ok(Arc::clone(open));
        }
        // Blocks are fetched in parallel, which a handle with a read buffer of its own
        // cannot do (`FILE_FLAGS_PARALLEL_ACCESS`). Without the cache that buffer still
        // saves requests to a caller that reads little at a time.
        let direct_io = self.direct_io || self.cache_enabled();
        let open = Arc::new(OpenFile::open(&self.path, direct_io)?);
        if let Some(cached_file) = cached_file {
            let current = open.validation();
            let mut state = cached_file.write();
            let expired = !self.validate() && state.validation.is_expired();
            // Without validation the cached version stands until its server's deadline.
            if self.validate() || expired || state.validation.file_size == 0 {
                let valid = !expired && state.validation.is_valid_for(self.validate(), &current);
                if !valid {
                    state.drop_blocks();
                }
                // Validators confirm the data anew; without them its first deadline stays.
                let deadline = state.validation.freshness;
                let keep_deadline = valid && !current.has_validators();
                state.validation = current;
                if keep_deadline {
                    state.validation.freshness = deadline;
                }
                state.can_seek = true;
                state.on_disk_file = matches!(open.file, ReadFile::Local { .. });
            }
        }
        *file = Some(Arc::clone(&open));
        Ok(open)
    }

    /// The handle's cache entry, replaced (and the file reopened) if the cache was
    /// disabled or enabled since (`EnsureCachedFileCurrent`).
    fn ensure_cached_file_current(&self) -> Result<Option<Arc<CachedFile>>> {
        let Some(cache) = &self.cache else {
            return Ok(None);
        };
        if let Some(current) = self.current_cached_file()
            && current.generation == cache.generation()
        {
            return Ok(Some(current));
        }
        let needs_reopen = lock(&self.file).take().is_some();
        let current = cache.get_or_create_cached_file(&self.path);
        *lock(&self.cached_file) = Some(Arc::clone(&current));
        if needs_reopen {
            self.file_handle()?;
        }
        Ok(Some(current))
    }

    /// A property of the file: from the cache when not validating, else from the file.
    fn property<T>(
        &self,
        cached: impl Fn(&crate::external_file_cache::CachedFileState) -> T,
        file: impl Fn(&OpenFile) -> T,
    ) -> Result<T> {
        if !self.validate()
            && let Some(cached_file) = self.ensure_cached_file_current()?
        {
            return Ok(cached(&cached_file.read()));
        }
        Ok(file(&*self.file_handle()?))
    }

    /// `GetFileSize`.
    pub fn file_size(&self) -> Result<u64> {
        self.property(|state| state.validation.file_size, |file| file.version.file_size)
    }

    pub fn on_disk_file(&self) -> Result<bool> {
        self.property(
            |state| state.on_disk_file,
            |file| matches!(file.file, ReadFile::Local { .. }),
        )
    }

    pub fn can_seek(&self) -> Result<bool> {
        self.property(|state| state.can_seek, |_| true)
    }

    /// `GetLastModifiedTime`, in microseconds since the epoch.
    pub fn last_modified(&self) -> Result<i64> {
        self.property(|state| state.validation.last_modified, |file| file.version.last_modified)
    }

    /// `GetVersionTag`.
    pub fn version_tag(&self) -> Result<String> {
        self.property(
            |state| state.validation.version_tag.clone(),
            |file| file.version.version_tag.clone(),
        )
    }

    /// Reads `buffer.len()` bytes at `location` from the file, bypassing the cache
    /// (`GetFileHandle().Read`).
    pub fn read_direct(&self, buffer: &mut [u8], location: u64) -> Result<()> {
        let file = self.file_handle()?;
        if matches!(file.file, ReadFile::Local { .. }) {
            // Fault in output pages before timing the filesystem request.
            for byte in buffer.iter_mut().step_by(4096) {
                *byte = 0;
            }
        }
        let started = std::time::Instant::now();
        file.read_exact_at(&self.path, buffer, location)?;
        if !matches!(file.file, ReadFile::Memory(_)) && !crate::file_system::is_remote_file(&self.path) {
            let seconds = started.elapsed().as_secs_f64();
            lock(&self.throughput).record(buffer.len(), seconds);
        }
        Ok(())
    }

    /// Fixed latency in seconds and throughput in bytes per second for
    /// physical requests on this handle, once both can be estimated.
    pub fn read_throughput(&self) -> Option<(f64, f64)> {
        // Remote providers measure their actual requests, excluding cache hits
        // and distinguishing time to first byte from data transfer.
        let open = lock(&self.file).clone();
        if let Some(file) = open
            && let ReadFile::Registered(handle) = &file.file
            && let Some(estimate) = handle.network_throughput()
        {
            return Some(estimate);
        }
        lock(&self.throughput).estimate()
    }

    /// The `nr_bytes` bytes at `location`, from the cache or the file (`Read`).
    pub fn read(&self, nr_bytes: u64, location: u64) -> Result<CachedRead> {
        self.read_internal(nr_bytes, location, None)
    }

    /// [`Self::read`] by a caller that has the file's bytes at `location` already
    /// (`source`, at least `nr_bytes` long): a range the cache lacks is filled from
    /// them instead of the file.
    pub fn read_from(&self, nr_bytes: u64, location: u64, source: &[u8]) -> Result<CachedRead> {
        self.read_internal(nr_bytes, location, Some(source))
    }

    /// Whether reads go through the cache: it is on, and its data of the file is fresh or
    /// can be told from that of another version (`ReadsAreCached`).
    pub fn caches_reads(&self) -> Result<bool> {
        if !self.cache_enabled() {
            return Ok(false);
        }
        let Some(cached_file) = self.ensure_cached_file_current()? else {
            return Ok(false);
        };
        let has_validators =
            self.validate() && lock(&self.file).as_ref().is_some_and(|file| file.version.has_validators());
        let state = cached_file.read();
        Ok(if self.validate() && state.validation.freshness.is_none() {
            has_validators
        } else {
            !state.validation.is_expired()
        })
    }

    /// Applies to the cache what the responses to a read said: how long their data may be
    /// used, and that the file is still the cached version (`ReconcileCacheAfterRead`).
    fn reconcile_cache(&self, cached_file: &CachedFile) {
        let Some(open) = lock(&self.file).clone() else {
            return;
        };
        // A file without a server has said all it can when it was opened.
        if !matches!(open.file, ReadFile::Registered(_)) {
            return;
        }
        let current = open.validation();
        let mut state = cached_file.write();
        if state.validation.is_valid_for(self.validate(), &current) {
            state.validation.freshness = Freshness::stricter(state.validation.freshness, current.freshness);
        } else {
            // Readers keep the blocks they have pinned; the next reads fetch new ones.
            state.validation = current;
            state.drop_blocks();
        }
    }

    fn read_internal(&self, nr_bytes: u64, location: u64, source: Option<&[u8]>) -> Result<CachedRead> {
        let len = usize::try_from(nr_bytes).map_err(|_| Error::internal("read larger than memory"))?;
        if nr_bytes == 0 {
            return Ok(CachedRead { data: ReadData::Owned(Vec::new()), offset: 0, len });
        }
        let Some(cache) = &self.cache else {
            let mut bytes = vec![0; len];
            self.fill(&mut bytes, location, source)?;
            return Ok(CachedRead { data: ReadData::Owned(bytes), offset: 0, len });
        };
        let manager = cache.buffer_manager();
        if !self.caches_reads()? {
            // Charge uncached reads too, and release the memory immediately
            // when the last reader drops its pin.
            let pin = manager.allocate(MemoryTag::ExternalFileCache, len, true)?;
            pin.block().set_destroy_buffer_upon(DestroyBufferUpon::Unpin);
            // SAFETY: this unpublished buffer is held by just this pin.
            let target = unsafe { &mut pin.as_mut_slice()[..len] };
            if source.is_some() {
                self.fill(target, location, source)?;
            } else {
                self.read_uncached(cache, target, location)?;
            }
            return Ok(CachedRead::pinned(pin, 0, len));
        }
        let mut blocks = self.pin_blocks(cache, nr_bytes, location, source)?;
        if blocks.len() == 1 {
            let (block, pin) = blocks.remove(0);
            let offset = (location - block.location) as usize;
            return Ok(CachedRead::pinned(pin, offset, len));
        }
        // Parquet decoders need contiguous bytes. Keep the underlying blocks
        // pinned for the lifetime of this read, as in FileBufferHandleGroup.
        let merged = manager.allocate(MemoryTag::Allocator, len, true)?;
        merged.block().set_destroy_buffer_upon(DestroyBufferUpon::Unpin);
        // SAFETY: merged is newly allocated and immutable after this copy.
        copy_blocks(&blocks, unsafe { &mut merged.as_mut_slice()[..len] }, location);
        let pins = blocks.into_iter().map(|(_, pin)| pin).collect();
        Ok(CachedRead { data: ReadData::Combined { merged, _pins: pins }, offset: 0, len })
    }

    /// Fills `buffer` from `location` on, through the cache if it keeps the file.
    pub fn read_into(&self, buffer: &mut [u8], location: u64) -> Result<()> {
        if buffer.is_empty() {
            return Ok(());
        }
        match &self.cache {
            Some(cache) if self.caches_reads()? => {
                let blocks = self.pin_blocks(cache, buffer.len() as u64, location, None)?;
                copy_blocks(&blocks, buffer, location);
                Ok(())
            }
            Some(cache) => self.read_uncached(cache, buffer, location),
            None => self.read_direct(buffer, location),
        }
    }

    /// The blocks of the cache that cover a range, in order and in memory.
    fn pin_blocks(
        &self,
        cache: &ExternalFileCache,
        nr_bytes: u64,
        location: u64,
        source: Option<&[u8]>,
    ) -> Result<Vec<(Arc<CachedFileRange>, BufferHandle)>> {
        let end = location
            .checked_add(nr_bytes)
            .ok_or_else(|| io_error("Read offset exceeds file size"))?;
        let file = self
            .ensure_cached_file_current()?
            .ok_or_else(|| Error::internal("missing cached file"))?;
        let size = self.file_size()?;
        if end > size {
            return Err(io_error(roastedduck_common::byte_format!(
                "Could not read {nr_bytes} bytes from file \"{}\" at location {location}",
                self.path
            )));
        }
        let (alignment, max) = cache.block_sizes(&self.path, self.reader_sized);
        let (begin, limit) = if size <= max {
            (0, size)
        } else {
            (
                location - location % alignment,
                end.div_ceil(alignment).saturating_mul(alignment).min(size),
            )
        };
        let blocks = cache.acquire_blocks(&file, begin, limit, max);
        let missing = blocks.iter().filter(|block| !block.is_loaded()).count();
        let pins = if source.is_some() || missing < 2 {
            blocks
                .iter()
                .map(|block| self.pin_block(cache, block, location, source))
                .collect::<Result<Vec<_>>>()?
        } else {
            self.fetch_parallel(cache, missing, blocks.iter().collect(), |block| {
                self.pin_block(cache, block, location, None)
            })?
        };
        self.reconcile_cache(&file);
        Ok(blocks.into_iter().zip(pins).collect())
    }

    /// The pinned block, read from the file unless the cache still holds it.
    fn pin_block(
        &self,
        cache: &ExternalFileCache,
        block: &CachedFileRange,
        location: u64,
        source: Option<&[u8]>,
    ) -> Result<BufferHandle> {
        let manager = cache.buffer_manager();
        let mut slot = lock(&block.block);
        if let Some(handle) = slot.as_ref()
            && let Some(pin) = manager.try_pin(handle)?
        {
            return Ok(pin);
        }
        let bytes = usize::try_from(block.nr_bytes).map_err(|_| Error::internal("cache block too large"))?;
        // DuckDB's external cache blocks include the eight-byte storage
        // header before alignment. Rust temporary buffers have no header.
        let allocation = bytes
            .checked_add(8)
            .ok_or_else(|| Error::internal("cache block too large"))?;
        let pin = manager.allocate(
            MemoryTag::ExternalFileCache,
            allocation,
            !cache.can_spill(&self.path, block.nr_bytes),
        )?;
        let supplied = source.and_then(|input| {
            let offset = usize::try_from(block.location.checked_sub(location)?).ok()?;
            input.get(offset..offset.checked_add(bytes)?)
        });
        // SAFETY: this is a fresh allocation and no other reader can
        // see its block handle until this fill succeeds.
        self.fill(
            unsafe { &mut pin.as_mut_slice()[..bytes] },
            block.location,
            supplied,
        )?;
        let reuse_prohibited = lock(&self.file)
            .as_ref()
            .is_some_and(|file| file.freshness() == Some(Freshness::Never));
        if !reuse_prohibited {
            *slot = Some(Arc::clone(pin.block()));
        }
        Ok(pin)
    }

    /// Runs `fetch` on every item, of which `requests` need the file, with helper threads
    /// if the file is remote (DuckDB's `FetchBlockTask`s on the asynchronous scheduler).
    /// The results are in the order of `items`.
    fn fetch_parallel<I: Send, T: Send>(
        &self,
        cache: &ExternalFileCache,
        requests: usize,
        items: Vec<I>,
        fetch: impl Fn(I) -> Result<T> + Sync,
    ) -> Result<Vec<T>> {
        let client = crate::file_system::opener();
        let permits = if crate::file_system::is_remote_file(&self.path) {
            let limit = client
                .as_ref()
                .and_then(|client| client.settings()?.current_setting("async_threads").ok()?.as_i64())
                .map_or(0, |threads| usize::try_from(threads).unwrap_or(0));
            cache.fetch_permits(requests.saturating_sub(1), limit)
        } else {
            Vec::new()
        };
        let count = items.len();
        let queue = Mutex::new(items.into_iter().enumerate());
        let failed = AtomicBool::new(false);
        let work = || -> Result<Vec<(usize, T)>> {
            let mut done = Vec::new();
            while !failed.load(Ordering::Relaxed) {
                let Some((index, item)) = lock(&queue).next() else {
                    break;
                };
                let result = client
                    .as_ref()
                    .map_or(Ok(()), |client| client.interrupt_check())
                    .and_then(|()| fetch(item));
                match result {
                    Ok(result) => done.push((index, result)),
                    Err(error) => {
                        failed.store(true, Ordering::Relaxed);
                        return Err(error);
                    }
                }
            }
            Ok(done)
        };
        let metrics = roastedduck_common::profiling::active_metrics();
        let mut results = std::thread::scope(|scope| {
            let helpers: Vec<_> = permits
                .into_iter()
                .filter_map(|permit| {
                    let (work, client, metrics) = (&work, client.clone(), metrics.as_ref());
                    std::thread::Builder::new()
                        .name("file-fetch".into())
                        .spawn_scoped(scope, move || {
                            let _permit = permit;
                            let _opener = client.map(crate::file_system::activate_opener);
                            let _metrics = roastedduck_common::profiling::activate(metrics);
                            work()
                        })
                        .ok()
                })
                .collect();
            let mut results = work();
            for helper in helpers {
                let helped = helper
                    .join()
                    .unwrap_or_else(|_| Err(Error::internal("A file read panicked")));
                results = results.and_then(|mut results| {
                    results.append(&mut helped?);
                    Ok(results)
                });
            }
            results
        })?;
        if results.len() != count {
            return Err(Error::internal("A file read is missing a part"));
        }
        results.sort_unstable_by_key(|(index, _)| *index);
        Ok(results.into_iter().map(|(_, result)| result).collect())
    }

    /// Reads a range the cache does not keep (`ReadUncached`): in the parts a cached read
    /// is split into, so the requests are the same with and without the cache.
    fn read_uncached(&self, cache: &ExternalFileCache, buffer: &mut [u8], location: u64) -> Result<()> {
        let (_, max) = cache.block_sizes(&self.path, self.reader_sized);
        let max = usize::try_from(max).unwrap_or(usize::MAX);
        // A handle opened with a read buffer serves one read at a time.
        if buffer.len() <= max || !self.direct_io || !crate::file_system::is_remote_file(&self.path) {
            return self.read_direct(buffer, location);
        }
        let parts: Vec<_> = buffer.chunks_mut(max).enumerate().collect();
        self.fetch_parallel(cache, parts.len(), parts, |(index, part)| {
            self.read_direct(part, location + (index * max) as u64)
        })?;
        Ok(())
    }

    fn fill(&self, buffer: &mut [u8], location: u64, source: Option<&[u8]>) -> Result<()> {
        if let Some(source) = source.and_then(|bytes| bytes.get(..buffer.len())) {
            buffer.copy_from_slice(source);
            Ok(())
        } else {
            self.read_direct(buffer, location)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roastedduck_buffer::{BufferManager, BufferManagerConfig};

    /// A file of `len` bytes whose byte `i` is `i % 251`, unique to the test.
    fn test_file(name: &str, len: usize) -> String {
        let path = std::env::temp_dir().join(format!("roastedduck-efc-{name}-{}", std::process::id()));
        let bytes: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, bytes).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn cache() -> Arc<ExternalFileCache> {
        let buffer_manager = BufferManager::new(BufferManagerConfig::default()).unwrap();
        let cache = Arc::new(ExternalFileCache::new(buffer_manager, true));
        cache.set_cache_local_files(true);
        cache
    }

    #[test]
    fn throughput_needs_different_sizes_and_positive_costs() {
        let mut model = ReadThroughput::default();
        model.record(4096, 0.003);
        model.record(4096, 0.003);
        assert!(model.estimate().is_none());
        model.record(8192, 0.005);
        let (latency, bytes_per_second) = model.estimate().unwrap();
        assert!((latency - 0.001).abs() < 1e-9);
        assert!((bytes_per_second - 2_048_000.0).abs() < 1e-5);
        let mut negative = ReadThroughput::default();
        negative.record(4096, 0.03);
        negative.record(8192, 0.01);
        assert!(negative.estimate().is_none());
    }

    #[test]
    fn local_files_require_opt_in_and_fresh_metadata_when_uncached() -> Result<()> {
        let cache = Arc::new(ExternalFileCache::new(
            BufferManager::new(BufferManagerConfig::default())?,
            true,
        ));
        let path = test_file("local-opt-in", 4096);
        assert!(cache.should_cache_file(b"https://example.org/data.parquet"));
        let file = CachingFileHandle::open(Some(cache.clone()), &path, CacheValidationMode::NoValidation)?;
        assert!(file.validate());
        assert!(!file.caches_reads().unwrap());
        assert_eq!(file.read(32, 17)?.bytes()[0], 17);
        assert!(cache.cached_file_information().is_empty());
        cache.set_cache_local_files(true);
        assert!(file.caches_reads().unwrap());
        assert_eq!(file.read(32, 17)?.bytes()[0], 17);
        assert_eq!(cache.cached_file_information().len(), 1);
        cache.set_cache_local_files(false);
        std::fs::write(&path, [5u8; 128]).unwrap();
        let reopened = CachingFileHandle::open(Some(cache), &path, CacheValidationMode::NoValidation)?;
        assert_eq!(reopened.file_size()?, 128);
        assert_eq!(reopened.read(32, 17)?.bytes(), &[5u8; 32]);
        std::fs::remove_file(path).unwrap();
        Ok(())
    }

    fn open(
        cache: &Arc<ExternalFileCache>,
        path: impl AsRef<[u8]>,
        mode: CacheValidationMode,
    ) -> CachingFileHandle {
        CachingFileHandle::open(Some(Arc::clone(cache)), path, mode).unwrap()
    }

    fn ranges(cache: &ExternalFileCache) -> Vec<(u64, u64)> {
        let mut ranges: Vec<(u64, u64)> = cache
            .cached_file_information()
            .into_iter()
            .map(|range| (range.location, range.nr_bytes))
            .collect();
        ranges.sort_unstable();
        ranges
    }

    fn expected(location: u64, len: u64) -> Vec<u8> {
        (location..location + len).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn overlapping_reads_share_blocks_and_preserve_existing_sizes() {
        let path = test_file("blocks", 100_000);
        let cache = cache();
        let handle = open(&cache, &path, CacheValidationMode::ValidateAll);
        assert_eq!(handle.read(1000, 0).unwrap().bytes(), expected(0, 1000));
        assert_eq!(handle.read(1000, 50_000).unwrap().bytes(), expected(50_000, 1000));
        assert_eq!(ranges(&cache), vec![(0, 16_384), (49_152, 16_384)]);
        let inside = handle.read(100, 200).unwrap();
        cache.set_max_block_size(false, 4096);
        assert_eq!(handle.read(60_000, 0).unwrap().bytes(), expected(0, 60_000));
        let blocks = ranges(&cache);
        assert_eq!(blocks.len(), 10);
        assert_eq!(blocks[0], (0, 16_384));
        assert_eq!(blocks[9], (49_152, 16_384));
        for pair in blocks.windows(2) {
            assert_eq!(pair[0].0 + pair[0].1, pair[1].0);
        }
        assert_eq!(inside.bytes(), expected(200, 100));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn exact_requests_absorb_a_small_block_only_when_saving_a_read() {
        let path = test_file("gap", 100_000);
        let cache = cache();
        let handle = open(&cache, &path, CacheValidationMode::ValidateAll).with_reader_sizing();
        handle.read(100, 1000).unwrap();
        assert_eq!(handle.read(500, 0).unwrap().bytes(), expected(0, 500));
        assert_eq!(ranges(&cache), vec![(0, 500), (1000, 100)]);
        assert_eq!(handle.read(4000, 0).unwrap().bytes(), expected(0, 4000));
        assert_eq!(ranges(&cache), vec![(0, 500), (500, 3500)]);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn changed_files_are_read_again_unless_validation_is_off() {
        let path = test_file("validate", 4096);
        let cache = cache();
        let first = open(&cache, &path, CacheValidationMode::ValidateAll);
        assert_eq!(first.read(16, 0).unwrap().bytes(), expected(0, 16));
        // Rewritten with other bytes and another size: a new version.
        std::fs::write(&path, vec![7u8; 2048]).unwrap();
        let stale = open(&cache, &path, CacheValidationMode::NoValidation);
        assert_eq!(stale.file_size().unwrap(), 4096);
        assert_eq!(stale.read(16, 0).unwrap().bytes(), expected(0, 16));
        let fresh = open(&cache, &path, CacheValidationMode::ValidateAll);
        assert_eq!(fresh.file_size().unwrap(), 2048);
        assert_eq!(fresh.read(16, 0).unwrap().bytes(), vec![7u8; 16]);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn concurrent_overlapping_block_reads_keep_their_bytes() {
        let path = test_file("concurrent", 131_072);
        let cache = cache();
        cache.set_max_block_size(false, 4096);
        let handle = open(&cache, &path, CacheValidationMode::ValidateAll);
        std::thread::scope(|scope| {
            for task in 0..4 {
                let handle = &handle;
                scope.spawn(move || {
                    for i in 0..16 {
                        let start = (task * 179 + i * 997) % 16_384;
                        let read = handle.read(32_768, start).unwrap();
                        assert_eq!(read.bytes(), expected(start, 32_768));
                    }
                });
            }
        });
        let blocks = ranges(&cache);
        assert!(blocks.len() >= 8);
        assert!(blocks.windows(2).all(|pair| pair[0].0 + pair[0].1 <= pair[1].0));
        assert!(blocks.iter().all(|&(_, size)| size <= 4096));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_disabled_cache_keeps_nothing() {
        let path = test_file("disabled", 4096);
        let cache = cache();
        let handle = open(&cache, &path, CacheValidationMode::ValidateAll);
        handle.read(100, 0).unwrap();
        assert_eq!(cache.cached_file_count(), 1);
        cache.set_enabled(false);
        assert_eq!(cache.cached_file_count(), 0);
        assert!(!handle.caches_reads().unwrap());
        assert_eq!(handle.read(100, 100).unwrap().bytes(), expected(100, 100));
        assert_eq!(ranges(&cache), Vec::new());
        cache.set_enabled(true);
        assert_eq!(handle.read(100, 100).unwrap().bytes(), expected(100, 100));
        assert_eq!(ranges(&cache), vec![(0, 4096)]);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn version_validation_rules() {
        // Version tags decide when either side has one.
        assert!(ExternalFileCache::is_valid(true, "a", 0, "a", 1));
        assert!(!ExternalFileCache::is_valid(true, "a", 0, "b", 0));
        // Without, the modification time must match and be more than 10 seconds old.
        assert!(!ExternalFileCache::is_valid(true, "", 1, "", 2));
        assert!(ExternalFileCache::is_valid(true, "", 1, "", 1));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| {
                i64::try_from(elapsed.as_micros()).unwrap_or(i64::MAX)
            });
        assert!(!ExternalFileCache::is_valid(true, "", now, "", now));
        assert!(ExternalFileCache::is_valid(false, "a", 0, "b", 1));
    }
}
