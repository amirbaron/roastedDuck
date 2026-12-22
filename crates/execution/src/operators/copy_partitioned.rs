//! `COPY ... TO` with `PARTITION_BY` or `ORDER_BY` (DuckDB 2.0.1's `PartitionedCopy` in
//! `physical_copy_to_file.cpp`).
//!
//! The input is buffered in flush generations: a generation is written once a sinking thread
//! has appended `partitioned_write_flush_threshold` rows more than at the last check and the
//! partitions are dense enough (rows per distinct partition at least twice the threshold;
//! `PartitionedCopyState::ShouldInitiateFlush`), and at the end. A generation is split by
//! partition, each partition sorted by `ORDER_BY`. A partition with at least a threshold of
//! rows in the generation is cut into planned batches (`PartitionedCopyHashGroup::Plan`) and
//! written as a run; a smaller one is buffered across generations (`DelayedPartitionBuffers`)
//! until it reaches the threshold or the copy ends. Each run of an ordered copy starts a new
//! file (`EnsureFreshPartitionFileForSortedRun`), as does reaching a rotation limit. Files are
//! named per partition directory (hive `col=value` components or `PARTITION_PATH`), numbered
//! per partition, and at most `partitioned_write_max_open_files` stay open.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use roastedduck_buffer::BufferManager;
use roastedduck_common::{ByteString, Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_planner::operator::CopyOverwriteMode;
use roastedduck_types::kernels::scatter;
use roastedduck_types::{DataChunk, LogicalType, SelectionVector, Value, Vector};

use super::copy_batch::{BatchAnalyzer, CopyBatchSlicer};
use super::copy_to_file::{CopyGlobal, FileTarget, OpenFile, PhysicalCopyToFile, RawBatch, io_error};
use crate::ExecutionContext;
use crate::expression_executor::ExpressionExecutor;

/// The values of a partition, compared by their text with NULLs equal (`VectorOfValuesEquality`).
#[derive(Clone, Debug)]
struct PartitionKey {
    text: Vec<Option<ByteString>>,
    values: Vec<Value>,
}

impl PartitionKey {
    fn new(values: Vec<Value>) -> Result<Self> {
        let text = values
            .iter()
            .map(|value| {
                if value.is_null() {
                    Ok(None)
                } else {
                    value.to_varchar_bytes().map(Some)
                }
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { text, values })
    }

    /// `VectorOfValuesLess` (`DistinctLessThan`: NULL after every value).
    fn compare(&self, other: &Self) -> Result<Ordering> {
        for (left, right) in self.values.iter().zip(&other.values) {
            let (lhs, rhs) = (Vector::constant(left)?, Vector::constant(right)?);
            let ordering = roastedduck_row::compare_values(&lhs, 0, &rhs, 0)?;
            if ordering.is_ne() {
                return Ok(ordering);
            }
        }
        Ok(self.values.len().cmp(&other.values.len()))
    }
}

impl PartialEq for PartitionKey {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
    }
}

impl Eq for PartitionKey {}

impl std::hash::Hash for PartitionKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.text.hash(state);
    }
}

/// The rows of one flush generation (`PartitionedCopyState`).
#[derive(Debug)]
struct Generation {
    id: u64,
    rows: RawBatch,
    /// `next_flush_check`.
    next_flush_check: u64,
    /// The distinct partitions and rows seen (the `HyperLogLog`'s counts).
    partitions: std::collections::HashSet<PartitionKey>,
    total: u64,
}

/// What a partition writes to (`PartitionWriteInfo`).
#[derive(Debug, Default)]
struct PartitionWrite {
    file: Option<OpenFile>,
}

/// The mutable state of a partitioned copy.
#[derive(Debug, Default)]
struct PartitionedState {
    generation: Option<Generation>,
    next_generation: u64,
    /// Partitions buffered across generations (`DelayedPartitionBuffers`), in arrival order.
    delayed: Vec<(PartitionKey, RawBatch)>,
    /// The partitions with a file state (`PartitionWriteManager::active_writes`), in the order
    /// they were first written.
    writes: Vec<(PartitionKey, PartitionWrite)>,
    /// The offset of each partition's file (`previous_partitions`).
    previous_partitions: HashMap<PartitionKey, u64>,
    /// The next file offset without per-partition directories (`global_offset`).
    global_offset: u64,
    /// The directory of each partition and the partition of each directory
    /// (`partition_directories`, `directory_partitions`).
    partition_directories: HashMap<PartitionKey, ByteString>,
    directory_partitions: HashMap<ByteString, PartitionKey>,
}

/// One thread's part of a partitioned copy (`PartitionedCopyLocalState`).
#[derive(Debug, Default)]
pub struct PartitionedLocal {
    generation: Option<u64>,
    append_count: u64,
}

/// The state of a partitioned copy (`PartitionedCopy`).
#[derive(Debug)]
pub struct PartitionedCopy {
    state: Mutex<PartitionedState>,
    /// The columns written (`write_columns`) and their types (`write_types`).
    write_columns: Vec<usize>,
    write_types: Vec<LogicalType>,
    raw_types: Vec<LogicalType>,
    flush_threshold: u64,
    max_open_files: u64,
    buffer_manager: BufferManager,
}

/// Why a partition gets a new file (`FileCreationReason`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileCreationReason {
    First,
    SortedRunBoundary,
    Rotation,
}

impl PartitionedCopy {
    #[allow(clippy::unnecessary_wraps, reason = "the sink states' constructors are fallible")]
    pub(super) fn new(op: &PhysicalCopyToFile, ctx: &ExecutionContext) -> Result<Self> {
        let options = &op.options;
        let mut write_columns = Vec::new();
        let mut write_types = Vec::new();
        for (index, ty) in options.expected_types.iter().enumerate() {
            if options.write_partition_columns || !options.partition_columns.contains(&index) {
                write_columns.push(index);
                write_types.push(ty.clone());
            }
        }
        Ok(Self {
            state: Mutex::new(PartitionedState::default()),
            write_columns,
            write_types,
            raw_types: options.expected_types.clone(),
            flush_threshold: options.partitioned_write_flush_threshold.max(1),
            max_open_files: options.partitioned_write_max_open_files.max(1),
            buffer_manager: ctx.env.buffer_manager.clone(),
        })
    }

    /// Drops the open writers, so that a failed copy can remove its files.
    pub(super) fn release_files(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        state.writes.clear();
    }

    fn new_batch(&self, types: &[LogicalType]) -> Result<RawBatch> {
        RawBatch::new(self.buffer_manager.clone(), types.to_vec())
    }

    /// The partition values of row `row` of `chunk`.
    fn partition_key(op: &PhysicalCopyToFile, chunk: &DataChunk, row: usize) -> Result<PartitionKey> {
        PartitionKey::new(
            op.options
                .partition_columns
                .iter()
                .map(|&column| chunk.column(column).get_value(row))
                .collect(),
        )
    }

    /// `PartitionedCopy::Sink`.
    pub(super) fn sink(
        &self,
        op: &PhysicalCopyToFile,
        ctx: &ExecutionContext,
        global: &CopyGlobal,
        local: &mut PartitionedLocal,
        chunk: &DataChunk,
    ) -> Result<()> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.generation.is_none() {
            let id = state.next_generation;
            state.next_generation += 1;
            state.generation = Some(Generation {
                id,
                rows: self.new_batch(&self.raw_types)?,
                next_flush_check: self.flush_threshold,
                partitions: std::collections::HashSet::new(),
                total: 0,
            });
        }
        let generation = state
            .generation
            .as_mut()
            .ok_or_else(|| Error::internal("partitioned COPY without a generation"))?;
        if local.generation != Some(generation.id) {
            local.generation = Some(generation.id);
            local.append_count = 0;
        }
        generation.rows.append(chunk)?;
        if !op.options.partition_columns.is_empty() {
            for row in 0..chunk.len() {
                generation.partitions.insert(Self::partition_key(op, chunk, row)?);
            }
        }
        generation.total += chunk.len() as u64;
        local.append_count += chunk.len() as u64;
        // `ShouldInitiateFlush`.
        if local.append_count < generation.next_flush_check {
            return Ok(());
        }
        generation.next_flush_check += self.flush_threshold;
        let flush = op.options.partition_columns.is_empty() || {
            let unique = generation.partitions.len().max(1) as u64;
            generation.total / unique >= 2 * self.flush_threshold
        };
        if !flush {
            return Ok(());
        }
        let generation = state
            .generation
            .take()
            .ok_or_else(|| Error::internal("partitioned COPY lost its generation"))?;
        self.flush_generation(op, ctx, global, &mut state, generation, false)
    }

    /// `PartitionedCopy::Combine` / `FinishSink`: nothing is left in the thread.
    #[allow(
        clippy::unused_self,
        clippy::unnecessary_wraps,
        reason = "the same signature as the other COPY modes' combine"
    )]
    pub(super) fn combine(
        &self,
        _: &PhysicalCopyToFile,
        _: &ExecutionContext,
        _: &CopyGlobal,
        local: &mut PartitionedLocal,
    ) -> Result<()> {
        local.generation = None;
        local.append_count = 0;
        Ok(())
    }

    /// `PartitionedCopy::Finalize`: writes the last generation and the buffered partitions,
    /// then completes every file.
    pub(super) fn finalize(&self, op: &PhysicalCopyToFile, ctx: &ExecutionContext, global: &CopyGlobal) -> Result<()> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(generation) = state.generation.take() {
            self.flush_generation(op, ctx, global, &mut state, generation, true)?;
        }
        // `DrainDelayedPartitions`: in partition order.
        while let Some(index) = Self::next_delayed(&state.delayed)? {
            let (key, rows) = state.delayed.remove(index);
            self.flush_partition_collection(op, global, &mut state, &key, rows)?;
            self.try_finalize_partition_write(op, global, &mut state, &key)?;
        }
        // `FinalizeActiveWrites`.
        let writes = std::mem::take(&mut state.writes);
        let mut inner = global.inner.lock().unwrap_or_else(PoisonError::into_inner);
        for (_, write) in writes {
            if let Some(file) = write.file {
                op.finish_file(&mut inner, &file)?;
            }
        }
        Ok(())
    }

    /// `DelayedPartitionBuffers::TakeNext`: the smallest buffered partition.
    fn next_delayed(delayed: &[(PartitionKey, RawBatch)]) -> Result<Option<usize>> {
        let mut next: Option<usize> = None;
        for (index, (key, _)) in delayed.iter().enumerate() {
            match next {
                Some(best) if key.compare(&delayed[best].0)? != Ordering::Less => {}
                _ => next = Some(index),
            }
        }
        Ok(next)
    }

    /// Writes a generation: its partitions in order, each sorted, as planned runs or into the
    /// delayed buffers.
    fn flush_generation(
        &self,
        op: &PhysicalCopyToFile,
        ctx: &ExecutionContext,
        global: &CopyGlobal,
        state: &mut PartitionedState,
        mut generation: Generation,
        finalizing: bool,
    ) -> Result<()> {
        let _ = ctx;
        generation.rows.finish_append();
        let mut partitions = self.split_partitions(op, &generation.rows)?;
        drop(generation);
        // The order the groups are flushed in; DuckDB's hash bins give their own.
        let mut keys: Vec<(PartitionKey, RawBatch)> = Vec::with_capacity(partitions.len());
        for (key, rows) in partitions.drain(..) {
            keys.push((key, rows));
        }
        let mut sort_error = None;
        keys.sort_by(|a, b| {
            a.0.compare(&b.0).unwrap_or_else(|error| {
                sort_error.get_or_insert(error);
                Ordering::Equal
            })
        });
        if let Some(error) = sort_error {
            return Err(error);
        }
        for (key, mut rows) in keys {
            rows.finish_append();
            if !op.options.order_columns.is_empty() {
                rows = self.sort_rows(op, rows)?;
            }
            let has_delayed = state.delayed.iter().any(|(delayed, _)| *delayed == key);
            let count = rows.count() as u64;
            if count >= self.flush_threshold && !has_delayed {
                self.flush_planned_run(op, global, state, &key, &rows)?;
            } else {
                // `BufferOrTakeReadyPartition`.
                let ready = if let Some(index) = state.delayed.iter().position(|(delayed, _)| *delayed == key) {
                    let buffered = &mut state.delayed[index].1;
                    Self::append_rows(buffered, &rows)?;
                    buffered.finish_append();
                    buffered.count() as u64 >= self.flush_threshold
                } else {
                    let ready = count >= self.flush_threshold;
                    state.delayed.push((key.clone(), rows));
                    ready
                };
                if ready && let Some(index) = state.delayed.iter().position(|(delayed, _)| *delayed == key) {
                    let (key, rows) = state.delayed.remove(index);
                    self.flush_partition_collection(op, global, state, &key, rows)?;
                }
            }
            if finalizing {
                self.try_finalize_partition_write(op, global, state, &key)?;
            }
        }
        Ok(())
    }

    /// `TryFinalizePartitionWrite`: at the end, a partition without buffered rows is done.
    #[allow(clippy::unused_self, reason = "a step of the partitioned copy, as in C++")]
    fn try_finalize_partition_write(
        &self,
        op: &PhysicalCopyToFile,
        global: &CopyGlobal,
        state: &mut PartitionedState,
        key: &PartitionKey,
    ) -> Result<()> {
        if state.generation.is_some() || state.delayed.iter().any(|(delayed, _)| delayed == key) {
            return Ok(());
        }
        let Some(index) = state.writes.iter().position(|(write, _)| write == key) else {
            return Ok(());
        };
        let (key, write) = state.writes.remove(index);
        if Self::per_partition_offsets(op) {
            *state.previous_partitions.entry(key).or_insert(0) += 1;
        }
        if let Some(file) = write.file {
            let mut inner = global.inner.lock().unwrap_or_else(PoisonError::into_inner);
            op.finish_file(&mut inner, &file)?;
        }
        Ok(())
    }

    /// Appends the rows of `source` to `target`.
    fn append_rows(target: &mut RawBatch, source: &RawBatch) -> Result<()> {
        let mut scan = source.collection.initialize_scan();
        while let Some(chunk) = source.collection.scan(&mut scan)? {
            target.append(&chunk)?;
        }
        Ok(())
    }

    /// The rows of a generation by partition (one group per partition).
    fn split_partitions(&self, op: &PhysicalCopyToFile, rows: &RawBatch) -> Result<Vec<(PartitionKey, RawBatch)>> {
        let mut partitions: Vec<(PartitionKey, RawBatch)> = Vec::new();
        let mut index: HashMap<PartitionKey, usize> = HashMap::new();
        let mut scan = rows.collection.initialize_scan();
        while let Some(chunk) = rows.collection.scan(&mut scan)? {
            if op.options.partition_columns.is_empty() {
                if partitions.is_empty() {
                    partitions.push((PartitionKey::new(Vec::new())?, self.new_batch(&self.raw_types)?));
                }
                partitions[0].1.append(&chunk)?;
                continue;
            }
            let mut rows_per_key: Vec<(usize, Vec<u32>)> = Vec::new();
            let mut chunk_slots: HashMap<usize, usize> = HashMap::new();
            for row in 0..chunk.len() {
                let key = Self::partition_key(op, &chunk, row)?;
                let partition = if let Some(&partition) = index.get(&key) {
                    partition
                } else {
                    partitions.push((key.clone(), self.new_batch(&self.raw_types)?));
                    index.insert(key, partitions.len() - 1);
                    partitions.len() - 1
                };
                let slot = *chunk_slots.entry(partition).or_insert_with(|| {
                    rows_per_key.push((partition, Vec::new()));
                    rows_per_key.len() - 1
                });
                rows_per_key[slot].1.push(row as u32);
            }
            for (partition, selected) in rows_per_key {
                let count = selected.len();
                let sel = SelectionVector::new(selected);
                let columns: Vec<Vector> = chunk.columns().iter().map(|column| column.slice(&sel)).collect();
                partitions[partition].1.append(&DataChunk::new(columns, count))?;
            }
        }
        Ok(partitions)
    }

    /// Sorts the rows of a partition by `ORDER_BY` (`SortPartitionCollection`).
    fn sort_rows(&self, op: &PhysicalCopyToFile, mut rows: RawBatch) -> Result<RawBatch> {
        rows.finish_append();
        let expressions: Vec<roastedduck_planner::Expression> = op
            .options
            .order_columns
            .iter()
            .map(|order| order.expression.clone())
            .collect();
        let mut executor = ExpressionExecutor::new(expressions);
        let mut chunks = Vec::new();
        let mut keys: Vec<DataChunk> = Vec::new();
        let mut scan = rows.collection.initialize_scan();
        while let Some(chunk) = rows.collection.scan(&mut scan)? {
            let mut key = DataChunk::default();
            executor.execute(&chunk, &mut key)?;
            let flat: Vec<Vector> = key.columns().iter().map(|column| column.flattened(chunk.len())).collect();
            keys.push(DataChunk::new(flat, chunk.len()));
            chunks.push(chunk);
        }
        let mut formats = Vec::with_capacity(keys.len());
        for key in &keys {
            let mut columns = Vec::with_capacity(key.column_count());
            for column in key.columns() {
                columns.push(roastedduck_row::VectorFormat::new(column, key.len())?);
            }
            formats.push(columns);
        }
        let mut positions: Vec<(u32, u32)> = Vec::with_capacity(rows.count());
        for (chunk_index, chunk) in chunks.iter().enumerate() {
            for row in 0..chunk.len() {
                positions.push((chunk_index as u32, row as u32));
            }
        }
        let orders = &op.options.order_columns;
        positions.sort_by(|&(lc, lr), &(rc, rr)| {
            for (term, order) in orders.iter().enumerate() {
                let (lhs, rhs) = (&formats[lc as usize][term], &formats[rc as usize][term]);
                let (lnull, rnull) = (
                    roastedduck_row::format_row_is_null(lhs, lr as usize),
                    roastedduck_row::format_row_is_null(rhs, rr as usize),
                );
                let ordering = match (lnull, rnull) {
                    (true, true) => Ordering::Equal,
                    (true, false) => {
                        if order.nulls_first {
                            Ordering::Less
                        } else {
                            Ordering::Greater
                        }
                    }
                    (false, true) => {
                        if order.nulls_first {
                            Ordering::Greater
                        } else {
                            Ordering::Less
                        }
                    }
                    (false, false) => {
                        let ordering = roastedduck_row::compare_format_rows(lhs, lr as usize, rhs, rr as usize);
                        if order.descending { ordering.reverse() } else { ordering }
                    }
                };
                if ordering.is_ne() {
                    return ordering;
                }
            }
            Ordering::Equal
        });
        drop(formats);
        let mut sorted = self.new_batch(&self.raw_types)?;
        for run in positions.chunks(STANDARD_VECTOR_SIZE) {
            // Gather the run chunk by chunk, keeping the sorted order.
            let mut columns: Vec<Vector> = self
                .raw_types
                .iter()
                .map(|ty| Vector::flat(ty.clone(), run.len()))
                .collect();
            // The rows of one source chunk are gathered together.
            let mut out_rows: Vec<u32> = (0..).take(run.len()).collect();
            out_rows.sort_by_key(|&out_row| run[out_row as usize].0);
            for part in out_rows.chunk_by(|&a, &b| run[a as usize].0 == run[b as usize].0) {
                let chunk = &chunks[run[part[0] as usize].0 as usize];
                let rows: Vec<u32> = part.iter().map(|&out_row| run[out_row as usize].1).collect();
                let rows = SelectionVector::new(rows);
                for (column, source) in columns.iter_mut().zip(chunk.columns()) {
                    scatter(&source.slice(&rows), column, part)?;
                }
            }
            sorted.append(&DataChunk::new(columns, run.len()))?;
        }
        sorted.finish_append();
        Ok(sorted)
    }

    /// The written columns of a chunk of raw rows (`ProjectToWriteColumns`).
    fn project(&self, chunk: &DataChunk) -> DataChunk {
        DataChunk::new(
            self.write_columns
                .iter()
                .map(|&column| chunk.column(column).clone())
                .collect(),
            chunk.len(),
        )
    }

    /// `PartitionedCopyHashGroup::Plan` and the PREPARE and FLUSH stages for a partition with a
    /// threshold of rows: its rows cut into batches by the row and byte limits, each batch a
    /// chunk-aligned run of rows, written as one sorted run.
    fn flush_planned_run(
        &self,
        op: &PhysicalCopyToFile,
        global: &CopyGlobal,
        state: &mut PartitionedState,
        key: &PartitionKey,
        rows: &RawBatch,
    ) -> Result<()> {
        let (batch_size, batch_size_bytes) = (op.options.batch_size, op.options.batch_size_bytes);
        let mut slicer = CopyBatchSlicer::new(&self.write_types, batch_size_bytes)?;
        let fixed_row_size = slicer.fixed_row_size();
        let mut batches: Vec<RawBatch> = Vec::new();
        let mut current = self.new_batch(&self.write_types)?;
        let mut batch_rows = 0u64;
        let mut batch_bytes = 0u64;
        let limit_reached = |rows: u64, bytes: u64| {
            BatchAnalyzer::new(rows, bytes, batch_size, batch_size_bytes).meets_flush_criteria()
        };
        let mut scan = rows.collection.initialize_scan();
        while let Some(chunk) = rows.collection.scan(&mut scan)? {
            let chunk = self.project(&chunk);
            let chunk_rows = chunk.len();
            if chunk_rows == 0 {
                continue;
            }
            let row_sizes: Option<Vec<usize>> = if batch_size_bytes.is_some() {
                Some(match fixed_row_size {
                    Some(size) => vec![size; chunk_rows],
                    None => slicer.compute_row_sizes(&chunk)?.to_vec(),
                })
            } else {
                None
            };
            let chunk_bytes: u64 = row_sizes.as_ref().map_or(0, |sizes| sizes.iter().map(|&s| s as u64).sum());
            let mut row = 0;
            while row < chunk_rows {
                let run_rows = chunk_rows - row;
                let crosses = batch_size_bytes.is_some_and(|limit| {
                    run_rows > 1 && batch_bytes + chunk_bytes * run_rows as u64 / chunk_rows as u64 >= limit
                });
                let start = row;
                if crosses && let Some(sizes) = &row_sizes {
                    // Take rows by their size until a limit is reached.
                    while row < chunk_rows {
                        batch_bytes += sizes[row] as u64;
                        batch_rows += 1;
                        row += 1;
                        if limit_reached(batch_rows, batch_bytes) {
                            break;
                        }
                    }
                } else {
                    batch_rows += run_rows as u64;
                    batch_bytes += chunk_bytes * run_rows as u64 / chunk_rows as u64;
                    row = chunk_rows;
                }
                Self::append_range(&mut current, &chunk, start, row)?;
                if limit_reached(batch_rows, batch_bytes) {
                    current.finish_append();
                    batches.push(std::mem::replace(&mut current, self.new_batch(&self.write_types)?));
                    batch_rows = 0;
                    batch_bytes = 0;
                }
            }
        }
        if batch_rows > 0 {
            current.finish_append();
            batches.push(current);
        }
        if batches.is_empty() {
            return Ok(());
        }
        // `FlushPreparedPartitionRun`.
        self.ensure_fresh_file_for_sorted_run(op, global, state, key)?;
        for batch in batches {
            self.ensure_fresh_file_for_rotation(op, global, state, key)?;
            self.flush_partition_batch(op, global, state, key, batch)?;
        }
        Ok(())
    }

    /// Appends rows `[start, end)` of `chunk` to `batch`.
    fn append_range(batch: &mut RawBatch, chunk: &DataChunk, start: usize, end: usize) -> Result<()> {
        if start == 0 && end == chunk.len() {
            return batch.append(chunk);
        }
        let sel = SelectionVector::new((start as u32..end as u32).collect::<Vec<u32>>());
        let columns: Vec<Vector> = chunk.columns().iter().map(|column| column.slice(&sel)).collect();
        batch.append(&DataChunk::new(columns, end - start))
    }

    /// `FlushPartitionCollection` / `FlushDelayedPartitionRun`: the buffered rows of a
    /// partition, sorted again, re-batched with the slicer and written as one run.
    fn flush_partition_collection(
        &self,
        op: &PhysicalCopyToFile,
        global: &CopyGlobal,
        state: &mut PartitionedState,
        key: &PartitionKey,
        mut rows: RawBatch,
    ) -> Result<()> {
        rows.finish_append();
        if rows.count() == 0 {
            return Ok(());
        }
        if !op.options.order_columns.is_empty() {
            rows = self.sort_rows(op, rows)?;
        }
        self.ensure_fresh_file_for_sorted_run(op, global, state, key)?;
        let (batch_size, batch_size_bytes) = (op.options.batch_size, op.options.batch_size_bytes);
        let mut slicer = CopyBatchSlicer::new(&self.write_types, batch_size_bytes)?;
        let mut batch = self.new_batch(&self.write_types)?;
        let mut scan = rows.collection.initialize_scan();
        while let Some(chunk) = rows.collection.scan(&mut scan)? {
            let chunk = self.project(&chunk);
            let mut offset = 0;
            while offset < chunk.len() {
                let slice = slicer.slice(&chunk, &mut offset, batch.count(), batch.collection.size_in_bytes() as u64)?;
                batch.append(slice.as_ref().unwrap_or(&chunk))?;
                let analyzer = BatchAnalyzer::new(
                    batch.count() as u64,
                    batch.collection.size_in_bytes() as u64,
                    batch_size,
                    batch_size_bytes,
                );
                if analyzer.meets_flush_criteria() {
                    let full = std::mem::replace(&mut batch, self.new_batch(&self.write_types)?);
                    self.ensure_fresh_file_for_rotation(op, global, state, key)?;
                    self.flush_partition_batch(op, global, state, key, full)?;
                }
            }
        }
        batch.finish_append();
        if batch.count() > 0 {
            self.ensure_fresh_file_for_rotation(op, global, state, key)?;
            self.flush_partition_batch(op, global, state, key, batch)?;
        }
        Ok(())
    }

    /// Prepares a batch and writes it to the partition's file (`PreparePartitionBatch`,
    /// `FlushPreparedPartitionBatch`).
    fn flush_partition_batch(
        &self,
        op: &PhysicalCopyToFile,
        global: &CopyGlobal,
        state: &mut PartitionedState,
        key: &PartitionKey,
        batch: RawBatch,
    ) -> Result<()> {
        let index = self.request_partition_file(op, global, state, key, FileCreationReason::First)?;
        let file = state.writes[index]
            .1
            .file
            .as_mut()
            .ok_or_else(|| Error::internal("partition without an open file"))?;
        let mut batch = batch;
        batch.finish_append();
        let (analyzer, prepared) = op.prepare_batch(global, batch, FileTarget::Partition(file))?;
        let file = state.writes[index]
            .1
            .file
            .as_mut()
            .ok_or_else(|| Error::internal("partition without an open file"))?;
        op.flush_batch(global, FileTarget::Partition(file), analyzer, prepared, "PhysicalCopyToFile")
    }

    /// `EnsureFreshPartitionFileForSortedRun`: an ordered copy starts each sorted run in a
    /// new file, unless the current file holds no batch yet.
    fn ensure_fresh_file_for_sorted_run(
        &self,
        op: &PhysicalCopyToFile,
        global: &CopyGlobal,
        state: &mut PartitionedState,
        key: &PartitionKey,
    ) -> Result<()> {
        if op.options.order_columns.is_empty() {
            return Ok(());
        }
        self.ensure_fresh_file(op, global, state, key, FileCreationReason::SortedRunBoundary)
    }

    /// `EnsureFreshPartitionFileForRotation`.
    fn ensure_fresh_file_for_rotation(
        &self,
        op: &PhysicalCopyToFile,
        global: &CopyGlobal,
        state: &mut PartitionedState,
        key: &PartitionKey,
    ) -> Result<()> {
        if !op.options.rotates() {
            return Ok(());
        }
        self.ensure_fresh_file(op, global, state, key, FileCreationReason::Rotation)
    }

    /// `EnsureFreshPartitionFile`.
    fn ensure_fresh_file(
        &self,
        op: &PhysicalCopyToFile,
        global: &CopyGlobal,
        state: &mut PartitionedState,
        key: &PartitionKey,
        reason: FileCreationReason,
    ) -> Result<()> {
        let Some(index) = state.writes.iter().position(|(write, _)| write == key) else {
            return Ok(());
        };
        let Some(file) = state.writes[index].1.file.as_ref() else {
            return Ok(());
        };
        let fresh = match reason {
            FileCreationReason::SortedRunBoundary => file.num_batches > 0,
            FileCreationReason::Rotation => op.rotate_now(file)?,
            FileCreationReason::First => false,
        };
        if !fresh {
            return Ok(());
        }
        let old = state.writes[index].1.file.take();
        self.request_partition_file(op, global, state, key, reason)?;
        if let Some(old) = old {
            let mut inner = global.inner.lock().unwrap_or_else(PoisonError::into_inner);
            op.finish_file(&mut inner, &old)?;
        }
        Ok(())
    }

    /// `UsePerPartitionFileOffsets`: every partition has a directory of its own.
    fn per_partition_offsets(op: &PhysicalCopyToFile) -> bool {
        op.options.hive_file_pattern || op.options.partition_path.is_some()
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

    /// `BuildDirectory`: the partition's directory below the COPY target, its new directories
    /// and its path relative to the target.
    #[allow(clippy::unused_self, reason = "a step of the partitioned copy, as in C++")]
    fn build_directory(
        &self,
        op: &PhysicalCopyToFile,
        key: &PartitionKey,
    ) -> Result<(ByteString, Vec<ByteString>, Option<ByteString>)> {
        let mut path = op.trimmed_path();
        let mut directories = Vec::new();
        if let Some(expression) = &op.options.partition_path {
            let types: Vec<LogicalType> = op
                .options
                .partition_columns
                .iter()
                .map(|&column| op.options.expected_types[column].clone())
                .collect();
            let mut columns = Vec::with_capacity(key.values.len());
            for (value, ty) in key.values.iter().zip(&types) {
                let mut vector = Vector::flat(ty.clone(), 1);
                vector.set_value(0, value)?;
                columns.push(vector);
            }
            let input = DataChunk::new(columns, 1);
            let mut executor = ExpressionExecutor::new(vec![expression.clone()]);
            let mut output = DataChunk::default();
            executor.execute(&input, &mut output)?;
            let value = output.column(0).get_value(0);
            if value.is_null() {
                return Err(Error::invalid_input(format!(
                    "PARTITION_PATH evaluated to NULL for partition {}",
                    Self::partition_values_text(op, key)?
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
                path = roastedduck_common::path::join_path(&path, component)?.into();
                directories.push(path.clone());
            }
            if components.is_empty() {
                return Err(Error::invalid_input(format!(
                    "PARTITION_PATH evaluated to an empty path for partition {}",
                    Self::partition_values_text(op, key)?
                )));
            }
            let relative_path = ByteString::join(&components, b"/");
            return Ok((path, directories, Some(relative_path)));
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
        Ok((path, directories, None))
    }

    /// `RequestPartitionFileState`: opens the partition's file if it has none; returns the
    /// partition's index in `writes`.
    fn request_partition_file(
        &self,
        op: &PhysicalCopyToFile,
        global: &CopyGlobal,
        state: &mut PartitionedState,
        key: &PartitionKey,
        reason: FileCreationReason,
    ) -> Result<usize> {
        // `PartitionWriteManager::Acquire`.
        let index = if let Some(index) = state.writes.iter().position(|(write, _)| write == key) {
            index
        } else {
            state.writes.push((key.clone(), PartitionWrite::default()));
            state.writes.len() - 1
        };
        if state.writes[index].1.file.is_some() {
            return Ok(index);
        }
        let (directory, directories, relative) = self.build_directory(op, key)?;
        if let Some(relative) = relative {
            // `ClaimDirectory`.
            let claimed = state.partition_directories.get(key).is_some_and(|dir| *dir == relative);
            if !claimed {
                if let Some(owner) = state.directory_partitions.get(&relative) {
                    return Err(Error::invalid_input(roastedduck_common::byte_format!(
                        "PARTITION_PATH puts partitions ({}) and ({}) in the same directory \"{relative}\"",
                        Self::partition_values_text(op, owner)?,
                        Self::partition_values_text(op, key)?
                    )));
                }
                state.directory_partitions.insert(relative.clone(), key.clone());
                state.partition_directories.insert(key.clone(), relative);
            }
        }
        // `ReserveFileState`: evict an inactive file when too many are open.
        let mut index = index;
        if state.writes.len() as u64 >= self.max_open_files
            && let Some(evict) = state.writes.iter().position(|(write, entry)| write != key && entry.file.is_some())
        {
            let (evicted_key, evicted) = state.writes.remove(evict);
            if Self::per_partition_offsets(op) {
                *state.previous_partitions.entry(evicted_key).or_insert(0) += 1;
            }
            if let Some(file) = evicted.file {
                let mut inner = global.inner.lock().unwrap_or_else(PoisonError::into_inner);
                op.finish_file(&mut inner, &file)?;
            }
            if evict < index {
                index -= 1;
            }
        }
        let offset = if Self::per_partition_offsets(op) {
            if matches!(
                reason,
                FileCreationReason::SortedRunBoundary | FileCreationReason::Rotation
            ) {
                *state.previous_partitions.entry(key.clone()).or_insert(0) += 1;
            }
            state.previous_partitions.get(key).copied().unwrap_or(0)
        } else {
            let offset = state.global_offset;
            state.global_offset += 1;
            offset
        };
        let mut inner = global.inner.lock().unwrap_or_else(PoisonError::into_inner);
        for dir in &directories {
            create_dir(&mut inner, dir)?;
        }
        let mut full_path = op
            .options
            .filename_pattern
            .create_filename(&directory, &op.options.file_extension, offset)?;
        if op.options.overwrite_mode == CopyOverwriteMode::Append {
            while roastedduck_function::file_system::native_path(&full_path)?.exists() {
                if !op.options.filename_pattern.has_uuid() {
                    return Err(Error::internal(
                        "CopyOverwriteMode::COPY_APPEND without {uuid} - and file exists",
                    ));
                }
                full_path = op
                    .options
                    .filename_pattern
                    .create_filename(&directory, &op.options.file_extension, offset)?;
            }
        }
        // The partition's values as text (`partition_keys`).
        let partition_keys = if op.options.partition_columns.is_empty() {
            Value::default()
        } else {
            let mut entries = Vec::with_capacity(key.values.len());
            for (column, value) in op.options.partition_columns.iter().zip(&key.values) {
                let text = if value.is_null() {
                    Value::null(LogicalType::VARCHAR)
                } else {
                    Value::varchar(value.to_varchar()?)
                };
                entries.push((Value::try_varchar(&op.options.names[*column])?, text));
            }
            Value::map(LogicalType::VARCHAR, LogicalType::VARCHAR, entries)
        };
        let file = op.open_file(&mut inner, full_path, partition_keys)?;
        state.writes[index].1.file = Some(file);
        Ok(index)
    }
}

/// Creates a directory once (`CopyDirectoryManager::EnsureDirectory`).
fn create_dir(inner: &mut super::copy_to_file::CopyInner, path: &[u8]) -> Result<()> {
    let created = &mut inner.seen_directories;
    if let Some(fs) = roastedduck_function::registered_files::lookup(path) {
        if !created.iter().any(|p| p.as_bytes() == path) {
            if !fs.is_dir(path)? {
                fs.mkdir(path)?;
            }
            created.push(path.into());
        }
        return Ok(());
    }
    if created.iter().any(|existing| existing.as_bytes() == path) {
        return Ok(());
    }
    let native = roastedduck_function::file_system::native_path(path)?;
    if !native.is_dir() {
        // build_directory supplies every prefix, so a successful mkdir
        // tells us precisely which directories this statement owns.
        match std::fs::create_dir(&native) {
            Ok(()) => inner.owned_directories.push(native),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && native.is_dir() => {}
            Err(error) => return Err(io_error(roastedduck_common::byte_format!(
                "Failed to create directory \"{path}\": {error}"
            ))),
        }
    }
    created.push(path.into());
    Ok(())
}
