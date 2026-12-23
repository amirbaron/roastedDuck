use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use roastedduck_buffer::MemoryTag;
use roastedduck_common::{Error, Result};
use roastedduck_row::{ColumnDataAppendState, ColumnDataCollection};
use roastedduck_types::{DataChunk, LogicalType};

use super::buffered_data::{BatchedBufferedData, BufferedData, SimpleBufferedData};
use super::result_unit::{ResultFormat, ResultUnit, UnitWriter};
use crate::operator::{
    ErasedSink, OperatorPartitionInfo, PartitionInfo, PhysicalOperator, PhysicalRef, SinkState,
};
use crate::plan_generator::order_preservation::{preserve_insertion_order, use_batch_index};
use crate::{ExecutionContext, Sink, SinkFinalize, SinkResult};

/// Where a materialized result keeps its rows (DuckDB's `QueryResultMemoryType`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum QueryResultMemoryType {
    /// In chunks on the heap, not counted against the memory limit (`IN_MEMORY`).
    #[default]
    InMemory,
    /// In a buffer-managed `ColumnDataCollection`, counted against the memory limit and
    /// spilled to the temporary directory when evicted (`BUFFER_MANAGED`).
    BufferManaged,
}

/// The materialised output of a query.
#[derive(Debug, Default)]
pub struct CollectedResult {
    /// The rows of an in-memory result, and those a streaming collector buffered.
    pub chunks: Vec<DataChunk>,
    /// The rows of a buffer-managed result (`MaterializedCollectorGlobalState::collection`).
    pub collection: Option<ColumnDataCollection>,
    /// The batches of a batch collector, until `finalize` concatenates them in order.
    batches: BTreeMap<u64, Vec<DataChunk>>,
    /// The batches of a buffer-managed batch collector (`BatchedDataCollection::data`).
    collections: BTreeMap<u64, ColumnDataCollection>,
    /// The buffer of a streaming collector (`BufferedCollectorGlobalState::buffered_data`).
    buffered: Option<Arc<BufferedData>>,
}

/// The rows a result collector collected: chunks, or a buffer-managed collection.
#[derive(Debug)]
pub enum CollectedRows {
    Chunks(Vec<DataChunk>),
    Collection(ColumnDataCollection),
}

/// How a sink above a plan that must keep the plan's order takes its rows
/// (`PhysicalPlanGenerator::PreserveInsertionOrder` and `UseBatchIndex`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SinkOrder {
    /// The order does not matter: any number of threads, in order of arrival.
    Unordered,
    /// Any number of threads, which put the rows in the order of their batch indices.
    ByBatchIndex,
    /// One thread, which gets the rows in order.
    SingleThreaded,
}

impl SinkOrder {
    /// The order for a sink of `plan`'s rows, with `preserve_insertion_order` set or not.
    pub fn of(plan: &dyn PhysicalOperator, threads: usize, preserve_order_setting: bool) -> Self {
        if !preserve_insertion_order(plan, preserve_order_setting) {
            Self::Unordered
        } else if use_batch_index(plan, threads) {
            Self::ByBatchIndex
        } else {
            Self::SingleThreaded
        }
    }
}

/// How a result collector keeps the rows' order (the subclasses DuckDB's
/// `PhysicalResultCollector::GetResultCollector` chooses from).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CollectorKind {
    /// Rows in arrival order (`PhysicalMaterializedCollector`); `parallel` when the order
    /// does not matter, otherwise the final pipeline runs on one thread.
    Materialized { parallel: bool },
    /// Rows in the order of their batch indices, collected by any number of threads
    /// (`PhysicalBatchCollector`).
    Batch,
    /// Rows handed out while the query runs, as soon as they arrive (`PhysicalBufferedCollector`
    /// of a streaming result); `parallel` when the order does not matter.
    Buffered { parallel: bool },
    /// Rows handed out while the query runs, in the order of their batch indices
    /// (`PhysicalBufferedBatchCollector`).
    BufferedBatch,
}

/// Collects the final query result (DuckDB's `PhysicalMaterializedCollector` and
/// `PhysicalBatchCollector`).
#[derive(Debug)]
pub struct PhysicalResultCollector {
    types: Vec<LogicalType>,
    kind: CollectorKind,
    /// Where a materialized result keeps its rows (`PhysicalResultCollector::memory_type`).
    memory_type: QueryResultMemoryType,
    /// How many chunks a thread of a materialized in-memory collector keeps before it moves
    /// its rows to a buffer-managed collection; all of them if unset.
    max_heap_chunks: Option<usize>,
    /// The bytes a streaming collector buffers before its sink blocks
    /// (`streaming_buffer_size`).
    buffer_size: usize,
    /// What a streaming collector makes of the chunks for the client, unless it takes them as
    /// they are.
    format: Option<Arc<dyn ResultFormat>>,
    children: [PhysicalRef; 1],
}

impl PhysicalResultCollector {
    /// A collector that keeps arrival order on a single thread.
    pub fn new(child: PhysicalRef) -> Self {
        Self::with_kind(child, CollectorKind::Materialized { parallel: false })
    }

    pub fn with_kind(child: PhysicalRef, kind: CollectorKind) -> Self {
        Self {
            types: child.types().to_vec(),
            kind,
            memory_type: QueryResultMemoryType::InMemory,
            max_heap_chunks: None,
            buffer_size: DEFAULT_STREAMING_BUFFER_SIZE,
            format: None,
            children: [child],
        }
    }

    /// The collector keeping a materialized result as `memory_type` says.
    #[must_use]
    pub fn with_memory_type(mut self, memory_type: QueryResultMemoryType) -> Self {
        self.memory_type = memory_type;
        self
    }

    /// The materialized collector that keeps a small result in chunks on the heap, and one of
    /// more than `chunks` chunks per thread in a buffer-managed collection.
    #[must_use]
    pub(crate) fn with_max_heap_chunks(mut self, chunks: usize) -> Self {
        debug_assert!(matches!(self.kind, CollectorKind::Materialized { .. }));
        self.max_heap_chunks = Some(chunks);
        self
    }

    /// The collector DuckDB picks for `plan` (`GetResultCollector`): parallel when the
    /// plan's order does not matter, by batch index when every source supports it, and
    /// single-threaded otherwise.
    pub fn for_plan(plan: PhysicalRef, threads: usize, preserve_order_setting: bool) -> Self {
        let kind = match SinkOrder::of(plan.as_ref(), threads, preserve_order_setting) {
            SinkOrder::Unordered => CollectorKind::Materialized { parallel: true },
            SinkOrder::ByBatchIndex => CollectorKind::Batch,
            SinkOrder::SingleThreaded => CollectorKind::Materialized { parallel: false },
        };
        Self::with_kind(plan, kind)
    }

    /// The collector of a streaming result for `plan` (`GetResultCollector` with
    /// `ALLOW_STREAMING`): parallel when the plan's order does not matter, by batch index
    /// when every source supports it, and single-threaded otherwise. Its sink blocks once
    /// `buffer_size` bytes are buffered.
    pub fn streaming(
        plan: PhysicalRef,
        threads: usize,
        preserve_order_setting: bool,
        buffer_size: usize,
    ) -> Self {
        let kind = match SinkOrder::of(plan.as_ref(), threads, preserve_order_setting) {
            SinkOrder::Unordered => CollectorKind::Buffered { parallel: true },
            SinkOrder::ByBatchIndex => CollectorKind::BufferedBatch,
            SinkOrder::SingleThreaded => CollectorKind::Buffered { parallel: false },
        };
        let mut collector = Self::with_kind(plan, kind);
        collector.buffer_size = buffer_size;
        collector
    }

    /// The streaming collector that hands the rows out in `format`.
    #[must_use]
    pub fn with_format(mut self, format: Option<Arc<dyn ResultFormat>>) -> Self {
        self.format = format;
        self
    }

    /// Whether the collector hands rows out while the query runs (`IsStreaming`).
    pub fn is_streaming(&self) -> bool {
        matches!(
            self.kind,
            CollectorKind::Buffered { .. } | CollectorKind::BufferedBatch
        )
    }

    /// The buffer of a streaming collector, from its global state (`GetResult`'s
    /// `buffered_data`).
    pub fn buffered_data(global: &SinkState) -> Result<Option<Arc<BufferedData>>> {
        let collected = global
            .downcast_ref::<Mutex<CollectedResult>>()
            .ok_or_else(|| Error::internal("result collector state has an unexpected type"))?;
        Ok(collected.lock().map_err(|_| poisoned())?.buffered.clone())
    }

    /// The writer of one thread, made for its first chunk.
    fn writer<'a>(&self, writer: &'a mut Option<Box<dyn UnitWriter>>) -> Result<&'a mut dyn UnitWriter> {
        if writer.is_none() {
            *writer = self.format.as_ref().map(|format| format.writer(&self.types));
        }
        match writer {
            Some(writer) => Ok(writer.as_mut()),
            None => Err(Error::internal("a result without a format has no writer")),
        }
    }

    pub fn kind(&self) -> CollectorKind {
        self.kind
    }

    /// Whether the rows go to buffer-managed collections (`CreateCollection` with
    /// `BUFFER_MANAGED`). Results without columns stay on the heap.
    fn buffer_managed(&self) -> bool {
        self.memory_type == QueryResultMemoryType::BufferManaged
            && !self.types.is_empty()
            && !self.is_streaming()
    }

    /// A new buffer-managed collection for the result's rows, ready for appending.
    fn create_collection(
        &self,
        ctx: &ExecutionContext,
    ) -> Result<(ColumnDataCollection, ColumnDataAppendState)> {
        let mut collection = ColumnDataCollection::new(
            ctx.env.buffer_manager.clone(),
            self.types.clone(),
            MemoryTag::ColumnData,
        )?;
        let mut append = ColumnDataAppendState::default();
        collection.initialize_append(&mut append)?;
        Ok((collection, append))
    }

    /// Moves `chunks` to the end of `collection`, creating it if there is none.
    fn move_to_collection(
        &self,
        ctx: &ExecutionContext,
        collection: &mut Option<(ColumnDataCollection, ColumnDataAppendState)>,
        chunks: &mut Vec<DataChunk>,
    ) -> Result<()> {
        if collection.is_none() {
            *collection = Some(self.create_collection(ctx)?);
        }
        if let Some((collection, append)) = collection {
            for chunk in chunks.drain(..) {
                collection.append(append, &chunk)?;
            }
        }
        Ok(())
    }

    /// Takes the chunks collected so far from the collector's global state: those a
    /// streaming collector buffered while the query runs (`BufferedData::Scan`), or the
    /// whole result once the query finished.
    pub fn take_chunks(global: &SinkState) -> Result<Vec<DataChunk>> {
        let collected = global
            .downcast_ref::<Mutex<CollectedResult>>()
            .ok_or_else(|| Error::internal("result collector state has an unexpected type"))?;
        Ok(std::mem::take(
            &mut collected.lock().map_err(|_| poisoned())?.chunks,
        ))
    }

    /// Takes the rows of a finished query from the collector's global state
    /// (`GetResult`): its buffer-managed collection, if it made one, else its chunks.
    pub fn take_rows(global: &SinkState) -> Result<CollectedRows> {
        let collected = global
            .downcast_ref::<Mutex<CollectedResult>>()
            .ok_or_else(|| Error::internal("result collector state has an unexpected type"))?;
        let mut collected = collected.lock().map_err(|_| poisoned())?;
        Ok(match collected.collection.take() {
            Some(collection) => CollectedRows::Collection(collection),
            None => CollectedRows::Chunks(std::mem::take(&mut collected.chunks)),
        })
    }
}

impl PhysicalOperator for PhysicalResultCollector {
    fn name(&self) -> &'static str {
        "RESULT_COLLECTOR"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[PhysicalRef] {
        &self.children
    }
    fn as_sink(&self) -> Option<&dyn ErasedSink> {
        Some(self)
    }
    fn parallel_sink(&self) -> bool {
        match self.kind {
            CollectorKind::Materialized { parallel } | CollectorKind::Buffered { parallel } => parallel,
            CollectorKind::Batch | CollectorKind::BufferedBatch => true,
        }
    }
    fn sink_order_dependent(&self) -> bool {
        matches!(
            self.kind,
            CollectorKind::Materialized { .. } | CollectorKind::Buffered { .. }
        )
    }
    fn required_partition_info(&self) -> OperatorPartitionInfo {
        OperatorPartitionInfo {
            batch_index: matches!(self.kind, CollectorKind::Batch | CollectorKind::BufferedBatch),
            partition_columns: Vec::new(),
        }
    }
}

fn poisoned() -> Error {
    Error::internal("result collector lock poisoned")
}

/// One thread's collected chunks.
#[derive(Debug, Default)]
pub struct CollectorLocal {
    /// The batch the incoming chunks belong to (batch collectors).
    batch_index: u64,
    chunks: Vec<DataChunk>,
    /// Completed batches (batch collectors).
    batches: BTreeMap<u64, Vec<DataChunk>>,
    /// The buffer-managed rows of a materialized collector
    /// (`MaterializedCollectorLocalState::collection`), or of the batch `collection_batch`
    /// of a batch collector (`BatchedDataCollection::last_collection`).
    collection: Option<(ColumnDataCollection, ColumnDataAppendState)>,
    collection_batch: Option<u64>,
    /// The completed buffer-managed batches of a batch collector
    /// (`BatchedDataCollection::data`).
    collections: BTreeMap<u64, ColumnDataCollection>,
    /// The buffer of a streaming collector.
    buffered: Option<Arc<BufferedData>>,
    /// Makes the units of a client's format; the first chunk creates it.
    writer: Option<Box<dyn UnitWriter>>,
    /// A parked simple sink has already handed over this input.
    chunk_appended: bool,
    /// The batch a streaming batch collector sinks (`BufferedBatchCollectorLocalState`).
    current_batch: u64,
}

/// Hands over the units `chunk` completes, one after the other; false while the buffer is full.
/// The call that follows goes on with the rest instead of the chunk.
fn sink_formatted(
    data: &SimpleBufferedData,
    chunk: &DataChunk,
    writer: &mut dyn UnitWriter,
    chunk_appended: &mut bool,
    ctx: &ExecutionContext,
) -> Result<bool> {
    if !std::mem::take(chunk_appended) {
        writer.append(chunk)?;
    }
    while let Some(unit) = writer.next_complete() {
        if !data.sink(ResultUnit::Formatted(unit), &ctx.interrupt_state) {
            *chunk_appended = true;
            return Ok(false);
        }
    }
    Ok(true)
}

/// Hands over the units `chunk` completes, unless the queue of its batch is full.
fn sink_formatted_batch(
    data: &BatchedBufferedData,
    chunk: &DataChunk,
    writer: &mut dyn UnitWriter,
    ctx: &ExecutionContext,
) -> Result<bool> {
    let (partition, interrupt) = (&ctx.partition_info, &ctx.interrupt_state);
    data.update_min_batch_index(partition.min_batch_index, interrupt)?;
    if !data.has_room(partition.batch_index, interrupt) {
        return Ok(false);
    }
    writer.append(chunk)?;
    while let Some(unit) = writer.next_complete() {
        data.append(ResultUnit::Formatted(unit), partition.batch_index, interrupt)?;
    }
    Ok(true)
}

impl CollectorLocal {
    /// Hands over what is left in the writer, so that no unit has rows of two batches.
    fn flush_units(&mut self, ctx: &ExecutionContext) -> Result<()> {
        if let (Some(writer), Some(buffered)) = (&mut self.writer, &self.buffered) {
            while let Some(unit) = writer.flush()? {
                buffered.append_owed(unit, self.current_batch, &ctx.interrupt_state)?;
            }
        }
        Ok(())
    }

    /// Files the chunks of the current batch under its index.
    fn flush_batch(&mut self) {
        if !self.chunks.is_empty() {
            self.batches
                .entry(self.batch_index)
                .or_default()
                .append(&mut self.chunks);
        }
    }

    /// Files the buffer-managed collection of the current batch under its index.
    fn flush_collection(&mut self) {
        if let (Some((collection, _)), Some(batch)) = (self.collection.take(), self.collection_batch.take()) {
            self.collections.insert(batch, collection);
        }
    }

    /// Appends `chunk` to the buffer-managed collection of the current batch: the one of
    /// the last chunk, or a new one sharing its blocks (`BatchedDataCollection::Append`).
    fn append_batch(
        &mut self,
        collector: &PhysicalResultCollector,
        ctx: &ExecutionContext,
        chunk: &DataChunk,
    ) -> Result<()> {
        if self.collection_batch != Some(self.batch_index) {
            let previous = self.collection.take();
            let mut collection = match previous {
                Some((mut last, _)) => {
                    let next = last.share_allocator();
                    if let Some(last_batch) = self.collection_batch {
                        self.collections.insert(last_batch, last);
                    }
                    next
                }
                None => ColumnDataCollection::new(
                    ctx.env.buffer_manager.clone(),
                    collector.types.clone(),
                    MemoryTag::ColumnData,
                )?,
            };
            let mut append = ColumnDataAppendState::default();
            collection.initialize_append(&mut append)?;
            self.collection = Some((collection, append));
            self.collection_batch = Some(self.batch_index);
        }
        let Some((collection, append)) = self.collection.as_mut() else {
            unreachable!("a collection was just ensured")
        };
        collection.append(append, chunk)
    }
}

impl Sink for PhysicalResultCollector {
    type Global = Mutex<CollectedResult>;
    type Local = CollectorLocal;

    fn global_sink_state(&self, _: &ExecutionContext) -> Result<Self::Global> {
        let buffered = match self.kind {
            CollectorKind::Buffered { .. } => Some(Arc::new(BufferedData::simple(self.buffer_size))),
            CollectorKind::BufferedBatch => Some(Arc::new(BufferedData::batched(self.buffer_size))),
            CollectorKind::Materialized { .. } | CollectorKind::Batch => None,
        };
        Ok(Mutex::new(CollectedResult {
            buffered,
            ..CollectedResult::default()
        }))
    }

    fn local_sink_state(&self, ctx: &ExecutionContext, global: &Self::Global) -> Result<Self::Local> {
        let mut local = CollectorLocal {
            buffered: global.lock().map_err(|_| poisoned())?.buffered.clone(),
            ..CollectorLocal::default()
        };
        if self.buffer_managed() && matches!(self.kind, CollectorKind::Materialized { .. }) {
            // `MaterializedCollectorLocalState`: the collection's first chunk is allocated
            // right away.
            local.collection = Some(self.create_collection(ctx)?);
        }
        Ok(local)
    }

    fn sink(
        &self,
        ctx: &ExecutionContext,
        chunk: &DataChunk,
        _: &Self::Global,
        local: &mut Self::Local,
    ) -> Result<SinkResult> {
        if let Some(buffered) = &local.buffered {
            if buffered.park_undecided(&ctx.interrupt_state) {
                return Ok(SinkResult::Blocked);
            }
            let appended = match buffered.as_ref() {
                BufferedData::Simple(data) if self.format.is_some() => {
                    let writer = self.writer(&mut local.writer)?;
                    sink_formatted(data, chunk, writer, &mut local.chunk_appended, ctx)?
                }
                BufferedData::Batched(data) if self.format.is_some() => {
                    local.current_batch = ctx.partition_info.batch_index;
                    sink_formatted_batch(data, chunk, self.writer(&mut local.writer)?, ctx)?
                }
                // `PhysicalBufferedCollector::Sink`.
                BufferedData::Simple(data) => {
                    if std::mem::take(&mut local.chunk_appended) {
                        true
                    } else {
                        let appended = data.sink(ResultUnit::Chunk(chunk.compacted()), &ctx.interrupt_state);
                        local.chunk_appended = !appended;
                        appended
                    }
                }
                // `PhysicalBufferedBatchCollector::Sink`.
                BufferedData::Batched(data) => {
                    let batch = ctx.partition_info.batch_index;
                    local.current_batch = batch;
                    data.update_min_batch_index(ctx.partition_info.min_batch_index, &ctx.interrupt_state)?;
                    data.sink(chunk, batch, &ctx.interrupt_state)?
                }
            };
            return Ok(if appended {
                SinkResult::NeedMoreInput
            } else {
                SinkResult::Blocked
            });
        }
        if !self.buffer_managed() && local.collection.is_none() {
            local.chunks.push(chunk.compacted());
            if self.max_heap_chunks.is_some_and(|max| local.chunks.len() > max) {
                self.move_to_collection(ctx, &mut local.collection, &mut local.chunks)?;
            }
        } else if self.kind == CollectorKind::Batch {
            local.append_batch(self, ctx, chunk)?;
        } else if let Some((collection, append)) = local.collection.as_mut() {
            collection.append(append, chunk)?;
        }
        Ok(SinkResult::NeedMoreInput)
    }

    fn next_batch(
        &self,
        ctx: &ExecutionContext,
        _: &Self::Global,
        local: &mut Self::Local,
        partition: &PartitionInfo,
    ) -> Result<()> {
        local.flush_units(ctx)?;
        if let Some(BufferedData::Batched(data)) = local.buffered.as_deref() {
            // `PhysicalBufferedBatchCollector::NextBatch`.
            data.complete_batch(local.current_batch);
            local.current_batch = partition.batch_index;
            return data.update_min_batch_index(partition.min_batch_index, &ctx.interrupt_state);
        }
        local.flush_batch();
        local.batch_index = partition.batch_index;
        Ok(())
    }

    fn combine(&self, ctx: &ExecutionContext, global: &Self::Global, mut local: Self::Local) -> Result<()> {
        local.flush_units(ctx)?;
        if let Some(buffered) = &local.buffered {
            if let BufferedData::Batched(data) = buffered.as_ref() {
                // `PhysicalBufferedBatchCollector::Combine`.
                data.update_min_batch_index(ctx.partition_info.min_batch_index, &ctx.interrupt_state)?;
            }
            return Ok(());
        }
        if self.buffer_managed() {
            if self.kind == CollectorKind::Batch {
                // `BatchedDataCollection::Merge`.
                local.flush_collection();
                let mut global = global.lock().map_err(|_| poisoned())?;
                for (batch_index, collection) in local.collections {
                    if global.collections.insert(batch_index, collection).is_some() {
                        return Err(duplicate_batch_error(batch_index));
                    }
                }
                return Ok(());
            }
            let Some((collection, append)) = local.collection.take() else {
                return Ok(());
            };
            drop(append);
            if collection.count() == 0 {
                return Ok(());
            }
            let mut global = global.lock().map_err(|_| poisoned())?;
            match global.collection.as_mut() {
                Some(existing) => existing.combine(collection)?,
                None => global.collection = Some(collection),
            }
            return Ok(());
        }
        let mut global = global.lock().map_err(|_| poisoned())?;
        if self.kind != CollectorKind::Batch {
            if local.collection.is_none() && global.collection.is_none() {
                global.chunks.append(&mut local.chunks);
                return Ok(());
            }
            // Rows that are in chunks still go to a collection too, in the order of arrival.
            let mut rows = None;
            if !global.chunks.is_empty() {
                self.move_to_collection(ctx, &mut rows, &mut global.chunks)?;
            }
            if local.collection.is_none() {
                self.move_to_collection(ctx, &mut local.collection, &mut local.chunks)?;
            }
            for (collection, append) in rows.into_iter().chain(local.collection.take()) {
                drop(append);
                match global.collection.as_mut() {
                    Some(existing) => existing.combine(collection)?,
                    None => global.collection = Some(collection),
                }
            }
            return Ok(());
        }
        local.flush_batch();
        for (batch_index, chunks) in local.batches {
            if global.batches.insert(batch_index, chunks).is_some() {
                return Err(duplicate_batch_error(batch_index));
            }
        }
        Ok(())
    }

    fn finalize(&self, ctx: &ExecutionContext, global: &mut Self::Global) -> Result<SinkFinalize> {
        let global = global.get_mut().map_err(|_| poisoned())?;
        if self.buffer_managed() {
            if self.kind == CollectorKind::Batch {
                // `BatchedDataCollection::FetchCollection`.
                let mut result: Option<ColumnDataCollection> = None;
                for (_, collection) in std::mem::take(&mut global.collections) {
                    match result.as_mut() {
                        Some(result) => result.combine(collection)?,
                        None => result = Some(collection),
                    }
                }
                global.collection = Some(match result {
                    Some(result) => result,
                    None => ColumnDataCollection::new(
                        ctx.env.buffer_manager.clone(),
                        self.types.clone(),
                        MemoryTag::ColumnData,
                    )?,
                });
            } else if global.collection.is_none() {
                // `PhysicalMaterializedCollector::GetResult` of an empty result.
                global.collection = Some(ColumnDataCollection::new(
                    ctx.env.buffer_manager.clone(),
                    self.types.clone(),
                    MemoryTag::ColumnData,
                )?);
            }
            return Ok(SinkFinalize::Ready);
        }
        for (_, mut chunks) in std::mem::take(&mut global.batches) {
            global.chunks.append(&mut chunks);
        }
        Ok(SinkFinalize::Ready)
    }
}

/// The default `streaming_buffer_size` (1 MB).
const DEFAULT_STREAMING_BUFFER_SIZE: usize = 1_000_000;

fn duplicate_batch_error(batch_index: u64) -> Error {
    Error::internal(format!(
        "BatchedDataCollection::Merge error - batch index {batch_index} is present in both collections. This occurs when batch indexes are not uniquely distributed over threads"
    ))
}
