//! Puts the rows of a query into the stream its client fetches (`QuackFetchCollector`).

use std::sync::Arc;

use roastedduck_common::{ByteString, Result};
use roastedduck_execution::ErasedSink;
use roastedduck_execution::operators::SinkOrder;
use roastedduck_execution::parallel::InterruptState;
use roastedduck_execution::{
    ExecutionContext, FinalizeTaskResult, OperatorPartitionInfo, PartitionInfo, PhysicalOperator,
    PhysicalRef, Sink, SinkFinalize, SinkResult,
};
use roastedduck_quack::payload::ChunkPayload;
use roastedduck_quack::stream_buffer::{Push, Wake};
use roastedduck_types::{DataChunk, LogicalType};

use super::rebalancer::{BatchEmitter, LocalBatches, Rebalancer};
use super::result_stream::{Columns, ResultStream};
use super::settings;
use crate::database::ResultCollector;

/// Collects the rows of a query in a [`ResultStream`].
#[derive(Debug)]
pub(super) struct StreamCollector(pub Arc<ResultStream>);

impl ResultCollector for StreamCollector {
    /// `MakeQuackFetchCollector`.
    fn collect(&self, plan: PhysicalRef, names: &[ByteString], order: SinkOrder) -> Result<PhysicalRef> {
        let types = plan.types().to_vec();
        self.0.set_columns(Columns {
            types: types.clone(),
            names: names.to_vec(),
        });
        Ok(Arc::new(FetchCollector {
            stream: Arc::clone(&self.0),
            order,
            types,
            children: [plan],
        }))
    }
}

/// Puts batches into the stream; while it is full, the task that has one waits.
#[derive(Debug)]
struct StreamEmitter {
    stream: Arc<ResultStream>,
    delay: super::DebugDelay,
}

impl BatchEmitter for StreamEmitter {
    fn emit(
        &self,
        index: u64,
        batch: ChunkPayload,
        task: Option<&InterruptState>,
    ) -> Result<Option<ChunkPayload>> {
        self.delay.wait()?;
        let bytes = batch.size() as u64;
        let wake = || {
            let task = task?.clone();
            Some(Box::new(move || task.callback()) as Wake)
        };
        match self.stream.buffer.try_push(index, batch, bytes, wake) {
            Push::Full(batch) => Ok(Some(batch)),
            // Dropped: the client is gone, and the query about to be interrupted.
            Push::Taken | Push::Dropped => Ok(None),
        }
    }

    /// More statements may follow in the client's text, so this is not the end of the stream.
    fn finish(&self, total: u64) -> Result<()> {
        self.stream.announce_total(total);
        Ok(())
    }
}

#[derive(Debug)]
struct FetchCollector {
    stream: Arc<ResultStream>,
    order: SinkOrder,
    types: Vec<LogicalType>,
    children: [PhysicalRef; 1],
}

impl PhysicalOperator for FetchCollector {
    fn name(&self) -> &'static str {
        "QUACK_FETCH_COLLECTOR"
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
}

impl Sink for FetchCollector {
    type Global = Rebalancer<StreamEmitter>;
    type Local = LocalBatches;

    fn global_sink_state(&self, ctx: &ExecutionContext) -> Result<Self::Global> {
        let emitter = StreamEmitter {
            stream: Arc::clone(&self.stream),
            delay: super::DebugDelay::of_client(settings::DEBUG_EMIT_DELAY),
        };
        Ok(Rebalancer::new(ctx, self.types.len(), self.order, emitter))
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
