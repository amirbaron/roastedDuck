//! Puts the rows of a query into the stream its client fetches (`QuackFetchCollector`).

use std::sync::Arc;

use roastedduck_common::{ByteString, Result};
use roastedduck_execution::PhysicalRef;
use roastedduck_execution::operators::SinkOrder;
use roastedduck_execution::parallel::InterruptState;
use roastedduck_quack::payload::ChunkPayload;
use roastedduck_quack::stream_buffer::{Push, Wake};

use super::client::Caller;
use super::rebalancer::{BatchEmitter, BatchSink, StreamOperator};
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
        Ok(Arc::new(BatchSink {
            stream: Arc::clone(&self.0),
            order,
            types,
            children: [plan],
        }))
    }
}

/// Puts batches into the stream; while it is full, the task that has one waits.
#[derive(Debug)]
pub(super) struct StreamEmitter {
    stream: Arc<ResultStream>,
    caller: Caller,
    delay: super::DebugDelay,
}

impl BatchEmitter for StreamEmitter {
    fn emit(
        &self,
        index: u64,
        batch: ChunkPayload,
        task: Option<&InterruptState>,
    ) -> Result<Option<ChunkPayload>> {
        self.delay.wait(&self.caller)?;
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

impl StreamOperator for Arc<ResultStream> {
    type Emitter = StreamEmitter;

    fn name(&self) -> &'static str {
        "QUACK_FETCH_COLLECTOR"
    }

    fn open(&self) -> Result<StreamEmitter> {
        Ok(StreamEmitter {
            stream: Self::clone(self),
            caller: Caller::current(),
            delay: super::DebugDelay::of_client(settings::DEBUG_EMIT_DELAY),
        })
    }
}
