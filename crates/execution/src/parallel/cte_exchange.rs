//! Bounded broadcast between one producer and independently scheduled CTE
//! readers. No task waits on a condition variable: the executor parks blocked
//! tasks and an interrupt callback reschedules them when the slot changes.

use std::sync::{Mutex, PoisonError};

use roastedduck_types::DataChunk;

use super::InterruptState;
use crate::{SinkResult, SourceResult};

#[derive(Debug, Default)]
struct Reader {
    pending: bool,
    closed: bool,
    waiting: Option<InterruptState>,
}

#[derive(Debug, Default)]
struct State {
    chunk: Option<DataChunk>,
    readers: Vec<Reader>,
    producer: Option<InterruptState>,
    done: bool,
}

impl State {
    fn release_if_consumed(&mut self) -> Option<InterruptState> {
        if self.readers.iter().any(|r| r.pending) {
            return None;
        }
        self.chunk = None;
        self.producer.take()
    }

    fn waiting_readers(&mut self) -> Vec<InterruptState> {
        self.readers.iter_mut().filter_map(|r| r.waiting.take()).collect()
    }
}

#[derive(Debug)]
pub(super) struct CteExchange {
    pub count: usize,
    state: Mutex<State>,
}

impl CteExchange {
    pub fn new(count: usize) -> Self {
        Self {
            count,
            state: Mutex::new(State {
                readers: (0..count).map(|_| Reader::default()).collect(),
                ..State::default()
            }),
        }
    }

    /// A blocked push has no effects. The same chunk is retried, so delivery
    /// to direct consumers and materialization must happen only after success.
    pub fn send(&self, chunk: &DataChunk, interrupt: &InterruptState) -> SinkResult {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.readers.iter().all(|r| r.closed) {
            return SinkResult::Finished;
        }
        if state.chunk.is_some() {
            state.producer = Some(interrupt.clone());
            return SinkResult::Blocked;
        }
        state.chunk = Some(chunk.clone());
        for reader in &mut state.readers {
            reader.pending = !reader.closed;
        }
        let waiting = state.waiting_readers();
        drop(state);
        for task in waiting {
            task.callback();
        }
        SinkResult::NeedMoreInput
    }

    pub fn receive(&self, index: usize, output: &mut DataChunk, interrupt: &InterruptState) -> SourceResult {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.readers[index].pending {
            if state.done || state.readers[index].closed {
                return SourceResult::Finished;
            }
            state.readers[index].waiting = Some(interrupt.clone());
            return SourceResult::Blocked;
        }
        if let Some(chunk) = &state.chunk {
            output.clone_from(chunk);
        }
        state.readers[index].pending = false;
        let producer = state.release_if_consumed();
        drop(state);
        if let Some(task) = producer {
            task.callback();
        }
        SourceResult::HaveMoreOutput
    }

    /// A LIMIT can close a reader while the producer is waiting for it.
    pub fn close(&self, index: usize) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let reader = &mut state.readers[index];
        reader.closed = true;
        reader.pending = false;
        let producer = state.release_if_consumed();
        drop(state);
        if let Some(task) = producer {
            task.callback();
        }
    }

    pub fn finish(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.done = true;
        let waiting = state.waiting_readers();
        drop(state);
        for task in waiting {
            task.callback();
        }
    }
}
