//! The external file cache (DuckDB's `ExternalFileCache`, `external_file_cache.cpp` and
//! `external_file_cache_util.cpp`): ranges of files read through a
//! [`CachingFileHandle`](crate::caching_file_system::CachingFileHandle), kept in
//! buffer-managed memory (`EXTERNAL_FILE_CACHE`) that counts against the memory limit and
//! is evicted under pressure, like table blocks.
//!
//! DuckDB keeps a `CachedFile` per path in the database's object cache; here the cache
//! owns its map of files, which is what the object cache entries amount to.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use roastedduck_buffer::{BlockHandle, BlockState, BufferManager, DestroyBufferUpon, MemoryReservation, MemoryTag};

/// Which cached files are checked against the file before use (DuckDB's
/// `CacheValidationMode`, the `validate_external_file_cache` setting).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CacheValidationMode {
    /// Every file is checked (`VALIDATE_ALL`).
    #[default]
    ValidateAll,
    /// Only remote files are checked (`VALIDATE_REMOTE`).
    ValidateRemote,
    /// Cached data is used as is (`NO_VALIDATION`).
    NoValidation,
}

impl CacheValidationMode {
    /// The mode named `text` (case-insensitive; the setting rejects other names).
    pub fn parse(text: &str) -> Self {
        if text.eq_ignore_ascii_case("VALIDATE_REMOTE") {
            Self::ValidateRemote
        } else if text.eq_ignore_ascii_case("NO_VALIDATION") {
            Self::NoValidation
        } else {
            Self::ValidateAll
        }
    }

    /// The `validate_external_file_cache` setting of the connection `client`
    /// (`ExternalFileCacheUtil::GetCacheValidationMode`).
    pub fn of_client(client: Option<&crate::FunctionClient>) -> Self {
        client
            .and_then(crate::FunctionClient::settings)
            .and_then(|settings| settings.current_setting("validate_external_file_cache").ok())
            .and_then(|value| value.to_varchar().ok())
            .map_or(Self::ValidateAll, |text| Self::parse(&text))
    }

    /// Whether cached data of `path` is checked against the file (`ShouldValidate`).
    pub fn should_validate(self, path: impl AsRef<[u8]>) -> bool {
        let path = path.as_ref();
        match self {
            Self::ValidateAll => true,
            Self::ValidateRemote => crate::file_system::is_remote_file(path),
            Self::NoValidation => false,
        }
    }
}

/// One non-overlapping file block. Readers of the same missing block
/// synchronize here, without holding the file map lock during IO.
#[derive(Debug)]
pub struct CachedFileRange {
    pub(crate) block: Mutex<Option<Arc<BlockHandle>>>,
    pub(crate) nr_bytes: u64,
    pub(crate) location: u64,
}

impl CachedFileRange {
    /// Do not wait for a fill while holding the map lock. In-flight
    /// blocks cannot be reused as gaps or reported as loaded.
    fn state(&self) -> Option<(bool, bool)> {
        let guard = self.block.try_lock().ok()?;
        let handle = guard.as_ref()?;
        let loaded = handle.state() == BlockState::Loaded;
        let spilled = !loaded && handle.destroy_buffer_upon() == DestroyBufferUpon::Block;
        Some((loaded, spilled))
    }

    pub(crate) fn end(&self) -> u64 {
        self.location + self.nr_bytes
    }
}

/// What the cache knows about a file (the members of `CachedFile` its lock guards).
#[derive(Debug, Default)]
pub(crate) struct CachedFileState {
    metadata: Option<MemoryReservation>,
    /// The cached blocks, ordered by offset and never overlapping.
    pub(crate) ranges: BTreeMap<u64, Arc<CachedFileRange>>,
    pub(crate) file_size: u64,
    /// The modification time in microseconds since the epoch.
    pub(crate) last_modified: i64,
    pub(crate) version_tag: String,
    pub(crate) can_seek: bool,
    pub(crate) on_disk_file: bool,
}

impl CachedFileState {
    pub(crate) fn drop_blocks(&mut self) {
        self.ranges.clear();
        self.metadata = None;
    }
}

/// The cached ranges of one file (`CachedFile`).
#[derive(Debug)]
pub struct CachedFile {
    pub path: roastedduck_common::ByteString,
    /// The cache's generation when the file was created: a file of an older generation
    /// is replaced (the cache was disabled and enabled since).
    pub generation: u64,
    state: RwLock<CachedFileState>,
}

impl CachedFile {
    fn new(path: &[u8], generation: u64) -> Self {
        Self {
            path: path.into(),
            generation,
            state: RwLock::new(CachedFileState::default()),
        }
    }

    /// The state for reading (`lock.GetSharedLock()`).
    pub(crate) fn read(&self) -> RwLockReadGuard<'_, CachedFileState> {
        self.state.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// The state for writing (`lock.GetExclusiveLock()`).
    pub(crate) fn write(&self) -> RwLockWriteGuard<'_, CachedFileState> {
        self.state.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the cached data is that of the file whose version tag and modification
    /// time are given (`CachedFile::IsValid`).
    pub(crate) fn is_valid(
        state: &CachedFileState,
        validate: bool,
        current_version_tag: &str,
        current_last_modified: i64,
    ) -> bool {
        ExternalFileCache::is_valid(
            validate,
            &state.version_tag,
            state.last_modified,
            current_version_tag,
            current_last_modified,
        )
    }
}

/// One cached range as `duckdb_external_file_cache()` lists it (`CachedFileInformation`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedFileInformation {
    pub path: roastedduck_common::ByteString,
    pub nr_bytes: u64,
    pub location: u64,
    /// Whether the range is in memory (not evicted).
    pub loaded: bool,
    pub spilled: bool,
}

/// The database's external file cache (`ExternalFileCache`).
#[derive(Debug)]
pub struct ExternalFileCache {
    buffer_manager: BufferManager,
    /// `enable_external_file_cache`.
    enable: AtomicBool,
    cache_local_files: AtomicBool,
    local_max: AtomicU64,
    remote_max: AtomicU64,
    remote_min: AtomicU64,
    sizing: AtomicU8,
    spill: AtomicBool,
    /// Incremented whenever the cache is enabled or disabled.
    generation: AtomicU64,
    /// The cached files by path (the object cache entries of DuckDB's cache).
    files: Mutex<HashMap<roastedduck_common::ByteString, Arc<CachedFile>>>,
}

impl ExternalFileCache {
    /// A cache allocating from `buffer_manager`, enabled or not.
    pub fn new(buffer_manager: BufferManager, enable: bool) -> Self {
        Self {
            buffer_manager,
            enable: AtomicBool::new(enable),
            cache_local_files: AtomicBool::new(false),
            local_max: AtomicU64::new(16 << 10),
            remote_max: AtomicU64::new(2 << 20),
            remote_min: AtomicU64::new(4096),
            sizing: AtomicU8::new(0),
            spill: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            files: Mutex::default(),
        }
    }

    fn files(&self) -> MutexGuard<'_, HashMap<roastedduck_common::ByteString, Arc<CachedFile>>> {
        self.files.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `IsEnabled`.
    pub fn is_enabled(&self) -> bool {
        self.enable.load(Ordering::Acquire)
    }

    /// `ExternalFileCache::ShouldCacheFile`. The OS normally caches local
    /// files. The database cache can opt in independently of remote IO.
    pub fn should_cache_file(&self, path: &[u8]) -> bool {
        self.cache_local_files.load(Ordering::Acquire) || crate::file_system::is_remote_file(path)
    }

    pub fn set_cache_local_files(&self, enable: bool) {
        self.cache_local_files.store(enable, Ordering::Release);
    }

    /// The maximum is applied to future misses. Existing blocks remain
    /// valid when the settings change.
    pub fn set_max_block_size(&self, remote: bool, size: u64) {
        let setting = if remote { &self.remote_max } else { &self.local_max };
        setting.store(size.max(1), Ordering::Release);
    }

    pub fn set_remote_min_block_size(&self, size: u64) {
        self.remote_min.store(size.max(1), Ordering::Release);
    }

    pub fn set_request_sizing(&self, mode: &str) {
        let setting = if mode.eq_ignore_ascii_case("GRID") {
            1
        } else if mode.eq_ignore_ascii_case("EXACT") {
            2
        } else {
            0
        };
        self.sizing.store(setting, Ordering::Release);
    }

    pub fn set_spill(&self, enabled: bool) {
        self.spill.store(enabled, Ordering::Release);
    }

    pub(crate) fn can_spill(&self, path: &[u8], size: u64) -> bool {
        self.spill.load(Ordering::Acquire)
            && crate::file_system::is_remote_file(path)
            && self.buffer_manager.has_temporary_directory()
            && size >= self.buffer_manager.block_alloc_size() as u64
    }

    /// Return the alignment and maximum block size. Readers such as
    /// Parquet already plan ranges and request exact sizing by default.
    pub(crate) fn block_sizes(&self, path: &[u8], reader_sized: bool) -> (u64, u64) {
        let remote = crate::file_system::is_remote_file(path);
        let max = if remote { &self.remote_max } else { &self.local_max }.load(Ordering::Acquire);
        let exact = match self.sizing.load(Ordering::Acquire) {
            1 => false,
            2 => true,
            _ => reader_sized,
        };
        let alignment = if !exact {
            max
        } else if remote {
            self.remote_min.load(Ordering::Acquire).min(max)
        } else {
            1
        };
        (alignment, max)
    }

    /// Reserve just the missing subranges. A small cached block between
    /// two gaps is absorbed only when that saves a physical request.
    pub(crate) fn acquire_blocks(
        &self,
        file: &CachedFile,
        start: u64,
        end: u64,
        max: u64,
    ) -> Vec<Arc<CachedFileRange>> {
        let mut state = file.write();
        let mut result = Vec::new();
        let mut position = start;
        while position < end {
            if let Some((&offset, block)) = state.ranges.range(..=position).next_back()
                && block.end() > position
            {
                if Arc::strong_count(block) == 1 && block.state() == Some((false, false)) {
                    state.ranges.remove(&offset);
                    continue;
                }
                position = block.end();
                result.push(Arc::clone(block));
                continue;
            }
            let mut gap_end = end;
            loop {
                let mut ahead = state.ranges.range(position..end);
                let Some((&offset, block)) = ahead.next() else { break };
                gap_end = offset;
                if block.nr_bytes >= max / 8 || block.state() != Some((true, false)) {
                    break;
                }
                let following = ahead.next().map_or(end, |(&next, _)| next);
                if block.end() >= following
                    || (following - position).div_ceil(max)
                        >= (offset - position).div_ceil(max) + (following - block.end()).div_ceil(max)
                {
                    break;
                }
                state.ranges.remove(&offset);
                gap_end = following;
            }
            while position < gap_end {
                let len = max.min(gap_end - position);
                let block = Arc::new(CachedFileRange { block: Mutex::new(None), location: position, nr_bytes: len });
                state.ranges.insert(position, Arc::clone(&block));
                result.push(block);
                position += len;
            }
        }
        // Include the cached descriptor, buffer handle and ordered map entry,
        // including while the block is being filled.
        let per_block = size_of::<CachedFileRange>()
            + BlockHandle::metadata_size()
            + size_of::<(u64, Arc<CachedFileRange>)>();
        let bytes = state.ranges.len().saturating_mul(per_block) as u64;
        state
            .metadata
            .get_or_insert_with(|| self.buffer_manager.track_memory(MemoryTag::ObjectCache))
            .resize(bytes);
        result
    }

    /// `SetEnabled`: disabling drops every cached file.
    pub fn set_enabled(&self, enable: bool) {
        let dropped = {
            let mut files = self.files();
            if self.enable.load(Ordering::Acquire) == enable {
                return;
            }
            self.enable.store(enable, Ordering::Release);
            self.generation.fetch_add(1, Ordering::AcqRel);
            if enable {
                HashMap::new()
            } else {
                std::mem::take(&mut *files)
            }
        };
        drop(dropped);
    }

    /// `GetGeneration`.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// The buffer manager the cached ranges live in.
    pub fn buffer_manager(&self) -> &BufferManager {
        &self.buffer_manager
    }

    /// `GetCachedFileInformation`: every cached range, file by file, by location.
    pub fn cached_file_information(&self) -> Vec<CachedFileInformation> {
        let files: Vec<Arc<CachedFile>> = self.files().values().cloned().collect();
        let mut result = Vec::new();
        for file in files {
            let state = file.read();
            for range in state.ranges.values() {
                let Some((loaded, spilled)) = range.state() else { continue };
                result.push(CachedFileInformation {
                    path: file.path.clone(),
                    nr_bytes: range.nr_bytes,
                    location: range.location,
                    loaded,
                    spilled,
                });
            }
        }
        result
    }

    /// `GetCachedFileCount`.
    pub fn cached_file_count(&self) -> usize {
        self.files().len()
    }

    /// The shared cached file of `path`, created if needed; a file of its own that no
    /// one else sees while the cache is disabled (`GetOrCreateCachedFile`).
    pub fn get_or_create_cached_file(&self, path: impl AsRef<[u8]>) -> Arc<CachedFile> {
        let path = path.as_ref();
        let mut files = self.files();
        let generation = self.generation();
        if !self.is_enabled() {
            return Arc::new(CachedFile::new(path, generation));
        }
        if let Some(file) = files.get(path)
            && file.generation == generation
        {
            return Arc::clone(file);
        }
        let file = Arc::new(CachedFile::new(path, generation));
        files.insert(path.into(), Arc::clone(&file));
        file
    }

    /// Whether data cached with `cached_version_tag` / `cached_last_modified` is that of
    /// the file as it is now (`ExternalFileCache::IsValid`): by version tag where the
    /// file system has one, else by modification time, which must also be more than 10
    /// seconds in the past (file systems with a coarse clock may not show a quick change).
    pub fn is_valid(
        validate: bool,
        cached_version_tag: &str,
        cached_last_modified: i64,
        current_version_tag: &str,
        current_last_modified: i64,
    ) -> bool {
        const LAST_MODIFIED_THRESHOLD: i64 = 10 * 1000 * 1000;
        if !validate {
            return true;
        }
        if !current_version_tag.is_empty() || !cached_version_tag.is_empty() {
            return cached_version_tag == current_version_tag;
        }
        if cached_last_modified != current_last_modified {
            return false;
        }
        let access_time = now_micros();
        if access_time < current_last_modified {
            return false;
        }
        access_time - current_last_modified > LAST_MODIFIED_THRESHOLD
    }
}

/// `Timestamp::GetCurrentTimestamp` in microseconds since the epoch.
fn now_micros() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_micros()).unwrap_or(i64::MAX)
        })
}
