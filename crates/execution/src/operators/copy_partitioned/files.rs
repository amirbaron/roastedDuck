//! The files of a partitioned copy (DuckDB's `PartitionWriteManager` and
//! `PartitionFileRequestBuilder`): which partitions have an open file, where the files go and
//! what they are called.
//!
//! Threads write different partitions at the same time. The manager's lock covers only the
//! bookkeeping: a partition's file is opened, rotated and written under the lock of that
//! partition ([`PartitionWrite::file`]). Locks are taken in the order partition, manager,
//! copy.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use roastedduck_common::{ByteString, Error, Result};
use roastedduck_planner::operator::CopyOverwriteMode;
use roastedduck_types::{DataChunk, LogicalType, Value, Vector};

use super::key::{PartitionKey, sort_partitions};
use super::{CopyRun, lock};
use crate::expression_executor::ExpressionExecutor;
use crate::operators::copy_batch::BatchAnalyzer;
use crate::operators::copy_to_file::{CopyInner, OpenFile, PhysicalCopyToFile, Prepared, io_error};

/// Why a partition gets a new file (`FileCreationReason`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileCreationReason {
    First,
    SortedRunBoundary,
    Rotation,
}

/// What a partition writes to (`PartitionWriteInfo`). A clone of its `Arc` outside the
/// manager is a lease (`PartitionWriteLease`): it keeps the partition's file from being
/// completed to make room for another.
#[derive(Debug, Default)]
pub(super) struct PartitionWrite {
    file: Mutex<Option<OpenFile>>,
}

#[derive(Debug)]
struct ActiveWrite {
    /// Counts up, so that the file of the partition first written is completed first.
    sequence: u64,
    write: Arc<PartitionWrite>,
}

#[derive(Debug, Default)]
struct Writes {
    active: HashMap<PartitionKey, ActiveWrite>,
    next_sequence: u64,
    /// The offset of each partition's file (`previous_partitions`).
    previous_partitions: HashMap<PartitionKey, u64>,
    /// The next file offset without per-partition directories (`global_offset`).
    global_offset: u64,
    /// The directory of each partition and the partition of each directory
    /// (`partition_directories`, `directory_partitions`).
    partition_directories: HashMap<PartitionKey, ByteString>,
    directory_partitions: HashMap<ByteString, PartitionKey>,
    /// The files the copy returns, by their index in the order they were opened.
    returned: Vec<(PartitionKey, usize)>,
}

/// See the module documentation.
#[derive(Debug)]
pub(super) struct PartitionFiles {
    writes: Mutex<Writes>,
    max_open_files: usize,
}

/// Where a partition's files go (`PartitionFileRequest`).
struct Directory {
    path: ByteString,
    /// The directories to create, parents first.
    directories: Vec<ByteString>,
    /// The path below the COPY target that `PARTITION_PATH` gave.
    relative: Option<ByteString>,
}

impl PartitionFiles {
    pub(super) fn new(max_open_files: u64) -> Self {
        Self {
            writes: Mutex::default(),
            max_open_files: usize::try_from(max_open_files.max(1)).unwrap_or(usize::MAX),
        }
    }

    /// Drops the open writers, so that a failed copy can remove its files.
    pub(super) fn release(&self) {
        lock(&self.writes).active.clear();
    }

    /// `PartitionWriteManager::Acquire`.
    pub(super) fn acquire(&self, key: &PartitionKey) -> Arc<PartitionWrite> {
        let mut writes = lock(&self.writes);
        if let Some(active) = writes.active.get(key) {
            return Arc::clone(&active.write);
        }
        let write = Arc::new(PartitionWrite::default());
        let sequence = writes.next_sequence;
        writes.next_sequence += 1;
        writes.active.insert(
            key.clone(),
            ActiveWrite {
                sequence,
                write: Arc::clone(&write),
            },
        );
        write
    }

    /// Opens the file of a partition that has none, as batches are prepared against the state
    /// of an open file.
    pub(super) fn open(&self, run: CopyRun<'_>, key: &PartitionKey, write: &PartitionWrite) -> Result<()> {
        self.request_file(run, key, &mut lock(&write.file), FileCreationReason::First)
    }

    /// Writes a prepared batch to the partition's file (`FlushPreparedPartitionBatch`),
    /// starting a new file if the batch begins a sorted run or the file reached a rotation
    /// limit.
    pub(super) fn write_batch(
        &self,
        run: CopyRun<'_>,
        key: &PartitionKey,
        write: &PartitionWrite,
        begins_run: bool,
        (analyzer, prepared): (BatchAnalyzer, Prepared),
    ) -> Result<()> {
        let mut file = lock(&write.file);
        if begins_run && !run.op.options.order_columns.is_empty() {
            // `EnsureFreshPartitionFileForSortedRun`.
            self.ensure_fresh_file(run, key, &mut file, FileCreationReason::SortedRunBoundary)?;
        }
        if run.op.options.rotates() {
            // `EnsureFreshPartitionFileForRotation`.
            self.ensure_fresh_file(run, key, &mut file, FileCreationReason::Rotation)?;
        }
        self.request_file(run, key, &mut file, FileCreationReason::First)?;
        let file = file
            .as_mut()
            .ok_or_else(|| Error::internal("partition without an open file"))?;
        run.op.write_to_file(run.global, file, analyzer, prepared)
    }

    /// `EnsureFreshPartitionFile`: a file that holds a batch already is completed and
    /// another one opened.
    fn ensure_fresh_file(
        &self,
        run: CopyRun<'_>,
        key: &PartitionKey,
        file: &mut Option<OpenFile>,
        reason: FileCreationReason,
    ) -> Result<()> {
        let Some(current) = file.as_ref() else {
            return Ok(());
        };
        let fresh = match reason {
            FileCreationReason::SortedRunBoundary => current.num_batches > 0,
            FileCreationReason::Rotation => run.op.rotate_now(current)?,
            FileCreationReason::First => false,
        };
        if !fresh {
            return Ok(());
        }
        let old = file.take();
        self.request_file(run, key, file, reason)?;
        if let Some(old) = old {
            run.op.finish_file(&mut lock(&run.global.inner), &old)?;
        }
        Ok(())
    }

    /// `TryFinalizePartitionWrite`: completes the file of a partition that gets no more rows.
    pub(super) fn finish_partition(&self, run: CopyRun<'_>, key: &PartitionKey) -> Result<()> {
        let finished = {
            let mut writes = lock(&self.writes);
            if writes
                .active
                .get(key)
                .is_none_or(|active| Arc::strong_count(&active.write) > 1)
            {
                return Ok(());
            }
            Self::deactivate(&mut writes, run.op, key)
        };
        Self::finish_write(run, finished)
    }

    /// `FinalizeActiveWrites`: completes every open file, in the order they were first
    /// written.
    pub(super) fn finish_all(&self, run: CopyRun<'_>) -> Result<()> {
        let mut active: Vec<ActiveWrite> = std::mem::take(&mut lock(&self.writes).active)
            .into_values()
            .collect();
        active.sort_unstable_by_key(|active| active.sequence);
        for active in active {
            Self::finish_write(run, Some(active.write))?;
        }
        Ok(())
    }

    /// The files the copy returns, in the order of their partitions: threads open them in no
    /// particular order.
    pub(super) fn returned_files(&self) -> Result<Vec<usize>> {
        let mut returned = std::mem::take(&mut lock(&self.writes).returned);
        returned.sort_unstable_by_key(|&(_, index)| index);
        sort_partitions(&mut returned, |(key, _)| key)?;
        Ok(returned.into_iter().map(|(_, index)| index).collect())
    }

    /// Takes a partition out of the active ones; its next file gets the next number
    /// (`TakeInactiveFileStateLocked`).
    fn deactivate(
        writes: &mut Writes,
        op: &PhysicalCopyToFile,
        key: &PartitionKey,
    ) -> Option<Arc<PartitionWrite>> {
        let (key, active) = writes.active.remove_entry(key)?;
        if per_partition_offsets(op) {
            *writes.previous_partitions.entry(key).or_insert(0) += 1;
        }
        Some(active.write)
    }

    fn finish_write(run: CopyRun<'_>, write: Option<Arc<PartitionWrite>>) -> Result<()> {
        let file = write.and_then(|write| lock(&write.file).take());
        match file {
            Some(file) => run.op.finish_file(&mut lock(&run.global.inner), &file),
            None => Ok(()),
        }
    }

    /// `ClaimDirectory`: two partitions may not share the directory `PARTITION_PATH` gives.
    fn claim_directory(
        writes: &mut Writes,
        op: &PhysicalCopyToFile,
        key: &PartitionKey,
        relative: ByteString,
    ) -> Result<()> {
        if writes.partition_directories.get(key) == Some(&relative) {
            return Ok(());
        }
        if let Some(owner) = writes.directory_partitions.get(&relative) {
            return Err(Error::invalid_input(roastedduck_common::byte_format!(
                "PARTITION_PATH puts partitions ({}) and ({}) in the same directory \"{relative}\"",
                partition_values_text(op, owner)?,
                partition_values_text(op, key)?
            )));
        }
        writes.directory_partitions.insert(relative.clone(), key.clone());
        writes.partition_directories.insert(key.clone(), relative);
        Ok(())
    }

    /// `ReserveFileState`: the number of the partition's next file, and the partition whose
    /// file is completed because too many are open.
    fn reserve_file(
        &self,
        op: &PhysicalCopyToFile,
        key: &PartitionKey,
        reason: FileCreationReason,
        relative: Option<ByteString>,
    ) -> Result<(u64, Option<Arc<PartitionWrite>>)> {
        let mut writes = lock(&self.writes);
        if let Some(relative) = relative {
            Self::claim_directory(&mut writes, op, key, relative)?;
        }
        let mut evicted = None;
        if writes.active.len() >= self.max_open_files {
            // Without a lease nobody holds the lock of the partition's file.
            let oldest = writes
                .active
                .iter()
                .filter(|(other, active)| {
                    *other != key
                        && Arc::strong_count(&active.write) == 1
                        && lock(&active.write.file).is_some()
                })
                .min_by_key(|(_, active)| active.sequence)
                .map(|(other, _)| other.clone());
            if let Some(oldest) = oldest {
                evicted = Self::deactivate(&mut writes, op, &oldest);
            }
        }
        let offset = if per_partition_offsets(op) {
            if reason != FileCreationReason::First {
                *writes.previous_partitions.entry(key.clone()).or_insert(0) += 1;
            }
            writes.previous_partitions.get(key).copied().unwrap_or(0)
        } else {
            let offset = writes.global_offset;
            writes.global_offset += 1;
            offset
        };
        Ok((offset, evicted))
    }

    /// `RequestPartitionFileState`: opens the partition's file if it has none.
    fn request_file(
        &self,
        run: CopyRun<'_>,
        key: &PartitionKey,
        file: &mut Option<OpenFile>,
        reason: FileCreationReason,
    ) -> Result<()> {
        if file.is_some() {
            return Ok(());
        }
        let op = run.op;
        // Evaluating the partition path can throw, so it comes before reserving anything.
        let Directory {
            path: directory,
            directories,
            relative,
        } = build_directory(op, key)?;
        let (offset, evicted) = self.reserve_file(op, key, reason, relative)?;
        Self::finish_write(run, evicted)?;
        let partition_keys = partition_keys(op, key)?;
        let mut inner = lock(&run.global.inner);
        for directory in &directories {
            create_directory(&mut inner, directory)?;
        }
        let create_filename = || {
            op.options
                .filename_pattern
                .create_filename(&directory, &op.options.file_extension, offset)
        };
        let mut path = create_filename()?;
        if op.options.overwrite_mode == CopyOverwriteMode::Append {
            while roastedduck_function::file_system::native_path(&path)?.exists() {
                if !op.options.filename_pattern.has_uuid() {
                    return Err(Error::internal(
                        "CopyOverwriteMode::COPY_APPEND without {uuid} - and file exists",
                    ));
                }
                path = create_filename()?;
            }
        }
        let opened = op.open_file(&mut inner, path, partition_keys)?;
        drop(inner);
        if let Some(index) = opened.file {
            lock(&self.writes).returned.push((key.clone(), index));
        }
        *file = Some(opened);
        Ok(())
    }
}

/// `UsePerPartitionFileOffsets`: every partition has a directory of its own.
fn per_partition_offsets(op: &PhysicalCopyToFile) -> bool {
    op.options.hive_file_pattern || op.options.partition_path.is_some()
}

/// The partition's values as text, a MAP(VARCHAR, VARCHAR) (`partition_keys`).
fn partition_keys(op: &PhysicalCopyToFile, key: &PartitionKey) -> Result<Value> {
    if op.options.partition_columns.is_empty() {
        return Ok(Value::default());
    }
    let mut entries = Vec::with_capacity(key.values.len());
    for (column, value) in op.options.partition_columns.iter().zip(&key.values) {
        let text = if value.is_null() {
            Value::null(LogicalType::VARCHAR)
        } else {
            Value::varchar(value.to_varchar()?)
        };
        entries.push((Value::try_varchar(&op.options.names[*column])?, text));
    }
    Ok(Value::map(LogicalType::VARCHAR, LogicalType::VARCHAR, entries))
}

/// `e.g. "year=2024, month=NULL"` (`PartitionValuesToString`).
fn partition_values_text(op: &PhysicalCopyToFile, key: &PartitionKey) -> Result<String> {
    let mut result = String::new();
    for (i, (column, value)) in op.options.partition_columns.iter().zip(&key.values).enumerate() {
        if i > 0 {
            result.push_str(", ");
        }
        let text = if value.is_null() {
            "NULL".to_owned()
        } else {
            value.to_varchar()?
        };
        result.push_str(&String::from_utf8_lossy(&op.options.names[*column]));
        result.push('=');
        result.push_str(&text);
    }
    Ok(result)
}

/// `BuildDirectory`: where the partition's files go, below the COPY target.
fn build_directory(op: &PhysicalCopyToFile, key: &PartitionKey) -> Result<Directory> {
    let mut path = op.trimmed_path();
    let mut directories = Vec::new();
    if op.options.partition_path.is_some() {
        let components = partition_path_components(op, key)?;
        for component in &components {
            path = roastedduck_common::path::join_path(&path, component)?.into();
            directories.push(path.clone());
        }
        return Ok(Directory {
            path,
            directories,
            relative: Some(ByteString::join(&components, b"/")),
        });
    }
    if op.options.hive_file_pattern {
        for (column, value) in op.options.partition_columns.iter().zip(&key.values) {
            let component = roastedduck_functions::scalar::string::path_join::hive_partition_component_bytes(
                &op.options.names[*column],
                value,
            )?;
            path = roastedduck_common::path::join_path(&path, component.as_ref())?.into();
            directories.push(path.clone());
        }
    }
    Ok(Directory {
        path,
        directories,
        relative: None,
    })
}

/// The components of the path `PARTITION_PATH` gives a partition.
fn partition_path_components(op: &PhysicalCopyToFile, key: &PartitionKey) -> Result<Vec<ByteString>> {
    let expression = op
        .options
        .partition_path
        .clone()
        .ok_or_else(|| Error::internal("partition without a PARTITION_PATH"))?;
    let mut columns = Vec::with_capacity(key.values.len());
    for (value, &column) in key.values.iter().zip(&op.options.partition_columns) {
        let mut vector = Vector::flat(op.options.expected_types[column].clone(), 1);
        vector.set_value(0, value)?;
        columns.push(vector);
    }
    let mut output = DataChunk::default();
    ExpressionExecutor::new(vec![expression]).execute(&DataChunk::new(columns, 1), &mut output)?;
    let value = output.column(0).get_value(0);
    if value.is_null() {
        return Err(Error::invalid_input(format!(
            "PARTITION_PATH evaluated to NULL for partition {}",
            partition_values_text(op, key)?
        )));
    }
    let relative = value.to_varchar_bytes()?;
    if relative.starts_with(b"/") || roastedduck_function::file_system::is_remote_file(&relative) {
        return Err(Error::invalid_input(roastedduck_common::byte_format!(
            "PARTITION_PATH must be relative to the COPY target, but got \"{relative}\""
        )));
    }
    let mut components = Vec::new();
    for component in relative.split(|&byte| byte == b'/' || byte == b'\\') {
        if component.is_empty() || component == b"." {
            continue;
        }
        if component == b".." {
            return Err(Error::invalid_input(roastedduck_common::byte_format!(
                "PARTITION_PATH cannot contain \"..\", but got \"{relative}\""
            )));
        }
        components.push(ByteString::from(component));
    }
    if components.is_empty() {
        return Err(Error::invalid_input(format!(
            "PARTITION_PATH evaluated to an empty path for partition {}",
            partition_values_text(op, key)?
        )));
    }
    Ok(components)
}

/// Creates a directory once (`CopyDirectoryManager::EnsureDirectory`).
fn create_directory(inner: &mut CopyInner, path: &ByteString) -> Result<()> {
    if inner.seen_directories.contains(path) {
        return Ok(());
    }
    if let Some(fs) = roastedduck_function::registered_files::lookup(path) {
        if !fs.is_dir(path)? {
            fs.mkdir(path)?;
        }
    } else {
        let native = roastedduck_function::file_system::native_path(path)?;
        if !native.is_dir() {
            // Every prefix comes before, so a successful mkdir tells precisely which
            // directories this statement owns.
            match std::fs::create_dir(&native) {
                Ok(()) => inner.owned_directories.push(native),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && native.is_dir() => {}
                Err(error) => {
                    return Err(io_error(roastedduck_common::byte_format!(
                        "Failed to create directory \"{path}\": {error}"
                    )));
                }
            }
        }
    }
    inner.seen_directories.insert(path.clone());
    Ok(())
}
