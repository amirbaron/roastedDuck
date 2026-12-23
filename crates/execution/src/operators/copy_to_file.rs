//! `COPY ... TO` (DuckDB 2.0.1's `PhysicalCopyToFile` and `PhysicalBatchCopyToFile`): the
//! operator cuts its input into batches (row groups) of `ROW_GROUP_SIZE` rows and
//! `ROW_GROUP_SIZE_BYTES` bytes, has the format prepare and write each, and writes one file, a
//! file per size or batch count (`FILE_SIZE_BYTES`, `ROW_GROUPS_PER_FILE`), per thread, or per
//! partition and sorted run (`PARTITION_BY`, `ORDER_BY`; `copy_partitioned.rs`). It returns the
//! number of rows, the files, or their statistics, and with `RETURN_COLUMN_TYPES` the columns.

mod lifecycle;

use lifecycle::{Finishing, Lifecycle, Pending};

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use super::batch_memory_manager::BatchMemoryManager;
use super::copy_batch::{BatchAnalyzer, CopyBatchSlicer};
use super::copy_partitioned::{PartitionedCopy, PartitionedLocal};
use roastedduck_buffer::{BufferManager, MemoryTag};
use roastedduck_common::{ByteString, Error, ErrorKind, Result};
use roastedduck_function::copy::{CopyBatch, CopyFunctionFileStatistics, CopyGlobalState, PreparedBatch};
use roastedduck_function::file_system::native_path;
use roastedduck_function::{CopyFunction, FunctionData};
use roastedduck_planner::operator::{CopyFunctionReturnType, CopyOverwriteMode, FilenamePattern};
use roastedduck_row::{ColumnDataAppendState, ColumnDataCollection};
use roastedduck_types::{DataChunk, LogicalType, Value, Vector};

use crate::operator::{
    ErasedSink, ErasedSource, OperatorPartitionInfo, PartitionInfo, PhysicalOperator, PhysicalRef, SinkState,
};
use crate::{ExecutionContext, Sink, SinkFinalize, SinkResult, Source, SourceResult};

pub(super) fn io_error(message: impl Into<ByteString>) -> Error {
    Error::new_bytes(ErrorKind::Io, message.into())
}

/// A term of `ORDER_BY`: an expression over the query's columns and its direction.
#[derive(Clone, Debug)]
pub struct CopyOrderColumn {
    pub expression: roastedduck_planner::Expression,
    pub descending: bool,
    pub nulls_first: bool,
}

/// The settings of a `COPY ... TO` (the fields of DuckDB's `PhysicalCopyToFile`).
#[derive(Clone, Debug)]
#[allow(clippy::struct_excessive_bools)]
pub struct CopyToFileOptions {
    pub file_path: ByteString,
    pub use_tmp_file: bool,
    pub overwrite_mode: CopyOverwriteMode,
    pub filename_pattern: FilenamePattern,
    pub file_extension: String,
    pub per_thread_output: bool,
    pub file_size_bytes: Option<u64>,
    /// The rows of a batch (`ROW_GROUP_SIZE`, else the format's `desired_batch_size`).
    pub batch_size: Option<u64>,
    /// `ROW_GROUP_SIZE_BYTES`.
    pub batch_size_bytes: Option<u64>,
    /// `ROW_GROUPS_PER_FILE`.
    pub batches_per_file: Option<u64>,
    pub rotate: bool,
    pub partition_output: bool,
    pub partition_columns: Vec<usize>,
    pub order_columns: Vec<CopyOrderColumn>,
    /// `PARTITION_PATH`, over the partition columns in `PARTITION_BY` order.
    pub partition_path: Option<roastedduck_planner::Expression>,
    pub write_partition_columns: bool,
    pub write_empty_file: bool,
    pub hive_file_pattern: bool,
    pub return_type: CopyFunctionReturnType,
    pub query_names: Vec<ByteString>,
    pub query_types: Vec<LogicalType>,
    pub names: Vec<roastedduck_common::ByteString>,
    pub expected_types: Vec<LogicalType>,
    /// `partitioned_write_flush_threshold`.
    pub partitioned_write_flush_threshold: u64,
    /// `partitioned_write_max_open_files`.
    pub partitioned_write_max_open_files: u64,
}

impl CopyToFileOptions {
    /// `PhysicalCopyToFile::Rotate`.
    pub(super) fn rotates(&self) -> bool {
        self.file_size_bytes.is_some() || self.batches_per_file.is_some()
    }
}

/// Writes its input to files (DuckDB's `PhysicalCopyToFile`).
#[derive(Debug)]
pub struct PhysicalCopyToFile {
    types: Vec<LogicalType>,
    children: [PhysicalRef; 1],
    pub(super) function: CopyFunction,
    pub(super) bind_data: Arc<dyn FunctionData>,
    pub(super) options: CopyToFileOptions,
    /// Whether threads prepare batches written in batch order (DuckDB's
    /// `PhysicalBatchCopyToFile`).
    batch: bool,
    /// Whether several threads sink, order not kept (`PARALLEL_COPY_TO_FILE`).
    parallel: bool,
}

impl PhysicalCopyToFile {
    pub fn new(
        child: PhysicalRef,
        function: CopyFunction,
        bind_data: Arc<dyn FunctionData>,
        options: CopyToFileOptions,
    ) -> Self {
        Self {
            types: options.return_type.types(),
            children: [child],
            function,
            bind_data,
            options,
            batch: false,
            parallel: false,
        }
    }

    /// Several threads sink, each into batches of its own (`PARALLEL_COPY_TO_FILE`).
    #[must_use]
    pub fn with_parallel_writes(mut self) -> Self {
        self.parallel = true;
        self
    }

    /// Writes batches prepared by several threads, in batch order
    /// (`BATCH_COPY_TO_FILE`).
    #[must_use]
    pub fn with_batches(mut self) -> Self {
        self.batch = true;
        self
    }

    /// An ordered batch writer can consume a direct CTE stream using the
    /// row count negotiated by COPY and its format at bind time.
    pub(crate) fn preferred_batch_size(&self) -> Option<u64> {
        self.options.batch_size.filter(|&size| self.batch && size > 0)
    }

    /// `GetTrimmedPath`.
    pub(super) fn trimmed_path(&self) -> ByteString {
        let bytes = self.options.file_path.as_bytes();
        let end = bytes.iter().rposition(|byte| *byte != b'/').map_or(0, |i| i + 1);
        bytes[..end].into()
    }

    /// Whether the copy returns its files (`RETURN_FILES`, `RETURN_STATS`).
    fn returns_files(&self) -> bool {
        self.options.return_type.base() != CopyFunctionReturnType::ChangedRows
    }

    /// `CreateFileState`: a new numbered file in the output directory.
    fn create_file_state(&self, inner: &mut CopyInner) -> Result<OpenFile> {
        let offset = inner.last_file_offset;
        inner.last_file_offset += 1;
        let output_path = self.options.filename_pattern.create_filename(
            &self.options.file_path,
            &self.options.file_extension,
            offset,
        )?;
        self.open_file(inner, output_path, Value::default())
    }

    /// Opens the file `path` and records it (`PrepareFileStateLocked`, `AddFile`).
    pub(super) fn open_file(
        &self,
        inner: &mut CopyInner,
        path: ByteString,
        partition_keys: Value,
    ) -> Result<OpenFile> {
        inner.register_output(&path)?;
        let file = self
            .returns_files()
            .then(|| inner.add_file(path.clone(), partition_keys));
        let initialize = self
            .function
            .copy_to_initialize_global
            .clone()
            .ok_or_else(|| Error::internal("copy function without a writer"))?;
        let initialize_operator = self.function.copy_to_initialize_operator.clone();
        let bind = Arc::clone(&self.bind_data);
        let output_path = path.clone();
        let logger = inner.logger.clone();
        let state = Arc::new(inner.submit(move || {
            let writer = initialize(bind.as_ref(), &output_path)?;
            if let (Some(initialize_operator), Some(logger)) = (initialize_operator, logger) {
                initialize_operator(&writer, &logger);
            }
            Ok(Arc::new(writer))
        })?);
        if inner.prepare_state.is_none() {
            inner.prepare_state = Some(Arc::clone(&state));
        }
        Ok(OpenFile {
            state,
            file,
            path,
            num_batches: 0,
            write_lock: Arc::default(),
        })
    }

    /// `CopyToFunctionGlobalState::Initialize`: opens the single output file.
    fn initialize(&self, inner: &mut CopyInner) -> Result<()> {
        if inner.initialized {
            return Ok(());
        }
        let file = self.open_file(inner, self.options.file_path.clone(), Value::default())?;
        inner.global_state = Some(file);
        inner.initialized = true;
        Ok(())
    }

    /// Finalizes a file and collects its statistics for `RETURN_STATS`
    /// (`copy_to_get_written_statistics`).
    pub(super) fn finish_file(&self, inner: &mut CopyInner, file: &OpenFile) -> Result<()> {
        let state = Arc::clone(file.state.get()?);
        let finalize = self.function.copy_to_finalize.clone();
        let statistics = if self.options.return_type.base() == CopyFunctionReturnType::WrittenFileStatistics {
            self.function.copy_to_get_written_statistics.clone()
        } else {
            None
        };
        let bind = Arc::clone(&self.bind_data);
        let job = inner.submit(move || {
            if let Some(finalize) = finalize {
                finalize(bind.as_ref(), &state)?;
            }
            statistics
                .map(|statistics| statistics(bind.as_ref(), &state))
                .transpose()
        })?;
        inner.queue_finalizer(file.file, job)
    }

    /// Prepares the output directory (`PrepareOutputDirectory` for directory outputs).
    fn prepare_directory(&self, inner: &mut CopyInner) -> Result<()> {
        if let Some(fs) = roastedduck_function::registered_files::lookup(&self.options.file_path) {
            if !fs.is_remote() && fs.is_file(&self.options.file_path)? {
                if self.options.overwrite_mode == CopyOverwriteMode::Overwrite {
                    fs.remove(&self.options.file_path)?;
                } else {
                    return Err(io_error("Cannot write to an existing file as a directory"));
                }
            }
            if fs.is_dir(&self.options.file_path)? {
                check_directory(&self.options.file_path, self.options.overwrite_mode)?;
            } else {
                fs.mkdir(&self.options.file_path)?;
            }
            return Ok(());
        }
        let path = native_path(&self.options.file_path)?;
        if path.is_file() {
            if self.options.overwrite_mode == CopyOverwriteMode::Overwrite {
                std::fs::remove_file(&path).map_err(|error| {
                    io_error(roastedduck_common::byte_format!(
                        "Could not remove file \"{}\": {error}",
                        self.options.file_path
                    ))
                })?;
            } else {
                return Err(io_error(roastedduck_common::byte_format!(
                    "Cannot write to \"{}\" - it exists and is a file, not a directory! Enable OVERWRITE option to overwrite the file",
                    self.options.file_path
                )));
            }
        }
        if path.is_dir() {
            check_directory(&self.options.file_path, self.options.overwrite_mode)
        } else {
            // `CreateDirectoryExtended(directory, SINGLE)`: one `mkdir`, so a missing parent
            // is an error, with `strerror`'s text.
            match std::fs::create_dir(&path) {
                Ok(()) => {
                    inner.owned_directories.push(path);
                    Ok(())
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => {
                    check_directory(&self.options.file_path, self.options.overwrite_mode)
                }
                Err(error) => Err(io_error(roastedduck_common::byte_format!(
                    "Failed to create directory \"{}\": {}",
                    self.options.file_path,
                    roastedduck_common::os_error_text(&error)
                ))),
            }
        }
    }

    /// The name of a written file as the copy returns it.
    fn returned_path(&self, path: &[u8]) -> ByteString {
        if self.options.use_tmp_file {
            Self::non_tmp_file(path)
        } else {
            path.into()
        }
    }

    /// `GetNonTmpFile`: the final name of a file written as `tmp_<name>`.
    fn non_tmp_file(path: &[u8]) -> ByteString {
        let (directory, base) = match path.iter().rposition(|byte| *byte == b'/') {
            Some(slash) => (&path[..=slash], &path[slash + 1..]),
            None => (b"".as_slice(), path),
        };
        let base = base.strip_prefix(b"tmp_").unwrap_or(base);
        roastedduck_common::byte_format!("{directory}{base}")
    }

    /// `PhysicalCopyRotateNow`: whether the file holds data and reached a rotation limit.
    pub(super) fn rotate_now(&self, file: &OpenFile) -> Result<bool> {
        if file.num_batches == 0 {
            // A header alone can exceed the size limit: never rotate a file without data.
            return Ok(false);
        }
        if let (Some(limit), Some(file_size)) =
            (self.options.file_size_bytes, &self.function.copy_to_file_size)
            && file_size(file.state.get()?) >= limit
        {
            return Ok(true);
        }
        Ok(self
            .options
            .batches_per_file
            .is_some_and(|limit| file.num_batches >= limit))
    }

    /// Whether the format writes through `copy_to_sink` (`UsesLegacyCopyBatchAPI`).
    fn uses_legacy_batch_api(&self) -> Result<bool> {
        match (&self.function.prepare_batch, &self.function.flush_batch) {
            (None, None) => Ok(true),
            (Some(_), Some(_)) => Ok(false),
            _ => Err(Error::internal(
                "Copy function must implement both prepare_batch and flush_batch",
            )),
        }
    }

    /// Whether batches can be prepared: the format does not prepare any, or a file is open.
    pub(super) fn can_prepare(&self, global: &CopyGlobal) -> bool {
        self.function.prepare_batch.is_none()
            || global.prepare_state.get().is_some()
            || global
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .prepare_state
                .is_some()
    }

    /// `PrepareBatch`: encodes a batch of `bytes` bytes against the first file's state (any
    /// thread).
    pub(super) fn prepare_batch(
        &self,
        global: &CopyGlobal,
        batch: impl CopyBatch + 'static,
        bytes: u64,
        target: FileTarget<'_>,
    ) -> Result<(BatchAnalyzer, Prepared)> {
        let analyzer = BatchAnalyzer::new(
            batch.count() as u64,
            bytes,
            self.options.batch_size,
            self.options.batch_size_bytes,
        );
        if self.uses_legacy_batch_api()? {
            return Ok((analyzer, Prepared::Legacy(Box::new(batch))));
        }
        let prepare_state = self.prepare_state(global, target)?;
        let prepare = self
            .function
            .prepare_batch
            .as_ref()
            .ok_or_else(|| Error::internal("copy function without prepare_batch"))?;
        Ok((
            analyzer,
            Prepared::Batch(prepare(self.bind_data.as_ref(), prepare_state, &batch)?),
        ))
    }

    /// The state every batch is prepared against (`prepare_global_state`): read without the
    /// global lock once set, which opening the first file does (`EnsureFileStateReady`).
    fn prepare_state<'g>(
        &self,
        global: &'g CopyGlobal,
        target: FileTarget<'_>,
    ) -> Result<&'g CopyGlobalState> {
        if let Some(state) = global.prepare_state.get() {
            return Ok(state);
        }
        let mut inner = global.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if inner.prepare_state.is_none() {
            self.ensure_file(&mut inner, target)?;
        }
        let state = inner
            .prepare_state
            .as_ref()
            .ok_or_else(|| Error::internal("COPY prepares a batch without a file"))?;
        let writer = state.get()?;
        Ok(global.prepare_state.get_or_init(|| Arc::clone(writer)))
    }

    /// Opens the file a batch goes to, if it is not open (`EnsureFileStateReady`).
    fn ensure_file(&self, inner: &mut CopyInner, target: FileTarget<'_>) -> Result<()> {
        match target {
            FileTarget::Global => {
                if inner.global_state.is_none() {
                    if self.options.rotates() || self.options.per_thread_output {
                        let file = self.create_file_state(inner)?;
                        inner.global_state = Some(file);
                    } else {
                        self.initialize(inner)?;
                    }
                }
            }
            FileTarget::Local(local) => {
                if local.is_none() {
                    *local = Some(self.create_file_state(inner)?);
                }
            }
            FileTarget::Partition => {}
        }
        Ok(())
    }

    /// `FlushBatch`: writes a prepared batch to its file, starting the next file first when
    /// the current one reached a rotation limit. As in C++, the global lock only picks the
    /// file: the file's own lock (`GlobalFileState::lock`), taken under it, serializes the
    /// rotation check and the write into that file, and the write runs after the global lock
    /// is released, so other threads keep preparing batches and opening files meanwhile.
    pub(super) fn flush_batch(
        &self,
        global: &CopyGlobal,
        mut target: FileTarget<'_>,
        analyzer: BatchAnalyzer,
        prepared: Prepared,
        class: &str,
    ) -> Result<()> {
        loop {
            let mut inner = global.inner.lock().unwrap_or_else(PoisonError::into_inner);
            self.ensure_file(&mut inner, target.reborrow())?;
            let write_lock = Arc::clone(&target.file(&mut inner)?.write_lock);
            let write_guard = write_lock.lock().unwrap_or_else(PoisonError::into_inner);
            if self.rotate_now(target.file(&mut inner)?)? {
                let file = target
                    .take(&mut inner)
                    .ok_or_else(|| Error::internal("COPY rotation without a file"))?;
                self.finish_file(&mut inner, &file)?;
                drop(write_guard);
                continue;
            }
            let logging = inner.logger.is_some();
            let file = target.file(&mut inner)?;
            file.num_batches += 1;
            let state = Arc::clone(file.state.get()?);
            let path = logging.then(|| file.path.clone());
            if let Some(path) = path {
                inner.log_flush(class, path, analyzer)?;
            }
            drop(inner);
            let result = self.write_prepared(&state, prepared);
            drop(write_guard);
            return result;
        }
    }

    /// Writes a prepared batch to a partition's file, which the caller has to itself.
    pub(super) fn write_to_file(
        &self,
        global: &CopyGlobal,
        file: &mut OpenFile,
        analyzer: BatchAnalyzer,
        prepared: Prepared,
    ) -> Result<()> {
        // The file may still be opening, which does not concern the other partitions.
        let state = file.state.get()?;
        global
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .log_flush("PhysicalCopyToFile", file.path.clone(), analyzer)?;
        file.num_batches += 1;
        self.write_prepared(state, prepared)
    }

    /// `flush_batch`, or `FlushLegacyCopyBatch`'s sink of every chunk.
    fn write_prepared(&self, state: &CopyGlobalState, prepared: Prepared) -> Result<()> {
        match prepared {
            Prepared::Batch(batch) => {
                let flush = self
                    .function
                    .flush_batch
                    .as_ref()
                    .ok_or_else(|| Error::internal("copy function without flush_batch"))?;
                flush(self.bind_data.as_ref(), state, batch)
            }
            Prepared::Legacy(batch) => {
                let sink = self.function.copy_to_sink.as_ref().ok_or_else(|| {
                    Error::internal("Legacy copy function is missing required sink/combine callbacks")
                })?;
                batch.scan(None, &mut |chunk| sink(self.bind_data.as_ref(), state, chunk))
            }
        }
    }

    /// `PrepareAndFlushBatch`.
    pub(super) fn prepare_and_flush(
        &self,
        global: &CopyGlobal,
        mut target: FileTarget<'_>,
        mut batch: RawBatch,
        class: &str,
    ) -> Result<()> {
        batch.finish_append();
        let bytes = batch.collection.size_in_bytes() as u64;
        let (analyzer, prepared) = self.prepare_batch(global, batch, bytes, target.reborrow())?;
        self.flush_batch(global, target, analyzer, prepared, class)
    }

    /// Appends `chunk` to the thread's batch, writing the batch whenever it is complete
    /// (`Sink`'s batching loop).
    fn sink_batches(
        &self,
        ctx: &ExecutionContext,
        global: &CopyGlobal,
        local: &mut CopyLocal,
        chunk: &DataChunk,
    ) -> Result<()> {
        let mut offset = 0;
        while offset < chunk.len() {
            if local.batch.is_none() {
                local.batch = Some(RawBatch::new(
                    ctx.env.buffer_manager.clone(),
                    self.children[0].types().to_vec(),
                )?);
            }
            let slicer = match &mut local.slicer {
                Some(slicer) => slicer,
                None => local.slicer.insert(CopyBatchSlicer::new(
                    self.children[0].types(),
                    self.options.batch_size_bytes,
                )?),
            };
            let batch = local
                .batch
                .as_mut()
                .ok_or_else(|| Error::internal("COPY without a local batch"))?;
            let slice = slicer.slice(
                chunk,
                &mut offset,
                batch.count(),
                batch.collection.size_in_bytes() as u64,
            )?;
            batch.append(slice.as_ref().unwrap_or(chunk))?;
            let analyzer = BatchAnalyzer::new(
                batch.count() as u64,
                batch.collection.size_in_bytes() as u64,
                self.options.batch_size,
                self.options.batch_size_bytes,
            );
            if analyzer.meets_flush_criteria()
                && let Some(full) = local.batch.take()
            {
                let target = if self.options.per_thread_output {
                    FileTarget::Local(&mut local.file)
                } else {
                    FileTarget::Global
                };
                self.prepare_and_flush(global, target, full, "PhysicalCopyToFile")?;
            }
        }
        Ok(())
    }
}

/// The file a batch is written to.
pub(super) enum FileTarget<'a> {
    /// The copy's file (or current rotated file).
    Global,
    /// The thread's file (`PER_THREAD_OUTPUT`).
    Local(&'a mut Option<OpenFile>),
    /// A partition's file, which the partitioned copy opens and writes itself.
    Partition,
}

impl FileTarget<'_> {
    fn reborrow(&mut self) -> FileTarget<'_> {
        match self {
            Self::Global => FileTarget::Global,
            Self::Local(file) => FileTarget::Local(file),
            Self::Partition => FileTarget::Partition,
        }
    }

    fn file<'b>(&'b mut self, inner: &'b mut CopyInner) -> Result<&'b mut OpenFile> {
        match self {
            Self::Global => inner.global_state.as_mut(),
            Self::Local(file) => file.as_mut(),
            Self::Partition => None,
        }
        .ok_or_else(|| Error::internal("copy without an open file"))
    }

    fn take(&mut self, inner: &mut CopyInner) -> Option<OpenFile> {
        match self {
            Self::Global => inner.global_state.take(),
            Self::Local(file) => file.take(),
            Self::Partition => None,
        }
    }
}

/// A batch handed to the format: prepared (`PreparedBatchData`), or the rows themselves for a
/// format without `prepare_batch` (`LegacyCopyPreparedBatch`).
pub(super) enum Prepared {
    Batch(PreparedBatch),
    Legacy(Box<dyn CopyBatch>),
}

impl std::fmt::Debug for Prepared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Batch(_) => "Batch",
            Self::Legacy(_) => "Legacy",
        })
    }
}

/// `CheckDirectory`: an existing output directory must be empty unless overwriting.
fn check_directory(path: &[u8], overwrite_mode: CopyOverwriteMode) -> Result<()> {
    if let Some(fs) = roastedduck_function::registered_files::lookup(path) {
        if matches!(
            overwrite_mode,
            CopyOverwriteMode::OverwriteOrIgnore | CopyOverwriteMode::Append
        ) {
            return Ok(());
        }
        let files = fs.list_files_recursive(path)?;
        if files.is_empty() {
            return Ok(());
        }
        if overwrite_mode == CopyOverwriteMode::Overwrite {
            return fs.remove_files(&files);
        }
        return Err(io_error(roastedduck_common::byte_format!(
            "Directory \"{path}\" is not empty! Enable OVERWRITE option to overwrite files"
        )));
    }
    if matches!(
        overwrite_mode,
        CopyOverwriteMode::OverwriteOrIgnore | CopyOverwriteMode::Append
    ) {
        return Ok(());
    }
    let mut files = Vec::new();
    let mut directories = vec![native_path(path)?];
    while let Some(directory) = directories.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let full = entry.path();
            if full.is_dir() {
                directories.push(full);
            } else {
                files.push(full);
            }
        }
    }
    if files.is_empty() {
        return Ok(());
    }
    if overwrite_mode == CopyOverwriteMode::Overwrite {
        for file in files {
            let _ = std::fs::remove_file(file);
        }
        return Ok(());
    }
    Err(io_error(roastedduck_common::byte_format!(
        "Directory \"{path}\" is not empty! Enable OVERWRITE option to overwrite files"
    )))
}

/// An open output file (DuckDB's `GlobalFileState`): the function's state, the file's index in
/// `written_files` if its name is returned, and the batches written to it.
pub struct OpenFile {
    state: Arc<Pending<Arc<CopyGlobalState>>>,
    pub(super) file: Option<usize>,
    pub(super) path: ByteString,
    pub(super) num_batches: u64,
    /// Held while a batch is written into the file (`GlobalFileState::lock`).
    write_lock: Arc<Mutex<()>>,
}

impl std::fmt::Debug for OpenFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenFile")
            .field("path", &self.path)
            .field("num_batches", &self.num_batches)
            .finish_non_exhaustive()
    }
}

/// A file a copy wrote (DuckDB's `CopyToFileInfo`).
#[derive(Debug)]
pub(super) struct WrittenFile {
    path: ByteString,
    /// The partition's values, a MAP(VARCHAR, VARCHAR) (NULL without partitions).
    partition_keys: Value,
    stats: Option<CopyFunctionFileStatistics>,
}

/// Record the backend at open time. The query's file opener can be gone
/// by the time its sink is dropped.
#[derive(Debug)]
enum CreatedFile {
    Local(std::path::PathBuf),
    Registered(
        Arc<dyn roastedduck_function::registered_files::FileSystem>,
        ByteString,
    ),
}

/// The mutable state of a copy (DuckDB's `CopyToFileGlobalState`).
#[derive(Default)]
pub(super) struct CopyInner {
    initialized: bool,
    finalized: bool,
    pub(super) rows_copied: u64,
    last_file_offset: u64,
    global_state: Option<OpenFile>,
    /// The state every batch is prepared against: the first file's (`prepare_global_state`).
    prepare_state: Option<Arc<Pending<Arc<CopyGlobalState>>>>,
    io: Option<Lifecycle>,
    finishing: Finishing,
    created_files: Vec<CreatedFile>,
    pub(super) owned_directories: Vec<std::path::PathBuf>,
    written_files: Vec<WrittenFile>,
    pub(super) seen_directories: HashSet<ByteString>,
    /// The operator's logger, if the query logs it; the files' writers log with it.
    pub(super) logger: Option<roastedduck_function::logging::OperatorLogger>,
}

impl CopyInner {
    /// Logs a written batch, if the query logs the operator.
    fn log_flush(&self, class: &str, file: ByteString, analyzer: BatchAnalyzer) -> Result<()> {
        let Some(logger) = &self.logger else {
            return Ok(());
        };
        logger.log_bytes(
            class,
            "FlushBatch",
            &[
                ("file", file),
                ("rows", analyzer.current_batch_size.to_string().into()),
                ("size", analyzer.current_batch_size_bytes.to_string().into()),
                ("reason", analyzer.reason().name().into()),
            ],
        )
    }

    /// Only new output files belong to this statement. A failed direct
    /// write may have truncated an existing file, but must never unlink it.
    fn register_output(&mut self, path: &ByteString) -> Result<()> {
        if roastedduck_function::file_system::is_remote_file(path) {
            return Ok(());
        }
        if let Some(fs) = roastedduck_function::registered_files::lookup(path) {
            if !fs.is_remote() && !fs.is_file(path)? && !fs.is_dir(path)? {
                self.created_files.push(CreatedFile::Registered(fs, path.clone()));
            }
        } else {
            let native = native_path(path)?;
            // Preserve symlinks (including dangling ones), pipes and paths
            // whose ownership cannot be determined.
            if native
                .symlink_metadata()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            {
                self.created_files.push(CreatedFile::Local(native));
            }
        }
        Ok(())
    }

    /// Puts the files the copy returns in the order of `order`, their present indexes.
    pub(super) fn reorder_files(&mut self, order: &[usize]) {
        let mut files: Vec<Option<WrittenFile>> = std::mem::take(&mut self.written_files)
            .into_iter()
            .map(Some)
            .collect();
        self.written_files = order.iter().filter_map(|&index| files[index].take()).collect();
    }

    /// `AddFile`: records a file whose name (and statistics) the copy returns.
    fn add_file(&mut self, path: ByteString, partition_keys: Value) -> usize {
        self.written_files.push(WrittenFile {
            path,
            partition_keys,
            stats: None,
        });
        self.written_files.len() - 1
    }
}

impl std::fmt::Debug for CopyInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CopyInner")
            .field("rows_copied", &self.rows_copied)
            .field("created_files", &self.created_files)
            .finish_non_exhaustive()
    }
}

/// The global state of a copy; files created by a failed copy are removed.
#[derive(Debug, Default)]
pub struct CopyGlobal {
    pub(super) inner: Mutex<CopyInner>,
    /// `CopyInner::prepare_state` once set, read without the lock (the atomic
    /// `prepare_global_state` / `prepare_state` of C++).
    prepare_state: std::sync::OnceLock<Arc<CopyGlobalState>>,
    /// The batch threads left behind (`last_batch`).
    last_batch: Mutex<Option<RawBatch>>,
    /// The batches of a batched copy.
    batch: BatchCopy,
    /// The partitions and sorted runs of a partitioned or ordered copy.
    pub(super) partitioned: Option<PartitionedCopy>,
}

/// Buffer-managed rows and their original allocation charge (`FixedRawBatchData`).
#[derive(Debug)]
pub(super) struct RawBatch {
    pub(super) collection: ColumnDataCollection,
    append_state: ColumnDataAppendState,
    memory_usage: u64,
}

impl RawBatch {
    pub(super) fn new(buffer_manager: BufferManager, types: Vec<LogicalType>) -> Result<Self> {
        let mut collection = ColumnDataCollection::new(buffer_manager, types, MemoryTag::ColumnData)?;
        collection.set_partition_index(0)?;
        Ok(Self {
            collection,
            append_state: ColumnDataAppendState::default(),
            memory_usage: 0,
        })
    }

    /// An empty batch that allocates from the blocks of this one, which takes no more rows.
    pub(super) fn share(&mut self) -> Self {
        Self {
            collection: self.collection.share_allocator(),
            append_state: ColumnDataAppendState::default(),
            memory_usage: 0,
        }
    }

    pub(super) fn count(&self) -> usize {
        self.collection.count()
    }

    pub(super) fn append(&mut self, chunk: &DataChunk) -> Result<()> {
        self.collection.append(&mut self.append_state, chunk)
    }

    pub(super) fn finish_append(&mut self) {
        self.collection.finalize_append(&mut self.append_state);
    }

    /// Appends the rows of `other` (`ColumnDataCollection::Combine`).
    fn combine(&mut self, mut other: Self) -> Result<()> {
        self.finish_append();
        other.finish_append();
        let mut scan = other.collection.initialize_scan();
        while let Some(chunk) = other.collection.scan(&mut scan)? {
            self.append(&chunk)?;
        }
        self.finish_append();
        Ok(())
    }
}

impl CopyBatch for RawBatch {
    fn count(&self) -> usize {
        self.count()
    }
    fn scan(&self, column: Option<usize>, visit: &mut dyn FnMut(&DataChunk) -> Result<()>) -> Result<()> {
        let mut state = if let Some(index) = column {
            self.collection.initialize_scan_columns(&[index])?
        } else {
            self.collection.initialize_scan()
        };
        while let Some(chunk) = self.collection.scan(&mut state)? {
            visit(&chunk)?;
        }
        Ok(())
    }
}

/// Work of a batched copy (`BatchCopyTask`).
#[derive(Debug)]
enum BatchTask {
    /// `PrepareBatchTask`.
    Prepare { batch_index: u64, batch: RawBatch },
    /// `RepartitionedFlushTask`.
    Flush,
}

/// The batch state of a batched copy (`FixedBatchCopyGlobalState`).
#[derive(Default)]
struct BatchState {
    /// Batches not yet repartitioned, by batch index.
    raw_batches: BTreeMap<u64, RawBatch>,
    tasks: VecDeque<BatchTask>,
    /// Prepared batches ready to be written, by their index in the output.
    prepared: BTreeMap<u64, (u64, PreparedBatch, BatchAnalyzer)>,
    scheduled_batch_index: u64,
    flushed_batch_index: u64,
    /// Whether a thread has finished sinking (`any_finished`).
    any_finished: bool,
    /// Whether the final flush after the parallel finalize stage is pending.
    final_flush_pending: bool,
}

impl std::fmt::Debug for BatchState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BatchState")
            .field("scheduled_batch_index", &self.scheduled_batch_index)
            .field("flushed_batch_index", &self.flushed_batch_index)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
struct BatchCopy {
    memory_manager: Option<BatchMemoryManager>,
    minimum_memory_per_thread: u64,
    buffer_manager: Option<BufferManager>,
    state: Mutex<BatchState>,
    /// Whether a thread is writing prepared batches (`any_flushing`).
    flushing: AtomicBool,
}

/// One thread's state of a copy: its own file with `PER_THREAD_OUTPUT`, the rows of its
/// current batch (`CopyToFileLocalState`, `FixedBatchCopyLocalState`).
#[derive(Debug, Default)]
pub struct CopyLocal {
    file: Option<OpenFile>,
    batch_index: u64,
    min_batch_index: u64,
    batch: Option<RawBatch>,
    slicer: Option<CopyBatchSlicer>,
    /// Retained across a blocked sink (`PROCESSING_TASKS`).
    processing_tasks: bool,
    rows_copied: u64,
    /// The thread's part of a partitioned copy.
    partitioned: PartitionedLocal,
}

/// `CorrectSizeForBatch` (2.0.1): within a vector of the desired rows, with bytes at most
/// two vectors over, or the other way around.
fn correct_size_for_batch(batch: &RawBatch, batch_size: Option<u64>, batch_size_bytes: Option<u64>) -> bool {
    let Some(batch_size) = batch_size.filter(|&size| size != 0) else {
        return true;
    };
    let size_vector_diff =
        batch.count() as i64 - batch_size as i64 / roastedduck_common::STANDARD_VECTOR_SIZE as i64;
    let mut size_bytes_vector_diff = 0;
    if let Some(batch_size_bytes) = batch_size_bytes {
        let bytes = batch.collection.size_in_bytes() as i64;
        let overshoot = bytes - batch_size_bytes as i64;
        let bytes_per_tuple = bytes / (batch.count() as i64).max(1) + 1;
        size_bytes_vector_diff =
            overshoot / bytes_per_tuple / roastedduck_common::STANDARD_VECTOR_SIZE as i64;
    }
    if size_vector_diff == 0 {
        return size_bytes_vector_diff <= 2;
    }
    if size_bytes_vector_diff == 0 {
        return size_vector_diff <= 0;
    }
    false
}

impl PhysicalCopyToFile {
    /// The function state batches are prepared against, opening the first file on first use
    /// (`FixedBatchCopyGlobalState::Initialize`); after that it is read without a lock.
    fn batch_prepare_state<'g>(&self, global: &'g CopyGlobal) -> Result<&'g CopyGlobalState> {
        self.prepare_state(global, FileTarget::Global)
    }

    /// `RepartitionBatches`: merges and splits the complete raw batches (those below
    /// `min_index`) into batches of the desired size, as tasks.
    fn repartition_batches(
        &self,
        state: &mut BatchState,
        min_index: u64,
        final_batch: bool,
        buffer_manager: &BufferManager,
    ) -> Result<()> {
        let types = self.children[0].types();
        let (batch_size, batch_size_bytes) = (self.options.batch_size, self.options.batch_size_bytes);
        if state.raw_batches.is_empty() {
            return Ok(());
        }
        if !final_batch {
            if state.any_finished {
                return Ok(());
            }
            let (candidate_rows, candidate_bytes) =
                state
                    .raw_batches
                    .range(..min_index)
                    .fold((0u64, 0u64), |(rows, bytes), (_, batch)| {
                        (
                            rows + batch.count() as u64,
                            bytes + batch.collection.size_in_bytes() as u64,
                        )
                    });
            if !BatchAnalyzer::new(candidate_rows, candidate_bytes, batch_size, batch_size_bytes)
                .meets_flush_criteria()
            {
                return Ok(());
            }
        }
        let indexes: Vec<u64> = state
            .raw_batches
            .range(..min_index)
            .map(|(&index, _)| index)
            .collect();
        let Some(&max_batch_index) = indexes.last() else {
            return Ok(());
        };
        let mut slicer = CopyBatchSlicer::new(types, batch_size_bytes)?;
        let mut append: Option<RawBatch> = None;
        for index in indexes {
            let Some(current) = state.raw_batches.remove(&index) else {
                continue;
            };
            if append.is_none() {
                let analyzer = BatchAnalyzer::new(
                    current.count() as u64,
                    current.collection.size_in_bytes() as u64,
                    batch_size,
                    batch_size_bytes,
                );
                if analyzer.is_acceptable() {
                    let batch_index = state.scheduled_batch_index;
                    state.scheduled_batch_index += 1;
                    state.tasks.push_back(BatchTask::Prepare {
                        batch_index,
                        batch: current,
                    });
                    continue;
                }
                if !analyzer.meets_flush_criteria() {
                    append = Some(current);
                    continue;
                }
                append = Some(RawBatch::new(buffer_manager.clone(), types.to_vec())?);
            }
            // Preserve the original charge through repartitioning, as C++ does;
            // a source's charge transfers to the first output it contributes to.
            if let Some(target) = append.as_mut() {
                target.memory_usage += current.memory_usage;
            }
            let mut scan = current.collection.initialize_scan();
            while let Some(chunk) = current.collection.scan(&mut scan)? {
                let mut offset = 0;
                while offset < chunk.len() {
                    let target = append
                        .as_mut()
                        .ok_or_else(|| Error::internal("COPY repartition without target"))?;
                    let slice = slicer.slice(
                        &chunk,
                        &mut offset,
                        target.count(),
                        target.collection.size_in_bytes() as u64,
                    )?;
                    target.append(slice.as_ref().unwrap_or(&chunk))?;
                    let analyzer = BatchAnalyzer::new(
                        target.count() as u64,
                        target.collection.size_in_bytes() as u64,
                        batch_size,
                        batch_size_bytes,
                    );
                    if !analyzer.meets_flush_criteria() {
                        continue;
                    }
                    let mut full = append
                        .replace(RawBatch::new(buffer_manager.clone(), types.to_vec())?)
                        .ok_or_else(|| Error::internal("COPY repartition lost target"))?;
                    full.finish_append();
                    let batch_index = state.scheduled_batch_index;
                    state.scheduled_batch_index += 1;
                    state.tasks.push_back(BatchTask::Prepare {
                        batch_index,
                        batch: full,
                    });
                }
            }
        }
        if let Some(mut rest) = append {
            rest.finish_append();
            if rest.count() > 0 {
                if final_batch || correct_size_for_batch(&rest, batch_size, batch_size_bytes) {
                    let batch_index = state.scheduled_batch_index;
                    state.scheduled_batch_index += 1;
                    state.tasks.push_back(BatchTask::Prepare {
                        batch_index,
                        batch: rest,
                    });
                } else {
                    state.raw_batches.insert(max_batch_index, rest);
                }
            }
        }
        Ok(())
    }

    /// `ExecuteTask`: runs one queued task; returns whether there was one.
    fn execute_batch_task(&self, global: &CopyGlobal) -> Result<bool> {
        let task = {
            let mut state = global.batch.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.tasks.pop_front()
        };
        let Some(task) = task else {
            return Ok(false);
        };
        match task {
            BatchTask::Prepare { batch_index, batch } => {
                let prepare = self
                    .function
                    .prepare_batch
                    .as_ref()
                    .ok_or_else(|| Error::internal("batched copy without prepare_batch"))?;
                let prepare_state = self.batch_prepare_state(global)?;
                let memory_usage = batch.memory_usage;
                let analyzer = BatchAnalyzer::new(
                    batch.count() as u64,
                    batch.collection.size_in_bytes() as u64,
                    self.options.batch_size,
                    self.options.batch_size_bytes,
                );
                let prepared = prepare(self.bind_data.as_ref(), prepare_state, &batch)?;
                drop(batch);
                let mut state = global.batch.state.lock().unwrap_or_else(PoisonError::into_inner);
                if state
                    .prepared
                    .insert(batch_index, (memory_usage, prepared, analyzer))
                    .is_some()
                {
                    return Err(Error::internal(roastedduck_common::byte_format!(
                        "Duplicate batch index {batch_index} encountered in PhysicalFixedBatchCopy"
                    )));
                }
                if batch_index == state.flushed_batch_index {
                    state.tasks.push_back(BatchTask::Flush);
                }
            }
            BatchTask::Flush => self.flush_batch_data(global)?,
        }
        Ok(true)
    }

    /// `FlushBatchData`: writes the prepared batches that are next in order, on one
    /// thread at a time.
    fn flush_batch_data(&self, global: &CopyGlobal) -> Result<()> {
        if global.batch.flushing.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let result = (|| -> Result<()> {
            loop {
                let batch = {
                    let mut state = global.batch.state.lock().unwrap_or_else(PoisonError::into_inner);
                    let next = state.flushed_batch_index;
                    match state.prepared.first_key_value() {
                        Some((&index, _)) if index == next => state.prepared.remove(&index),
                        _ => None,
                    }
                };
                let Some((memory_usage, batch, analyzer)) = batch else {
                    return Ok(());
                };
                self.flush_batch(
                    global,
                    FileTarget::Global,
                    analyzer,
                    Prepared::Batch(batch),
                    "PhysicalBatchCopyToFile",
                )?;
                if let Some(manager) = &global.batch.memory_manager {
                    manager.reduce_unflushed_memory(memory_usage)?;
                    manager.unblock_tasks();
                }
                let mut state = global.batch.state.lock().unwrap_or_else(PoisonError::into_inner);
                state.flushed_batch_index += 1;
            }
        })();
        global.batch.flushing.store(false, Ordering::Release);
        result
    }

    /// `AddLocalBatch`: hands the thread's finished batch to the global state, then
    /// helps preparing and writing batches.
    fn add_local_batch(&self, global: &CopyGlobal, local: &mut CopyLocal) -> Result<()> {
        let Some(mut batch) = local.batch.take() else {
            return Ok(());
        };
        batch.finish_append();
        if batch.count() == 0 {
            return Ok(());
        }
        {
            let mut state = global.batch.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.raw_batches.insert(local.batch_index, batch).is_some() {
                return Err(Error::internal(roastedduck_common::byte_format!(
                    "Duplicate batch index {} encountered in PhysicalFixedBatchCopy",
                    local.batch_index
                )));
            }
            // A short, later batch can arrive before the oldest worker hands
            // off its collection. Once that worker has submitted the minimum,
            // the prefix through it is complete. Give the prefix the same
            // repartition opportunity as when the two arrived in order.
            // Never pull the later collection across a gap in active indices.
            let prefix_end = if local.batch_index == local.min_batch_index
                && state
                    .raw_batches
                    .last_key_value()
                    .is_some_and(|(&last, _)| last > local.batch_index)
            {
                local.batch_index.saturating_add(1)
            } else {
                local.min_batch_index
            };
            self.repartition_batches(
                &mut state,
                prefix_end,
                false,
                global
                    .batch
                    .buffer_manager
                    .as_ref()
                    .ok_or_else(|| Error::internal("COPY without buffer manager"))?,
            )?;
        }
        let any_unblocked = global
            .batch
            .memory_manager
            .as_ref()
            .is_some_and(BatchMemoryManager::unblock_tasks);
        // A woken helper can prepare queued work while this source advances its
        // batch index. Preparing here would hold back the minimum source batch.
        if !any_unblocked {
            self.execute_batch_task(global)?;
            self.flush_batch_data(global)?;
        }
        Ok(())
    }

    /// `FinalFlush`: writes what is left and completes the file.
    fn batch_final_flush(&self, global: &CopyGlobal) -> Result<()> {
        self.flush_batch_data(global)?;
        {
            let state = global.batch.state.lock().unwrap_or_else(PoisonError::into_inner);
            if !state.tasks.is_empty() {
                return Err(Error::internal(
                    "Unexecuted tasks are remaining in PhysicalFixedBatchCopy::FinalFlush!?",
                ));
            }
            if state.scheduled_batch_index != state.flushed_batch_index {
                return Err(Error::internal(
                    "Not all batches were flushed to disk - incomplete file?",
                ));
            }
        }
        if let Some(manager) = &global.batch.memory_manager {
            manager.final_check()?;
        }
        let mut inner = global.inner.lock().unwrap_or_else(PoisonError::into_inner);
        self.finish_single_file(&mut inner)?;
        inner.finalized = true;
        Ok(())
    }

    /// Completes the current output file, renaming it from its temporary name.
    fn finish_single_file(&self, inner: &mut CopyInner) -> Result<()> {
        let options = &self.options;
        if let Some(file) = inner.global_state.take() {
            self.finish_file(inner, &file)?;
            drop(file);
            if options.use_tmp_file {
                inner.drain_files()?;
                let target = Self::non_tmp_file(&options.file_path);
                if let Some(fs) = roastedduck_function::registered_files::lookup(&options.file_path) {
                    fs.rename(&options.file_path, &target)?;
                } else {
                    std::fs::rename(native_path(&options.file_path)?, native_path(&target)?).map_err(
                        |error| {
                            io_error(roastedduck_common::byte_format!(
                                "Could not rename \"{}\" to \"{target}\": {error}",
                                options.file_path
                            ))
                        },
                    )?;
                }
            }
        }
        inner.drain_files()
    }

    /// `ReturnStatistics` (and `ReturnNoFileStatistics`, `ReturnColumnTypes`): a row per
    /// written file, from file `offset` on.
    fn return_statistics(
        &self,
        inner: &CopyInner,
        chunk: &mut DataChunk,
        offset: &AtomicUsize,
    ) -> Result<SourceResult> {
        let start = offset.load(Ordering::Relaxed);
        let end = (start + roastedduck_common::STANDARD_VECTOR_SIZE).min(inner.written_files.len());
        let no_file_row = self.options.return_type.returns_column_types() && inner.written_files.is_empty();
        let rows = if no_file_row { 1 } else { end - start };
        let stats_map_type = LogicalType::map(LogicalType::VARCHAR, LogicalType::VARCHAR);
        let mut columns: Vec<Vector> = self
            .types
            .iter()
            .map(|ty| Vector::flat(ty.clone(), rows.max(1)))
            .collect();
        if no_file_row {
            // WRITE_EMPTY_FILE false, or PARTITION_BY without rows, writes no file.
            columns[0].set_value(0, &Value::null(LogicalType::VARCHAR))?;
            columns[1].set_value(0, &Value::ubigint(0))?;
            for (column, ty) in columns.iter_mut().zip(&self.types).skip(2).take(5) {
                column.set_value(0, &Value::null(ty.clone()))?;
            }
        }
        for (row, file) in inner.written_files[start..end].iter().enumerate() {
            let default = CopyFunctionFileStatistics::default();
            let stats = file.stats.as_ref().unwrap_or(&default);
            // `CreateColumnStatistics`: columns and statistics in name order.
            let mut column_stats: Vec<&(roastedduck_common::ByteString, Vec<(String, Value)>)> =
                stats.column_statistics.iter().collect();
            column_stats.sort_by(|a, b| a.0.cmp(&b.0));
            let mut entries = Vec::with_capacity(column_stats.len());
            for (column, values) in column_stats {
                let mut values: Vec<&(String, Value)> = values.iter().collect();
                values.sort_by(|a, b| a.0.cmp(&b.0));
                let mut inner_entries = Vec::with_capacity(values.len());
                for (name, value) in values {
                    let text = if value.is_null() {
                        Value::null(LogicalType::VARCHAR)
                    } else {
                        Value::varchar(value.to_varchar()?)
                    };
                    inner_entries.push((Value::varchar(name), text));
                }
                entries.push((
                    Value::try_varchar(column)?,
                    Value::map(LogicalType::VARCHAR, LogicalType::VARCHAR, inner_entries),
                ));
            }
            let footer = if stats.footer_size_bytes.is_null() {
                Value::null(LogicalType::UBIGINT)
            } else {
                stats.footer_size_bytes.clone()
            };
            let partition_keys = if file.partition_keys.is_null() {
                Value::null(LogicalType::map(LogicalType::VARCHAR, LogicalType::VARCHAR))
            } else {
                file.partition_keys.clone()
            };
            // `extra_info`: format-specific statistics as VARIANTs.
            let mut extra = Vec::with_capacity(stats.extra_info.len());
            for (key, value) in &stats.extra_info {
                extra.push((Value::varchar(key), value_to_variant(value)?));
            }
            let values = [
                Value::try_varchar(&self.returned_path(&file.path))?,
                Value::ubigint(stats.row_count),
                Value::ubigint(stats.file_size_bytes),
                footer,
                Value::map(LogicalType::VARCHAR, stats_map_type.clone(), entries),
                partition_keys,
                Value::map(LogicalType::VARCHAR, LogicalType::variant(), extra),
            ];
            for (column, value) in columns.iter_mut().zip(&values) {
                column.set_value(row, value)?;
            }
        }
        if self.options.return_type.returns_column_types() {
            let column_types = self.column_types_value()?;
            if let Some(column) = columns.last_mut() {
                for row in 0..rows {
                    column.set_value(row, &column_types)?;
                }
            }
        }
        chunk.set_columns(columns, rows);
        offset.store(end, Ordering::Relaxed);
        Ok(if end < inner.written_files.len() {
            SourceResult::HaveMoreOutput
        } else {
            SourceResult::Finished
        })
    }

    /// `ReturnColumnTypes`: the name and type of every copied column.
    fn column_types_value(&self) -> Result<Value> {
        let element = match CopyFunctionReturnType::column_types_type().child_type() {
            Some(element) => element.clone(),
            None => return Err(Error::internal("RETURN_COLUMN_TYPES without a list type")),
        };
        let mut columns = Vec::with_capacity(self.options.query_types.len());
        for (name, ty) in self.options.query_names.iter().zip(&self.options.query_types) {
            columns.push(Value::struct_value(vec![
                ("name".into(), Value::try_varchar(name)?),
                ("type".into(), Value::type_value(ty.clone())),
            ]));
        }
        Ok(Value::list(element, columns))
    }
}

/// `Value::DefaultCastAs(VARIANT)` of an `extra_info` value.
fn value_to_variant(value: &Value) -> Result<Value> {
    let primitive = roastedduck_types::variant_value::VariantValue::Primitive(value.clone());
    Ok(roastedduck_types::variant_value::to_variant(&[primitive])?
        .pop()
        .flatten()
        .unwrap_or_else(|| Value::null(LogicalType::variant())))
}

impl Drop for CopyGlobal {
    fn drop(&mut self) {
        let inner = self.inner.get_mut().unwrap_or_else(PoisonError::into_inner);
        if inner.finalized {
            return;
        }
        // Finish the queued I/O, so a failed copy has always opened (and
        // truncated) its output, however early the query failed. Release the
        // writers before removing files: no callback can recreate a file
        // after cleanup or write through a closed handle.
        if let Some(io) = inner.io.take() {
            io.drain();
        }
        inner.finishing.clear();
        inner.global_state = None;
        inner.prepare_state = None;
        self.prepare_state.take();
        if let Some(partitioned) = &mut self.partitioned {
            partitioned.release_files();
        }
        for file in &inner.created_files {
            match file {
                CreatedFile::Local(path) => {
                    let _ = std::fs::remove_file(path);
                }
                CreatedFile::Registered(fs, path) => {
                    let _ = fs.remove(path);
                }
            }
        }
        // Parents are created before their children. Never recursively
        // delete a directory: another writer may have added a file there.
        for path in inner.owned_directories.iter().rev() {
            let _ = std::fs::remove_dir(path);
        }
    }
}

impl PhysicalOperator for PhysicalCopyToFile {
    fn name(&self) -> &'static str {
        if self.batch {
            "BATCH_COPY_TO_FILE"
        } else {
            "COPY_TO_FILE"
        }
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[PhysicalRef] {
        &self.children
    }
    /// `ParamsToString`: the format.
    fn params_to_string(&self, _: u64) -> roastedduck_common::tree_renderer::RenderParams {
        let mut result = roastedduck_common::tree_renderer::RenderParams::new();
        result.insert("FORMAT".to_owned(), self.function.name.to_ascii_uppercase());
        result
    }
    fn as_sink(&self) -> Option<&dyn ErasedSink> {
        Some(self)
    }
    fn as_source(&self) -> Option<&dyn ErasedSource> {
        Some(self)
    }
    fn sink_order_dependent(&self) -> bool {
        true
    }
    /// `ParallelSink`: each thread writes its own files with `PER_THREAD_OUTPUT`, prepares its
    /// own batches, or partitions its own rows.
    fn parallel_sink(&self) -> bool {
        self.options.per_thread_output || self.batch || self.parallel || self.options.partition_output
    }
    fn required_partition_info(&self) -> OperatorPartitionInfo {
        OperatorPartitionInfo {
            batch_index: self.batch,
            partition_columns: Vec::new(),
        }
    }
}

impl Sink for PhysicalCopyToFile {
    type Global = CopyGlobal;
    type Local = CopyLocal;

    fn global_sink_state(&self, ctx: &ExecutionContext) -> Result<CopyGlobal> {
        let mut global = CopyGlobal::default();
        if self.batch {
            let minimum = self.children[0].types().len().max(1) as u64 * 4 * 1024 * 1024;
            global.batch.memory_manager = Some(BatchMemoryManager::new(
                ctx.env.buffer_manager.clone(),
                ctx.env.threads(),
                minimum,
            ));
            global.batch.minimum_memory_per_thread = minimum;
            global.batch.buffer_manager = Some(ctx.env.buffer_manager.clone());
        }
        {
            let mut inner = global.inner.lock().unwrap_or_else(PoisonError::into_inner);
            inner.logger = ctx.operator_logger(self);
            inner.io = Lifecycle::new();
            if self.options.partition_output || self.options.per_thread_output || self.options.rotates() {
                self.prepare_directory(&mut inner)?;
                if !self.options.partition_output
                    && !self.options.per_thread_output
                    && self.options.rotates()
                    && self.options.write_empty_file
                {
                    let state = self.create_file_state(&mut inner)?;
                    inner.global_state = Some(state);
                }
                inner.initialized = true;
            } else if self.options.write_empty_file {
                self.initialize(&mut inner)?;
            }
        }
        if self.options.partition_output {
            global.partitioned = Some(PartitionedCopy::new(self, ctx)?);
        }
        Ok(global)
    }

    fn max_threads(&self, global: &CopyGlobal, source_max: usize) -> usize {
        let Some(manager) = &global.batch.memory_manager else {
            return source_max;
        };
        let minimum = global.batch.minimum_memory_per_thread;
        manager.request_memory(source_max as u64 * minimum);
        source_max.min((manager.available_memory() / minimum) as usize + 1)
    }

    fn local_sink_state(&self, _: &ExecutionContext, _: &CopyGlobal) -> Result<CopyLocal> {
        Ok(CopyLocal::default())
    }

    fn sink(
        &self,
        ctx: &ExecutionContext,
        chunk: &DataChunk,
        global: &CopyGlobal,
        local: &mut CopyLocal,
    ) -> Result<SinkResult> {
        if self.batch {
            let manager = global
                .batch
                .memory_manager
                .as_ref()
                .ok_or_else(|| Error::internal("COPY without memory manager"))?;
            let index = ctx.partition_info.batch_index;
            loop {
                if local.processing_tasks {
                    while self.execute_batch_task(global)? {}
                    self.flush_batch_data(global)?;
                    if !manager.is_minimum_batch_index(index)
                        && manager.out_of_memory(index)
                        && let Some(blocked) = manager.block_if_out_of_memory(index, &ctx.interrupt_state)
                    {
                        return Ok(blocked);
                    }
                    local.processing_tasks = false;
                }
                if !manager.is_minimum_batch_index(index) {
                    manager.update_min_batch_index(ctx.partition_info.min_batch_index);
                    if manager.out_of_memory(index) {
                        local.processing_tasks = true;
                        continue;
                    }
                }
                break;
            }
            if !self.options.write_empty_file && local.rows_copied == 0 {
                self.batch_prepare_state(global)?;
            }
            local.rows_copied += chunk.len() as u64;
            if local.batch.is_none() {
                local.batch = Some(RawBatch::new(
                    ctx.env.buffer_manager.clone(),
                    self.children[0].types().to_vec(),
                )?);
            }
            let batch = local
                .batch
                .as_mut()
                .ok_or_else(|| Error::internal("COPY missing local batch"))?;
            batch.append(chunk)?;
            let new_memory = batch.collection.allocation_size() as u64;
            let increase = new_memory
                .checked_sub(batch.memory_usage)
                .ok_or_else(|| Error::internal("COPY local allocation decreased"))?;
            manager.increase_unflushed_memory(increase);
            batch.memory_usage = new_memory;
            return Ok(SinkResult::NeedMoreInput);
        }
        if !self.options.write_empty_file && !self.options.rotates() {
            // Only a COPY with rows writes the file: open it with the first rows.
            let mut inner = global.inner.lock().unwrap_or_else(PoisonError::into_inner);
            self.initialize(&mut inner)?;
        }
        if self.options.partition_output {
            let partitioned = global
                .partitioned
                .as_ref()
                .ok_or_else(|| Error::internal("partitioned COPY without its state"))?;
            if !partitioned.sink(self, ctx, global, &mut local.partitioned, chunk)? {
                return Ok(SinkResult::Blocked);
            }
            local.rows_copied += chunk.len() as u64;
            return Ok(SinkResult::NeedMoreInput);
        }
        local.rows_copied += chunk.len() as u64;
        self.sink_batches(ctx, global, local, chunk)?;
        Ok(SinkResult::NeedMoreInput)
    }

    fn next_batch(
        &self,
        _: &ExecutionContext,
        global: &CopyGlobal,
        local: &mut CopyLocal,
        partition: &PartitionInfo,
    ) -> Result<()> {
        local.min_batch_index = partition.min_batch_index;
        self.add_local_batch(global, local)?;
        if let Some(manager) = &global.batch.memory_manager {
            manager.update_min_batch_index(partition.min_batch_index);
        }
        local.batch_index = partition.batch_index;
        Ok(())
    }

    fn combine(&self, ctx: &ExecutionContext, global: &CopyGlobal, mut local: CopyLocal) -> Result<()> {
        if self.batch {
            global
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .rows_copied += local.rows_copied;
            self.add_local_batch(global, &mut local)?;
            global
                .batch
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .any_finished = true;
            if let Some(manager) = &global.batch.memory_manager {
                manager.update_min_batch_index(ctx.partition_info.min_batch_index);
            }
            while self.execute_batch_task(global)? {}
            self.flush_batch_data(global)?;
            if let Some(manager) = &global.batch.memory_manager {
                manager.unblock_tasks();
            }
            return Ok(());
        }
        if self.options.partition_output {
            global
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .rows_copied += local.rows_copied;
            let partitioned = global
                .partitioned
                .as_ref()
                .ok_or_else(|| Error::internal("partitioned COPY without its state"))?;
            return partitioned.combine(self, ctx, global, &mut local.partitioned);
        }
        if local.rows_copied == 0 {
            return Ok(());
        }
        global
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .rows_copied += local.rows_copied;
        if self.options.per_thread_output {
            if let Some(batch) = local.batch.take() {
                self.prepare_and_flush(
                    global,
                    FileTarget::Local(&mut local.file),
                    batch,
                    "PhysicalCopyToFile",
                )?;
            }
            if let Some(file) = local.file.take() {
                let mut inner = global.inner.lock().unwrap_or_else(PoisonError::into_inner);
                self.finish_file(&mut inner, &file)?;
            }
            return Ok(());
        }
        let Some(mut batch) = local.batch.take() else {
            return Ok(());
        };
        batch.finish_append();
        let to_flush = {
            let mut last_batch = global.last_batch.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(mut last) = last_batch.take() {
                let count = (last.count() + batch.count()) as u64;
                let bytes = (last.collection.size_in_bytes() + batch.collection.size_in_bytes()) as u64;
                if BatchAnalyzer::new(
                    count,
                    bytes,
                    self.options.batch_size,
                    self.options.batch_size_bytes,
                )
                .meets_flush_criteria()
                {
                    // Combining overshoots: the larger is written now, the smaller kept.
                    let (small, large) = if batch.count() < last.count() {
                        (batch, last)
                    } else {
                        (last, batch)
                    };
                    *last_batch = Some(small);
                    Some(large)
                } else {
                    last.combine(batch)?;
                    *last_batch = Some(last);
                    None
                }
            } else {
                *last_batch = Some(batch);
                None
            }
        };
        if let Some(batch) = to_flush {
            self.prepare_and_flush(global, FileTarget::Global, batch, "PhysicalCopyToFile")?;
        }
        Ok(())
    }

    fn finalize(&self, ctx: &ExecutionContext, global: &mut CopyGlobal) -> Result<SinkFinalize> {
        if self.batch {
            let pending = {
                let state = global
                    .batch
                    .state
                    .get_mut()
                    .unwrap_or_else(PoisonError::into_inner);
                let mut state = std::mem::take(state);
                self.repartition_batches(&mut state, u64::MAX, true, &ctx.env.buffer_manager)?;
                let pending = state.tasks.len();
                *global
                    .batch
                    .state
                    .get_mut()
                    .unwrap_or_else(PoisonError::into_inner) = state;
                pending
            };
            if pending <= 1 {
                while self.execute_batch_task(global)? {}
                self.batch_final_flush(global)?;
            } else {
                // `ProcessRemainingBatchesEvent`: the remaining batches are prepared by
                // every thread in a finalize stage.
                global
                    .batch
                    .state
                    .get_mut()
                    .unwrap_or_else(PoisonError::into_inner)
                    .final_flush_pending = true;
            }
            return Ok(SinkFinalize::Ready);
        }
        if self.options.partition_output {
            let partitioned = global
                .partitioned
                .as_ref()
                .ok_or_else(|| Error::internal("partitioned COPY without its state"))?;
            partitioned.finalize();
            return Ok(SinkFinalize::Ready);
        }
        let last_batch = global
            .last_batch
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(batch) = last_batch {
            self.prepare_and_flush(global, FileTarget::Global, batch, "PhysicalCopyToFile")?;
        }
        let inner = global.inner.get_mut().unwrap_or_else(PoisonError::into_inner);
        if self.options.per_thread_output && inner.rows_copied == 0 {
            // No rows from the source: the schema goes to a file.
            let file = self.create_file_state(inner)?;
            self.finish_file(inner, &file)?;
        }
        self.finish_single_file(inner)?;
        inner.finalized = true;
        Ok(SinkFinalize::Ready)
    }

    fn finalize_tasks(&self, ctx: &ExecutionContext, global: &CopyGlobal) -> Result<usize> {
        if let Some(partitioned) = &global.partitioned {
            let tasks = partitioned.finalize_tasks(self, ctx, global)?;
            if tasks == 0 {
                let returned = partitioned.returned_files()?;
                let mut inner = global.inner.lock().unwrap_or_else(PoisonError::into_inner);
                inner.drain_files()?;
                inner.reorder_files(&returned);
                inner.finalized = true;
            }
            return Ok(tasks);
        }
        if !self.batch {
            return Ok(0);
        }
        let (pending, tasks) = {
            let mut state = global.batch.state.lock().unwrap_or_else(PoisonError::into_inner);
            let pending = std::mem::replace(&mut state.final_flush_pending, false);
            (pending, state.tasks.len())
        };
        if !pending {
            return Ok(0);
        }
        if tasks == 0 {
            self.batch_final_flush(global)?;
            return Ok(0);
        }
        // Run the stage; the final flush follows when it is done.
        global
            .batch
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .final_flush_pending = true;
        Ok(tasks.clamp(1, 64))
    }

    fn execute_finalize_task(&self, ctx: &ExecutionContext, global: &CopyGlobal, _: usize) -> Result<()> {
        if let Some(partitioned) = &global.partitioned {
            return partitioned.execute_finalize_task(self, ctx, global);
        }
        while self.execute_batch_task(global)? {
            self.flush_batch_data(global)?;
        }
        Ok(())
    }
}

impl Source for PhysicalCopyToFile {
    type Global = (SinkState, AtomicUsize);
    type Local = ();

    fn global_source_state(&self, _: &ExecutionContext, sink: Option<&SinkState>) -> Result<Self::Global> {
        let sink = sink.ok_or_else(|| Error::internal("copy source requires its sink state"))?;
        Ok((Arc::clone(sink), AtomicUsize::new(0)))
    }

    fn local_source_state(&self, _: &ExecutionContext, _: &Self::Global) -> Result<()> {
        Ok(())
    }

    fn get_data(
        &self,
        _: &ExecutionContext,
        chunk: &mut DataChunk,
        (sink, done): &Self::Global,
        (): &mut (),
    ) -> Result<SourceResult> {
        let global = sink
            .downcast_ref::<CopyGlobal>()
            .ok_or_else(|| Error::internal("copy sink state has the wrong type"))?;
        if self.options.return_type.base() == CopyFunctionReturnType::WrittenFileStatistics {
            let inner = global.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if done.load(Ordering::Relaxed) == usize::MAX {
                chunk.set_columns(Vec::new(), 0);
                return Ok(SourceResult::Finished);
            }
            let result = self.return_statistics(&inner, chunk, done)?;
            if result == SourceResult::Finished {
                done.store(usize::MAX, Ordering::Relaxed);
            }
            return Ok(result);
        }
        if done.swap(1, Ordering::Relaxed) == 1 {
            chunk.set_columns(Vec::new(), 0);
            return Ok(SourceResult::Finished);
        }
        let inner = global.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let count = Value::bigint(i64::try_from(inner.rows_copied).unwrap_or(i64::MAX));
        let mut columns = vec![Vector::constant(&count)?];
        if self.options.return_type.base() == CopyFunctionReturnType::ChangedRowsAndFileList {
            let files = inner
                .written_files
                .iter()
                .map(|file| Value::try_varchar(&self.returned_path(&file.path)))
                .collect::<Result<_>>()?;
            columns.push(Vector::constant(&Value::list(LogicalType::VARCHAR, files))?);
        }
        if self.options.return_type.returns_column_types() {
            columns.push(Vector::constant(&self.column_types_value()?)?);
        }
        let mut flat = Vec::with_capacity(columns.len());
        for column in columns {
            flat.push(column.flattened(1));
        }
        chunk.set_columns(flat, 1);
        Ok(SourceResult::Finished)
    }
}
