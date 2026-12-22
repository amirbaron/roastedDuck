//! Turns the rows a query makes into the batches of a stream (`QuackRebalancerCore` and the
//! sink around it): the results a server sends, and the rows a client inserts.
//!
//! Every thread serializes its rows into a batch of its own, as big as a message should be.
//! The batches of a stream are numbered from 1 without gaps, in the order of the rows. The
//! executor's batch indices have gaps, so a batch only gets its number once every batch
//! before it is known: until then it is shelved, and its bytes count against the memory the
//! [`BatchMemoryManager`] allows.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use roastedduck_common::Result;
use roastedduck_common::tree_renderer::RenderParams;
use roastedduck_execution::operators::SinkOrder;
use roastedduck_execution::operators::batch_memory_manager::BatchMemoryManager;
use roastedduck_execution::parallel::InterruptState;
use roastedduck_execution::{
    ErasedSink, ErasedSource, ExecutionContext, FinalizeTaskResult, OperatorPartitionInfo, PartitionInfo,
    PhysicalOperator, PhysicalRef, Sink, SinkFinalize, SinkResult,
};
use roastedduck_quack::payload::{ChunkPayload, PayloadWriter};
use roastedduck_types::{DataChunk, LogicalType, STANDARD_VECTOR_SIZE};

use super::settings;

/// The memory a thread asks for to shelve batches, for each column: that of DuckDB's other
/// batch operators.
const MEMORY_PER_COLUMN: u64 = 4 * 1024 * 1024;

/// Where the numbered batches go (`QuackBatchEmitter`).
pub(super) trait BatchEmitter: std::fmt::Debug + Send + Sync + 'static {
    /// Sends batch `index`. Batches come from several threads, in any order.
    ///
    /// Gives the batch back if there is no room for it. A task is then called back once there
    /// is; without one the caller tries again later.
    fn emit(
        &self,
        index: u64,
        batch: ChunkPayload,
        task: Option<&InterruptState>,
    ) -> Result<Option<ChunkPayload>>;

    /// Ends the stream after `total` batches; called once, after every batch was taken.
    fn finish(&self, total: u64) -> Result<()>;
}

/// Merges small chunks into full ones, so that a sparse source does not pay for the framing of
/// each chunk (`QuackChunkStager`).
#[derive(Debug, Default)]
struct ChunkStager {
    staged: Option<DataChunk>,
}

impl ChunkStager {
    /// Appends `chunk` to `writer`, right away if it is big enough.
    fn append(&mut self, chunk: &DataChunk, writer: &mut PayloadWriter) -> Result<()> {
        if chunk.len() * 2 >= STANDARD_VECTOR_SIZE {
            self.flush(writer)?;
            return writer.append(chunk);
        }
        let staged_rows = self.staged.as_ref().map_or(0, DataChunk::len);
        if staged_rows + chunk.len() > STANDARD_VECTOR_SIZE {
            self.flush(writer)?;
        }
        let staged = self.staged.get_or_insert_with(|| {
            let types: Vec<_> = chunk
                .columns()
                .iter()
                .map(|column| column.logical_type().clone())
                .collect();
            DataChunk::with_types(&types, STANDARD_VECTOR_SIZE)
        });
        let start = staged.len();
        for (index, column) in chunk.columns().iter().enumerate() {
            roastedduck_types::vector_ops::copy_rows(
                column,
                0,
                chunk.len(),
                staged.column_mut(index),
                start,
            )?;
        }
        staged.set_len(start + chunk.len());
        if staged.len() == STANDARD_VECTOR_SIZE {
            self.flush(writer)?;
        }
        Ok(())
    }

    fn flush(&mut self, writer: &mut PayloadWriter) -> Result<()> {
        self.staged.take().map_or(Ok(()), |staged| writer.append(&staged))
    }
}

/// The batch a thread fills.
#[derive(Debug)]
struct OpenBatch {
    writer: PayloadWriter,
    stager: ChunkStager,
    /// The bytes the last chunk added: the next one is likely to add as many.
    last_chunk_bytes: usize,
    /// The bytes counted by the memory manager.
    counted_memory: u64,
}

impl OpenBatch {
    fn finish(mut self) -> Result<ChunkPayload> {
        self.stager.flush(&mut self.writer)?;
        Ok(self.writer.finish())
    }
}

/// What one thread keeps (`QuackRebalancerLocalState`).
#[derive(Debug, Default)]
pub(super) struct LocalBatches {
    open: Option<OpenBatch>,
    /// The executor's batch the rows of `open` belong to.
    batch_index: u64,
    /// The size of the last batch, which the next one is likely to have too.
    size_hint: usize,
    rows: u64,
}

/// A batch without its number.
#[derive(Debug)]
struct Fragment {
    payload: ChunkPayload,
    counted_memory: u64,
}

#[derive(Debug)]
struct Numbering {
    /// The batches of the executor that are not settled yet, each in fragments of the size of
    /// a message.
    shelved: BTreeMap<u64, Vec<Fragment>>,
    /// The numbered batches that still have to go out.
    ready: BTreeMap<u64, Fragment>,
    next_index: u64,
}

impl Numbering {
    /// Numbers `fragment` as the next batch of the stream.
    fn settle(&mut self, fragment: Fragment) {
        self.ready.insert(self.next_index, fragment);
        self.next_index += 1;
    }
}

/// See the module documentation.
#[derive(Debug)]
pub(super) struct Rebalancer<E> {
    order: SinkOrder,
    /// The bytes of a batch (`quack_target_batch_bytes`).
    target_bytes: usize,
    /// The shelved bytes from which on only the lowest batch goes on
    /// (`quack_rebalance_buffer_bytes`); 0 for as much as the memory manager allows.
    shelf_limit: u64,
    shelved_bytes: AtomicU64,
    memory_per_thread: u64,
    memory: BatchMemoryManager,
    numbering: Mutex<Numbering>,
    /// The number of `ready` batches, to see without the lock that there is nothing to do.
    ready_count: AtomicUsize,
    finished: AtomicBool,
    rows: AtomicU64,
    emitter: E,
}

impl<E: BatchEmitter> Rebalancer<E> {
    /// `MakeQuackRebalancerGlobalState`; the settings are those of the client that runs the
    /// query.
    fn new(ctx: &ExecutionContext, column_count: usize, order: SinkOrder, emitter: E) -> Self {
        let memory_per_thread = column_count.max(1) as u64 * MEMORY_PER_COLUMN;
        let target_bytes = settings::client_number(settings::TARGET_BATCH_BYTES).max(1);
        Self {
            order,
            target_bytes: usize::try_from(target_bytes).unwrap_or(usize::MAX),
            shelf_limit: settings::client_number(settings::REBALANCE_BUFFER_BYTES),
            shelved_bytes: AtomicU64::new(0),
            memory_per_thread,
            memory: BatchMemoryManager::new(
                ctx.env.buffer_manager.clone(),
                ctx.env.threads(),
                memory_per_thread,
            ),
            numbering: Mutex::new(Numbering {
                shelved: BTreeMap::new(),
                ready: BTreeMap::new(),
                next_index: 1,
            }),
            ready_count: AtomicUsize::new(0),
            finished: AtomicBool::new(false),
            rows: AtomicU64::new(0),
            emitter,
        }
    }

    /// The rows that went into the stream, once every thread combined.
    pub(super) fn rows(&self) -> u64 {
        self.rows.load(Ordering::Acquire)
    }

    pub(super) const fn emitter(&self) -> &E {
        &self.emitter
    }

    fn max_threads(&self, source_max: usize) -> usize {
        if self.order != SinkOrder::ByBatchIndex {
            return source_max;
        }
        self.memory
            .request_memory(source_max as u64 * self.memory_per_thread);
        let threads = self.memory.available_memory() / self.memory_per_thread + 1;
        source_max.min(usize::try_from(threads).unwrap_or(usize::MAX))
    }

    fn numbering(&self) -> MutexGuard<'_, Numbering> {
        self.numbering.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the shelf is full and the thread at `batch_index`, not the lowest one, must wait
    /// (`OutOfMemory`).
    fn is_shelf_full(&self, batch_index: u64) -> bool {
        if self.shelf_limit > 0
            && self.shelved_bytes.load(Ordering::Acquire) > self.shelf_limit
            && !self.memory.is_minimum_batch_index(batch_index)
        {
            return true;
        }
        self.memory.out_of_memory(batch_index)
    }

    /// Sends the numbered batches, lowest first (`ExecuteTasks`): the receiver always has room
    /// for the one it waits for, so this order cannot get stuck. Returns `false` if it ran out
    /// of room; `task` is then called back.
    fn emit_ready(&self, task: Option<&InterruptState>) -> Result<bool> {
        while self.ready_count.load(Ordering::Acquire) > 0 {
            let Some((index, fragment)) = self.numbering().ready.pop_first() else {
                break;
            };
            let Fragment {
                payload,
                counted_memory,
            } = fragment;
            if let Some(payload) = self.emitter.emit(index, payload, task)? {
                let fragment = Fragment {
                    payload,
                    counted_memory,
                };
                self.numbering().ready.insert(index, fragment);
                return Ok(false);
            }
            self.ready_count.fetch_sub(1, Ordering::AcqRel);
            if counted_memory > 0 {
                self.shelved_bytes.fetch_sub(counted_memory, Ordering::AcqRel);
                self.memory.reduce_unflushed_memory(counted_memory)?;
                self.memory.unblock_tasks();
            }
        }
        Ok(true)
    }

    /// Numbers every shelved batch up to `last`, the lowest batch the executor works on. Only
    /// one thread works on that batch, so more of it can only follow what is there
    /// (`ReleaseSettled`).
    fn settle_up_to(&self, last: u64) {
        let mut numbering = self.numbering();
        while let Some(entry) = numbering.shelved.first_entry()
            && *entry.key() <= last
        {
            let fragments = entry.remove();
            self.ready_count.fetch_add(fragments.len(), Ordering::AcqRel);
            for fragment in fragments {
                numbering.settle(fragment);
            }
        }
    }

    /// Ends the batch the thread fills. Nothing waits for room here: what finds none goes out
    /// before the next chunk, or when the sink is finalized.
    fn close_batch(&self, local: &mut LocalBatches, min_batch_index: u64) -> Result<()> {
        let Some(open) = local.open.take() else {
            return Ok(());
        };
        let counted_memory = open.counted_memory;
        let payload = open.finish()?;
        local.size_hint = payload.size();
        let fragment = Fragment {
            payload,
            counted_memory,
        };
        if self.order == SinkOrder::ByBatchIndex {
            self.numbering()
                .shelved
                .entry(local.batch_index)
                .or_default()
                .push(fragment);
            self.settle_up_to(min_batch_index);
            // The threads that wait can help to send.
            self.memory.unblock_tasks();
        } else {
            self.ready_count.fetch_add(1, Ordering::AcqRel);
            self.numbering().settle(fragment);
        }
        self.emit_ready(None).map(drop)
    }

    /// `QuackRebalancerSink`. A blocked call has not looked at the chunk yet.
    fn sink(
        &self,
        ctx: &ExecutionContext,
        chunk: &DataChunk,
        local: &mut LocalBatches,
    ) -> Result<SinkResult> {
        let task = &ctx.interrupt_state;
        if !self.emit_ready(Some(task))? {
            return Ok(SinkResult::Blocked);
        }
        let ordered = self.order == SinkOrder::ByBatchIndex;
        let batch_index = ctx.partition_info.batch_index;
        if ordered && !self.memory.is_minimum_batch_index(batch_index) {
            self.memory
                .update_min_batch_index(ctx.partition_info.min_batch_index);
            if self.is_shelf_full(batch_index)
                && let Some(blocked) = self.memory.block_unless_minimum(batch_index, task)
            {
                return Ok(blocked);
            }
        }
        if chunk.is_empty() {
            return Ok(SinkResult::NeedMoreInput);
        }
        let is_full = |open: &OpenBatch| {
            let size = open.writer.size();
            size > 0 && size + open.last_chunk_bytes > self.target_bytes
        };
        if local.open.as_ref().is_some_and(is_full) {
            self.close_batch(local, ctx.partition_info.min_batch_index)?;
        }
        let open = match &mut local.open {
            Some(open) => open,
            closed => {
                local.batch_index = batch_index;
                closed.insert(OpenBatch {
                    writer: PayloadWriter::new(local.size_hint)?,
                    stager: ChunkStager::default(),
                    last_chunk_bytes: 0,
                    counted_memory: 0,
                })
            }
        };
        let size = open.writer.size();
        open.stager.append(chunk, &mut open.writer)?;
        open.last_chunk_bytes = open.writer.size() - size;
        local.rows += chunk.len() as u64;
        let allocated = open.writer.allocated() as u64;
        if ordered && allocated > open.counted_memory {
            let growth = allocated - open.counted_memory;
            self.shelved_bytes.fetch_add(growth, Ordering::AcqRel);
            self.memory.increase_unflushed_memory(growth);
            open.counted_memory = allocated;
        }
        // A batch whose order is known does not wait for the next chunk to go out.
        if !ordered && open.writer.size() >= self.target_bytes {
            self.close_batch(local, 0)?;
        }
        Ok(SinkResult::NeedMoreInput)
    }

    /// `QuackRebalancerNextBatch`.
    fn next_batch(&self, local: &mut LocalBatches, partition: &PartitionInfo) -> Result<()> {
        if self.order == SinkOrder::ByBatchIndex {
            self.close_batch(local, partition.min_batch_index)?;
            self.memory.update_min_batch_index(partition.min_batch_index);
        }
        Ok(())
    }

    /// `QuackRebalancerCombine`.
    fn combine(&self, ctx: &ExecutionContext, mut local: LocalBatches) -> Result<()> {
        let min_batch_index = ctx.partition_info.min_batch_index;
        self.close_batch(&mut local, min_batch_index)?;
        if self.order == SinkOrder::ByBatchIndex {
            self.memory.update_min_batch_index(min_batch_index);
        }
        self.rows.fetch_add(local.rows, Ordering::AcqRel);
        Ok(())
    }

    /// Numbers the rest of the batches (`FinalizeCut`).
    fn finalize(&self) {
        self.settle_up_to(u64::MAX);
    }

    /// The tasks that send what is left; once nothing is, the stream ends
    /// (`QuackEmitRemainingEvent`).
    fn finalize_tasks(&self, ctx: &ExecutionContext) -> Result<usize> {
        let ready = self.ready_count.load(Ordering::Acquire);
        if ready > 0 {
            return Ok(ready.min(ctx.env.threads()));
        }
        if !self.finished.swap(true, Ordering::AcqRel) {
            self.memory.final_check()?;
            let total = self.numbering().next_index - 1;
            self.emitter.finish(total)?;
        }
        Ok(0)
    }

    fn poll_finalize_task(&self, ctx: &ExecutionContext) -> Result<FinalizeTaskResult> {
        Ok(if self.emit_ready(Some(&ctx.interrupt_state))? {
            FinalizeTaskResult::Finished
        } else {
            FinalizeTaskResult::Blocked
        })
    }
}

/// What an operator does whose rows go into a stream.
pub(super) trait StreamOperator: std::fmt::Debug + Send + Sync + Sized + 'static {
    type Emitter: BatchEmitter;

    fn name(&self) -> &'static str;

    fn params(&self) -> RenderParams {
        RenderParams::new()
    }

    /// Opens the stream when the query starts.
    fn open(&self) -> Result<Self::Emitter>;

    /// The rows that the operator itself returns, if any.
    fn as_source(_operator: &BatchSink<Self>) -> Option<&dyn ErasedSource> {
        None
    }
}

/// The operator that puts the rows of its child into a stream.
#[derive(Debug)]
pub(super) struct BatchSink<S> {
    pub stream: S,
    pub order: SinkOrder,
    pub types: Vec<LogicalType>,
    pub children: [PhysicalRef; 1],
}

impl<S: StreamOperator> PhysicalOperator for BatchSink<S> {
    fn name(&self) -> &'static str {
        self.stream.name()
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
    fn as_source(&self) -> Option<&dyn ErasedSource> {
        S::as_source(self)
    }
    fn parallel_sink(&self) -> bool {
        self.order != SinkOrder::SingleThreaded
    }
    fn sink_order_dependent(&self) -> bool {
        true
    }
    fn required_partition_info(&self) -> OperatorPartitionInfo {
        if self.order == SinkOrder::ByBatchIndex {
            OperatorPartitionInfo::batch_index()
        } else {
            OperatorPartitionInfo::no_partition_info()
        }
    }
    fn params_to_string(&self, _: u64) -> RenderParams {
        self.stream.params()
    }
}

impl<S: StreamOperator> Sink for BatchSink<S> {
    type Global = Rebalancer<S::Emitter>;
    type Local = LocalBatches;

    fn global_sink_state(&self, ctx: &ExecutionContext) -> Result<Self::Global> {
        let columns = self.children[0].types().len();
        Ok(Rebalancer::new(ctx, columns, self.order, self.stream.open()?))
    }

    fn local_sink_state(&self, _: &ExecutionContext, _: &Self::Global) -> Result<Self::Local> {
        Ok(LocalBatches::default())
    }

    fn sink(
        &self,
        ctx: &ExecutionContext,
        chunk: &DataChunk,
        global: &Self::Global,
        local: &mut Self::Local,
    ) -> Result<SinkResult> {
        global.sink(ctx, chunk, local)
    }

    fn combine(&self, ctx: &ExecutionContext, global: &Self::Global, local: Self::Local) -> Result<()> {
        global.combine(ctx, local)
    }

    fn finalize(&self, _: &ExecutionContext, global: &mut Self::Global) -> Result<SinkFinalize> {
        global.finalize();
        Ok(SinkFinalize::Ready)
    }

    fn max_threads(&self, global: &Self::Global, source_max: usize) -> usize {
        global.max_threads(source_max)
    }

    fn next_batch(
        &self,
        _: &ExecutionContext,
        global: &Self::Global,
        local: &mut Self::Local,
        partition: &PartitionInfo,
    ) -> Result<()> {
        global.next_batch(local, partition)
    }

    fn finalize_tasks(&self, ctx: &ExecutionContext, global: &Self::Global) -> Result<usize> {
        global.finalize_tasks(ctx)
    }

    fn poll_finalize_task(
        &self,
        ctx: &ExecutionContext,
        global: &Self::Global,
        _: usize,
    ) -> Result<FinalizeTaskResult> {
        global.poll_finalize_task(ctx)
    }
}
