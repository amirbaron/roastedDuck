//! The chunks a streaming result collector buffers for the client (DuckDB's
//! `BufferedData`, `SimpleBufferedData` and `BatchedBufferedData`, `main/buffered_data`).
//!
//! The collector's sink appends chunks until `streaming_buffer_size` bytes are buffered,
//! then blocks: its task is descheduled with its chunk until a fetch has taken enough
//! chunks out (`UnblockSinks`), so a query whose result is read slowly does not run ahead
//! of the reader.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, MutexGuard, PoisonError};

use roastedduck_common::{Error, Result};
use roastedduck_types::DataChunk;

use crate::parallel::InterruptState;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The buffer of a streaming result whose rows arrive in order or need none
/// (`SimpleBufferedData`, filled by `PhysicalBufferedCollector`).
#[derive(Debug)]
pub struct SimpleBufferedData {
    decision: StreamDecision,
    state: Mutex<SimpleState>,
    /// `max_streaming_buffer_size`.
    buffer_size: usize,
}

#[derive(Debug, Default)]
struct SimpleState {
    chunks: VecDeque<DataChunk>,
    buffered_count: usize,
    /// A blocked producer has already handed over its finished chunk.
    blocked_sinks: VecDeque<(InterruptState, DataChunk)>,
    /// The bytes of the blocked producers' chunks.
    parked_count: usize,
    /// The most bytes held at once, the blocked producers' chunks included.
    peak_count: usize,
}

impl SimpleState {
    fn fits(&self, bytes: usize, capacity: usize) -> bool {
        self.buffered_count == 0 || bytes <= capacity.saturating_sub(self.buffered_count)
    }

    fn append(&mut self, chunk: DataChunk) {
        self.buffered_count += chunk.allocation_size();
        self.chunks.push_back(chunk);
        self.update_peak();
    }

    fn park(&mut self, sink: InterruptState, chunk: DataChunk) {
        self.parked_count += chunk.allocation_size();
        self.blocked_sinks.push_back((sink, chunk));
        self.update_peak();
    }

    fn update_peak(&mut self) {
        self.peak_count = self.peak_count.max(self.buffered_count + self.parked_count);
    }

    /// Reserve space in queue order before waking any producer. The
    /// callbacks acquire the executor lock and must run outside this lock.
    fn restartable(&mut self, capacity: usize) -> Vec<InterruptState> {
        let mut wake = Vec::new();
        while let Some((_, chunk)) = self.blocked_sinks.front() {
            if !self.fits(chunk.allocation_size(), capacity) {
                break;
            }
            let Some((task, chunk)) = self.blocked_sinks.pop_front() else { break };
            self.parked_count -= chunk.allocation_size();
            self.append(chunk);
            wake.push(task);
        }
        wake
    }
}

impl SimpleBufferedData {
    fn new(buffer_size: usize) -> Self {
        Self {
            decision: StreamDecision::default(),
            state: Mutex::default(),
            buffer_size,
        }
    }

    /// `BufferSaturated`: a queued unit is readable when the next one won't fit.
    fn buffer_is_full(&self) -> bool {
        let state = lock(&self.state);
        !state.chunks.is_empty()
            && (state.buffered_count >= self.buffer_size || !state.blocked_sinks.is_empty())
    }

    fn unblock_sinks(&self) {
        let wake = lock(&self.state).restartable(self.buffer_size);
        for task in wake {
            task.callback();
        }
    }

    fn scan(&self) -> Option<DataChunk> {
        let mut state = lock(&self.state);
        let chunk = state.chunks.pop_front()?;
        state.buffered_count -= chunk.allocation_size();
        if state.buffered_count < (self.buffer_size / 2).max(1) {
            let wake = state.restartable(self.buffer_size);
            drop(state);
            for task in wake {
                task.callback();
            }
        }
        Some(chunk)
    }

    /// `AppendOrBlock`: even a single oversize unit can make progress.
    /// On a blocked return the caller must resume after this chunk.
    pub fn sink(&self, chunk: &DataChunk, interrupt_state: &InterruptState) -> bool {
        let chunk = chunk.compacted();
        let mut state = lock(&self.state);
        let fits = state.fits(chunk.allocation_size(), self.buffer_size) || !interrupt_state.can_block();
        if fits {
            state.append(chunk);
        } else {
            state.park(interrupt_state.clone(), chunk);
        }
        let wake = !fits || state.buffered_count >= self.buffer_size;
        drop(state);
        if wake {
            interrupt_state.wake_query_thread();
        }
        fits
    }
}

/// A batch whose chunks wait until every earlier batch was read (`InProgressBatch`).
#[derive(Debug, Default)]
struct InProgressBatch {
    chunks: VecDeque<DataChunk>,
    /// Whether the sink moved past the batch (`NextBatch` was called).
    completed: bool,
}

/// The buffer of a streaming result whose rows keep the order of their batch indices,
/// collected by several threads (`BatchedBufferedData`, filled by
/// `PhysicalBufferedBatchCollector`): the minimum batch goes to the read queue, the
/// others wait in the buffer.
#[derive(Debug)]
pub struct BatchedBufferedData {
    decision: StreamDecision,
    state: Mutex<BatchedState>,
    /// 60% of `streaming_buffer_size`.
    read_queue_capacity: usize,
    /// 40% of `streaming_buffer_size`.
    buffer_capacity: usize,
}

#[derive(Debug, Default)]
struct BatchedState {
    /// The chunks of batches above the minimum (`buffer`).
    buffer: BTreeMap<u64, InProgressBatch>,
    buffer_byte_count: usize,
    /// The chunks that can be read (`read_queue`).
    read_queue: VecDeque<DataChunk>,
    read_queue_byte_count: usize,
    blocked_sinks: BTreeMap<u64, InterruptState>,
    min_batch: u64,
    /// Verifies that the order is kept.
    lowest_moved_batch: u64,
    /// The most bytes held at once.
    peak_byte_count: usize,
}

impl BatchedBufferedData {
    fn new(total_buffer_size: usize) -> Self {
        Self {
            decision: StreamDecision::default(),
            state: Mutex::default(),
            read_queue_capacity: (total_buffer_size as f64 * 0.6) as usize,
            buffer_capacity: (total_buffer_size as f64 * 0.4) as usize,
        }
    }

    /// `ShouldBlockBatch`.
    fn should_block_batch(&self, state: &BatchedState, batch: u64) -> bool {
        if state.min_batch == batch {
            // The minimum batch goes on while the read queue has room.
            return state.read_queue_byte_count >= self.read_queue_capacity;
        }
        state.buffer_byte_count >= self.buffer_capacity
    }

    /// `BufferIsEmpty`: whether the read queue is empty.
    fn buffer_is_empty(&self) -> bool {
        lock(&self.state).read_queue.is_empty()
    }

    /// Reschedules the blocked sinks that have room again (`UnblockSinks`).
    fn unblock_sinks(&self) {
        let mut state = lock(&self.state);
        let unblocked: Vec<u64> = state
            .blocked_sinks
            .keys()
            .copied()
            .filter(|&batch| !self.should_block_batch(&state, batch))
            .collect();
        for batch in unblocked {
            if let Some(blocked_sink) = state.blocked_sinks.remove(&batch) {
                blocked_sink.callback();
            }
        }
    }

    /// Moves the batches up to the minimum to the read queue, in order
    /// (`MoveCompletedBatches`).
    fn move_completed_batches(state: &mut BatchedState) -> Result<()> {
        let movable: Vec<u64> = state
            .buffer
            .keys()
            .copied()
            .take_while(|&batch| batch <= state.min_batch)
            .collect();
        for batch_index in movable {
            let Some(in_progress) = state.buffer.remove(&batch_index) else {
                continue;
            };
            let mut batch_allocation_size = 0;
            for chunk in in_progress.chunks {
                batch_allocation_size += chunk.allocation_size();
                state.read_queue.push_back(chunk);
            }
            if state.lowest_moved_batch > batch_index {
                return Err(Error::internal(format!(
                    "Lowest moved batch is {}, attempted to move {batch_index} afterwards\nAttempted to move chunks, of {batch_allocation_size} bytes in total\nmin_batch is {}",
                    state.lowest_moved_batch, state.min_batch
                )));
            }
            state.lowest_moved_batch = batch_index;
            state.buffer_byte_count -= batch_allocation_size;
            state.read_queue_byte_count += batch_allocation_size;
        }
        Ok(())
    }

    /// `UpdateMinBatchIndex`.
    pub fn update_min_batch_index(
        &self,
        min_batch_index: u64,
        interrupt_state: &InterruptState,
    ) -> Result<()> {
        let mut state = lock(&self.state);
        let new_min_batch = state.min_batch.max(min_batch_index);
        if new_min_batch == state.min_batch {
            return Ok(());
        }
        state.min_batch = new_min_batch;
        let was_empty = state.read_queue.is_empty();
        Self::move_completed_batches(&mut state)?;
        if was_empty && !state.read_queue.is_empty() {
            interrupt_state.wake_query_thread();
        }
        Ok(())
    }

    /// `CompleteBatch`.
    pub fn complete_batch(&self, batch: u64) {
        if let Some(in_progress) = lock(&self.state).buffer.get_mut(&batch) {
            in_progress.completed = true;
        }
    }

    /// `Scan`: the next chunk of the read queue.
    fn scan(&self) -> Option<DataChunk> {
        let mut state = lock(&self.state);
        let chunk = state.read_queue.pop_front()?;
        state.read_queue_byte_count -= chunk.allocation_size();
        Some(chunk)
    }

    /// The sink's step (`PhysicalBufferedBatchCollector::Sink`) for a chunk of `batch`:
    /// appends a copy of it, or blocks while its queue is full.
    pub fn sink(&self, chunk: &DataChunk, batch: u64, interrupt_state: &InterruptState) -> Result<bool> {
        let mut state = lock(&self.state);
        if self.should_block_batch(&state, batch) && interrupt_state.can_block() {
            state.blocked_sinks.insert(batch, interrupt_state.clone());
            return Ok(false);
        }
        // `Append`.
        let chunk = chunk.compacted();
        let allocation_size = chunk.allocation_size();
        if state.min_batch == batch {
            if state
                .buffer
                .keys()
                .next()
                .is_some_and(|&first| first < state.min_batch)
            {
                return Err(Error::internal("Batches remaining in buffer"));
            }
            let was_empty = state.read_queue.is_empty();
            state.read_queue.push_back(chunk);
            state.read_queue_byte_count += allocation_size;
            if was_empty {
                // A fetch waiting for a chunk to read can go on.
                interrupt_state.wake_query_thread();
            }
        } else {
            let in_progress = state.buffer.entry(batch).or_default();
            in_progress.completed = false;
            in_progress.chunks.push_back(chunk);
            state.buffer_byte_count += allocation_size;
        }
        state.peak_byte_count = state
            .peak_byte_count
            .max(state.read_queue_byte_count + state.buffer_byte_count);
        Ok(true)
    }
}

/// The buffer a streaming result reads from (`BufferedData`).
#[derive(Debug)]
pub enum BufferedData {
    Simple(SimpleBufferedData),
    Batched(BatchedBufferedData),
}

/// Before a pending streaming result is fetched, the first chunk stays
/// with its producing task. No output is consumed until the caller starts
/// draining. An abandoned handle simply cancels those tasks.
#[derive(Debug, Default)]
struct StreamDecision {
    draining: std::sync::atomic::AtomicBool,
    waiting: Mutex<Vec<InterruptState>>,
}

impl BufferedData {
    fn decision(&self) -> &StreamDecision {
        match self {
            Self::Simple(data) => &data.decision,
            Self::Batched(data) => &data.decision,
        }
    }

    pub(crate) fn park_undecided(&self, interrupt: &InterruptState) -> bool {
        let decision = self.decision();
        if decision.draining.load(Ordering::Acquire) || !interrupt.can_block() {
            return false;
        }
        let mut waiting = lock(&decision.waiting);
        if decision.draining.load(Ordering::Acquire) {
            return false;
        }
        waiting.push(interrupt.clone());
        true
    }

    /// After the pipelines finish, an empty stream can complete without a fetch.
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Simple(data) => lock(&data.state).chunks.is_empty(),
            Self::Batched(data) => data.buffer_is_empty(),
        }
    }

    pub fn decide_draining(&self) {
        let decision = self.decision();
        if !decision.draining.swap(true, Ordering::AcqRel) {
            let waiting = std::mem::take(&mut *lock(&decision.waiting));
            for task in waiting {
                task.callback();
            }
        }
    }

    /// A buffer for a collector that keeps arrival order (`SimpleBufferedData`).
    pub fn simple(buffer_size: usize) -> Self {
        Self::Simple(SimpleBufferedData::new(buffer_size))
    }

    /// A buffer for a collector that orders batches (`BatchedBufferedData`).
    pub fn batched(buffer_size: usize) -> Self {
        Self::Batched(BatchedBufferedData::new(buffer_size))
    }

    /// Whether a chunk can be fetched without running the query
    /// (`ExecuteTaskInternal`'s first check): the simple buffer is full, the batched read
    /// queue is not empty.
    pub fn chunk_ready_before_execution(&self) -> bool {
        match self {
            Self::Simple(data) => data.buffer_is_full(),
            Self::Batched(data) => !data.buffer_is_empty(),
        }
    }

    /// Whether a chunk can be fetched after running the query for a step
    /// (`ExecuteTaskInternal`'s second check).
    pub fn chunk_ready_after_execution(&self) -> bool {
        match self {
            Self::Simple(data) => data.buffer_is_full(),
            Self::Batched(data) => !data.buffer_is_empty(),
        }
    }

    /// Reschedules blocked sinks that have room again (`UnblockSinks`).
    pub fn unblock_sinks(&self) {
        match self {
            Self::Simple(data) => data.unblock_sinks(),
            Self::Batched(data) => data.unblock_sinks(),
        }
    }

    /// The most bytes the buffer held at once (`PeakStreamingBytes`).
    pub fn peak_bytes(&self) -> u64 {
        let bytes = match self {
            Self::Simple(data) => lock(&data.state).peak_count,
            Self::Batched(data) => lock(&data.state).peak_byte_count,
        };
        bytes as u64
    }

    /// The next chunk for the client, `None` when nothing is buffered (`Scan`).
    pub fn scan(&self) -> Option<DataChunk> {
        match self {
            Self::Simple(data) => data.scan(),
            Self::Batched(data) => data.scan(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roastedduck_types::{Value, Vector};
    use std::sync::Weak;

    fn row(value: i32) -> Result<DataChunk> {
        Ok(DataChunk::new(vec![Vector::constant(&Value::integer(value))?], 1))
    }

    #[test]
    fn simple_buffer_parks_the_first_chunk_that_would_exceed_capacity() -> Result<()> {
        let buffer = SimpleBufferedData::new(14);
        let task = InterruptState::task(Weak::new(), 0);
        for i in 0..3 {
            assert!(buffer.sink(&row(i)?, &task));
        }
        assert!(!buffer.sink(&row(3)?, &task));
        assert_eq!(lock(&buffer.state).buffered_count, 12);
        for i in 0..4 {
            let chunk = buffer.scan().expect("one chunk per input");
            assert_eq!(chunk.column(0).get_value(0), Value::integer(i));
            // After one pop 8 bytes remain, after two only 4, below the
            // 7-byte low-water mark. The fourth chunk is deposited then.
            assert_eq!(buffer.buffer_is_full(), i == 0);
        }
        assert!(buffer.scan().is_none());
        Ok(())
    }

    #[test]
    fn simple_buffer_allows_an_oversize_chunk_when_empty() -> Result<()> {
        for cap in [0, 1, 4] {
            let buffer = SimpleBufferedData::new(cap);
            let task = InterruptState::task(Weak::new(), 0);
            assert!(!buffer.buffer_is_full());
            assert!(buffer.sink(&row(1)?, &task));
            assert!(!buffer.sink(&row(2)?, &task));
            assert!(buffer.scan().is_some());
            assert!(buffer.scan().is_some());
            assert!(!buffer.buffer_is_full());
        }
        Ok(())
    }
}
