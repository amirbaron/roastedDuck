//! Bounded broadcast between CTE producers and independently scheduled
//! readers. A worker never waits on a condition variable. Its interrupt
//! callback reschedules the task when a batch or space becomes available.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use roastedduck_common::{Error, Result};
use roastedduck_types::DataChunk;

use super::InterruptState;
use crate::{SinkResult, SourceResult};

#[derive(Debug)]
struct Reader {
    /// A reader owns one claim per published batch, shared by its workers.
    pending: bool,
    tasks: usize,
    waiting: Vec<InterruptState>,
}

#[derive(Debug, Default)]
struct Batch {
    chunks: VecDeque<DataChunk>,
    rows: u64,
    bytes: usize,
}

/// The unconsumed part of a batch belongs to exactly one worker. The
/// sequence number is dense even for filtered inputs and UNION ALL arms.
#[derive(Debug, Default)]
pub(super) struct BatchCursor {
    pub index: u64,
    chunks: VecDeque<DataChunk>,
}

#[derive(Debug, Default)]
struct State {
    batch: Batch,
    sequence: u64,
    readers: Vec<Reader>,
    producers: usize,
    produced_rows: u64,
    /// First source batch that may still submit a chunk. Later workers
    /// keep their own chunk until earlier source batches have drained.
    minimum: u64,
    waiting: Vec<(u64, InterruptState)>,
}

fn wake(tasks: Vec<InterruptState>) {
    for task in tasks {
        task.callback();
    }
}

impl State {
    fn pending(&self) -> bool {
        self.readers.iter().any(|reader| reader.pending)
    }

    fn publish(&mut self) -> Vec<InterruptState> {
        self.sequence += 1;
        let mut waiting = Vec::new();
        for reader in &mut self.readers {
            reader.pending = reader.tasks > 0;
            waiting.append(&mut reader.waiting);
        }
        waiting
    }

    fn release(&mut self) -> Vec<InterruptState> {
        if self.pending() {
            return Vec::new();
        }
        self.batch = Batch::default();
        self.ready_producers()
    }

    fn ready_producers(&mut self) -> Vec<InterruptState> {
        let closed = self.readers.iter().all(|reader| reader.tasks == 0);
        let mut wake = Vec::new();
        let mut i = 0;
        while i < self.waiting.len() {
            if closed || self.waiting[i].0 <= self.minimum {
                wake.push(self.waiting.swap_remove(i).1);
            } else {
                i += 1;
            }
        }
        wake
    }
}

#[derive(Debug)]
pub(super) struct CteExchange {
    pub count: usize,
    pub batch_scan: bool,
    target_rows: u64,
    closed: AtomicBool,
    rows_read: Vec<AtomicU64>,
    state: Mutex<State>,
}

impl CteExchange {
    pub fn new(count: usize, pipelines: usize, batch_scan: bool, preferred: Option<u64>) -> Self {
        Self {
            count,
            batch_scan,
            closed: AtomicBool::new(false),
            rows_read: (0..count).map(|_| AtomicU64::default()).collect(),
            target_rows: if batch_scan {
                preferred.unwrap_or(u64::MAX)
            } else {
                1
            },
            state: Mutex::new(State {
                readers: (0..count)
                    .map(|_| Reader {
                        tasks: 1,
                        pending: false,
                        waiting: Vec::new(),
                    })
                    .collect(),
                // Count each pipeline once now, including UNION arms that
                // won't be scheduled until the earlier ones finish.
                producers: pipelines,
                ..State::default()
            }),
        }
    }

    pub fn start_producer(&self, tasks: usize) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .producers += tasks - 1;
    }

    pub fn start_reader(&self, index: usize, tasks: usize) {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).readers[index].tasks = tasks;
    }

    /// Also called for source batches with no surviving output rows.
    pub fn advance(&self, minimum: u64) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if minimum <= state.minimum {
            return;
        }
        state.minimum = minimum;
        if !state.pending() {
            // With batch-indexed readers preserve the source boundary even
            // when filters left a short final chunk. Otherwise the next UNION
            // arm can fill that packet and change the downstream COPY batches.
            let ready = if self.batch_scan && !state.batch.chunks.is_empty() {
                state.publish()
            } else {
                state.ready_producers()
            };
            drop(state);
            wake(ready);
        }
    }

    /// A blocked push has no effects. The same chunk is retried, so delivery
    /// to direct consumers and materialization must happen only after success.
    pub fn send(&self, chunk: &DataChunk, index: u64, interrupt: &InterruptState) -> SinkResult {
        const MAX_BATCH_BYTES: usize = 4 * 1024 * 1024;
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.readers.iter().all(|reader| reader.tasks == 0) {
            return SinkResult::Finished;
        }
        if state.pending() || index > state.minimum {
            state.waiting.push((index, interrupt.clone()));
            return SinkResult::Blocked;
        }
        // Keep a single packet in flight. For wide rows bound it by bytes
        // as well as by the downstream sink's preferred row group size.
        state.produced_rows += chunk.len() as u64;
        state.batch.rows += chunk.len() as u64;
        state.batch.bytes = state.batch.bytes.saturating_add(chunk.allocation_size());
        state.batch.chunks.push_back(chunk.clone());
        if state.batch.rows >= self.target_rows || state.batch.bytes >= MAX_BATCH_BYTES {
            let waiting = state.publish();
            drop(state);
            wake(waiting);
        }
        SinkResult::NeedMoreInput
    }

    pub fn receive(
        &self,
        index: usize,
        cursor: &mut BatchCursor,
        output: &mut DataChunk,
        interrupt: &InterruptState,
    ) -> Result<SourceResult> {
        if let Some(chunk) = cursor.chunks.pop_front() {
            *output = chunk;
            self.rows_read[index].fetch_add(output.len() as u64, Ordering::Relaxed);
            return Ok(SourceResult::HaveMoreOutput);
        }
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.readers[index].pending {
            if state.producers == 0 || state.readers[index].tasks == 0 {
                return Ok(SourceResult::Finished);
            }
            // An idle worker must retire its previous batch. The earliest
            // it could claim next is the first unpublished sequence.
            cursor.index = state.sequence + 1;
            state.readers[index].waiting.push(interrupt.clone());
            return Ok(SourceResult::Blocked);
        }
        cursor.index = state.sequence;
        state.readers[index].pending = false;
        cursor.chunks = if state.pending() {
            state.batch.chunks.clone()
        } else {
            std::mem::take(&mut state.batch.chunks)
        };
        let ready = state.release();
        drop(state);
        wake(ready);
        *output = cursor
            .chunks
            .pop_front()
            .ok_or_else(|| Error::internal("Published an empty CTE batch"))?;
        self.rows_read[index].fetch_add(output.len() as u64, Ordering::Relaxed);
        Ok(SourceResult::HaveMoreOutput)
    }

    /// `PipelineBroadcastExchange::ScanProgress`. Once the last producer
    /// finishes we know the actual total, including partial batches.
    #[allow(clippy::cast_precision_loss, reason = "estimated scan progress")]
    pub fn progress(&self, index: usize, estimate: u64) -> f64 {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let done = self.rows_read[index].load(Ordering::Relaxed);
        let mut total = state.produced_rows.max(1);
        if state.producers > 0 {
            total = total.max(if (1..1 << 48).contains(&estimate) {
                estimate
            } else {
                done.saturating_add(1)
            });
        }
        done.min(total) as f64 / total as f64
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// A LIMIT can close a reader while a producer is waiting for it.
    pub fn close(&self, index: usize) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let reader = &mut state.readers[index];
        reader.tasks -= 1;
        if reader.tasks != 0 {
            return;
        }
        let claimed = std::mem::take(&mut reader.pending);
        if state.readers.iter().all(|reader| reader.tasks == 0) {
            self.closed.store(true, Ordering::Release);
        } else if !claimed {
            return;
        }
        let ready = state.release();
        drop(state);
        wake(ready);
    }

    pub fn finish(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.producers -= 1;
        if state.producers > 0 {
            return;
        }
        let waiting = if !state.pending() && !state.batch.chunks.is_empty() {
            state.publish()
        } else {
            state
                .readers
                .iter_mut()
                .flat_map(|reader| std::mem::take(&mut reader.waiting))
                .collect()
        };
        drop(state);
        wake(waiting);
    }
}
