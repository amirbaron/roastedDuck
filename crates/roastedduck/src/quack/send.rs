//! Sends the batches of an INSERT, whose statement already waits for them at the server
//! (`QuackSendDataEmitter`).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use roastedduck_common::{Error, Result};
use roastedduck_execution::parallel::InterruptState;
use roastedduck_quack::message::{FetchRequest, MessageBytes, Request, SendDataRequest, encode_send_data};
use roastedduck_quack::payload::ChunkPayload;

use super::client::{Caller, ClientConnection};
use super::helpers::Helpers;
use super::rebalancer::BatchEmitter;
use super::{DebugDelay, INTERRUPT_INTERVAL, settings};

/// The rows of one INSERT on their way.
#[derive(Debug)]
pub(super) struct Sender {
    shared: Arc<Shared>,
    /// What the statement said how many rows it inserted.
    inserted: AtomicU64,
}

#[derive(Debug)]
struct Shared {
    connection: Arc<ClientConnection>,
    caller: Caller,
    /// The name of the stream in the statement.
    stream_id: String,
    query_uuid: i128,
    /// The bytes that may be on their way or wait for a thread, or 0 for no limit.
    room: u64,
    helpers: Helpers,
    delay: DebugDelay,
    queue: Mutex<Queue>,
    /// Signals a new batch, one that arrived, and the end.
    changed: Condvar,
}

#[derive(Debug, Default)]
struct Queue {
    waiting: VecDeque<MessageBytes>,
    in_flight: usize,
    /// The bytes that wait or are on their way.
    bytes: u64,
    /// The threads without work.
    idle: usize,
    /// The tasks that have a batch the queue had no room for.
    blocked: Vec<InterruptState>,
    error: Option<Error>,
    is_closed: bool,
    /// The statement at the server ended by itself.
    is_finished: bool,
}

impl Sender {
    pub(super) fn new(
        connection: Arc<ClientConnection>,
        caller: Caller,
        stream_id: String,
        query_uuid: i128,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                room: connection.stream_buffer_bytes(),
                helpers: Helpers::new("quack-send", caller.async_threads()),
                connection,
                caller,
                stream_id,
                query_uuid,
                delay: DebugDelay::of_client(settings::DEBUG_SEND_DELAY),
                queue: Mutex::default(),
                changed: Condvar::new(),
            }),
            inserted: AtomicU64::new(u64::MAX),
        }
    }

    /// The rows the statement inserted, if it said so.
    pub(super) fn inserted(&self) -> Option<u64> {
        Some(self.inserted.load(Ordering::Acquire)).filter(|&rows| rows != u64::MAX)
    }
}

impl Shared {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The work of one thread.
    fn send_batches(&self) {
        let mut queue = self.queue();
        loop {
            let Some(message) = queue.waiting.pop_front() else {
                if queue.is_closed {
                    return;
                }
                queue.idle += 1;
                queue = self.changed.wait(queue).unwrap_or_else(PoisonError::into_inner);
                queue.idle -= 1;
                continue;
            };
            queue.in_flight += 1;
            drop(queue);
            let sent = self
                .delay
                .wait(&self.caller)
                .and_then(|()| self.connection.send_data(&self.caller, message.as_slice()));
            let bytes = message.as_slice().len() as u64;
            drop(message);
            queue = self.queue();
            queue.in_flight -= 1;
            queue.bytes -= bytes;
            if let Err(error) = sent {
                queue.error.get_or_insert(error);
                queue.drop_waiting();
            }
            let blocked = std::mem::take(&mut queue.blocked);
            drop(queue);
            for task in blocked {
                task.callback();
            }
            queue = self.queue();
            self.changed.notify_all();
        }
    }

    /// Waits until everything arrived.
    fn drain(&self) -> Result<()> {
        let mut queue = self.queue();
        loop {
            if let Some(error) = &queue.error {
                return Err(error.clone());
            }
            if queue.waiting.is_empty() && queue.in_flight == 0 {
                return Ok(());
            }
            self.caller.check()?;
            queue = self
                .changed
                .wait_timeout(queue, INTERRUPT_INTERVAL)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    fn close(&self) {
        self.queue().is_closed = true;
        self.changed.notify_all();
    }
}

impl Queue {
    fn push(&mut self, message: MessageBytes) {
        self.bytes += message.as_slice().len() as u64;
        self.waiting.push_back(message);
    }

    fn drop_waiting(&mut self) {
        for message in self.waiting.drain(..) {
            self.bytes -= message.as_slice().len() as u64;
        }
    }
}

impl BatchEmitter for Sender {
    fn emit(
        &self,
        index: u64,
        batch: ChunkPayload,
        task: Option<&InterruptState>,
    ) -> Result<Option<ChunkPayload>> {
        let shared = &self.shared;
        let mut queue = shared.queue();
        if let Some(error) = &queue.error {
            return Err(error.clone());
        }
        if shared.room > 0 && queue.bytes >= shared.room {
            queue.blocked.extend(task.cloned());
            return Ok(Some(batch));
        }
        if settings::client_number(settings::DEBUG_DROP_BATCH) == index {
            return Ok(None);
        }
        let message = encode_send_data(
            SendDataRequest {
                stream_id: shared.stream_id.clone(),
                chunks: batch,
                total_batches: None,
                batch_index: Some(index),
            },
            shared.connection.id(),
            shared.caller.query_id(),
        )?;
        if settings::client_number(settings::DEBUG_DUPLICATE_SENDS) > 0 {
            queue.push(MessageBytes::from(message.as_slice().to_vec()));
        }
        queue.push(message);
        let needs_thread = queue.waiting.len() > queue.idle;
        drop(queue);
        if needs_thread {
            let helper = Arc::clone(shared);
            shared.helpers.add(move || helper.send_batches())?;
        }
        shared.changed.notify_all();
        Ok(None)
    }

    /// Tells the server how many batches there were, so that a lost one fails the statement,
    /// and takes the statement's result, so that its failure is one here.
    fn finish(&self, total: u64) -> Result<()> {
        let shared = &self.shared;
        shared.drain()?;
        let end = Request::SendData(SendDataRequest {
            stream_id: shared.stream_id.clone(),
            chunks: Vec::new(),
            total_batches: Some(total),
            batch_index: None,
        });
        let message = end.encode(shared.connection.id(), shared.caller.query_id())?;
        shared.connection.send_data(&shared.caller, &message)?;
        let result = shared.connection.fetch(
            &shared.caller,
            FetchRequest {
                query_uuid: shared.query_uuid,
                batch_index: 1,
                ack_index: 1,
            },
        )?;
        let row = result
            .rows
            .iter()
            .find(|chunk| !chunk.is_empty() && !chunk.columns().is_empty());
        if let Some(rows) = row.and_then(|chunk| chunk.column(0).get_value(0).as_i64()) {
            self.inserted.store(rows.cast_unsigned(), Ordering::Release);
        }
        shared.queue().is_finished = true;
        Ok(())
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        let is_finished = self.shared.queue().is_finished;
        if !is_finished {
            self.shared.caller.abandon();
            self.shared.queue().drop_waiting();
        }
        self.shared.close();
        self.shared.helpers.join();
        if !is_finished {
            // The statement would wait for a batch until the next one comes.
            self.shared
                .connection
                .cancel(&self.shared.caller, self.shared.query_uuid);
        }
    }
}
