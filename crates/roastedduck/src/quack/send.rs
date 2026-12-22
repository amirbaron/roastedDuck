//! Sends the batches of an INSERT, whose statement already waits for them at the server
//! (`QuackSendDataEmitter`).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_execution::parallel::InterruptState;
use roastedduck_quack::message::{FetchRequest, MessageBytes, Request, SendDataRequest, encode_send_data};
use roastedduck_quack::payload::ChunkPayload;

use super::client::{Caller, ClientConnection};
use super::rebalancer::BatchEmitter;
use super::{DebugDelay, INTERRUPT_INTERVAL, settings};

/// The rows of one INSERT on their way.
#[derive(Debug)]
pub(super) struct Sender {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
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
    /// The batches that may wait for a thread.
    room: usize,
    delay: DebugDelay,
    queue: Mutex<Queue>,
    /// Signals a new batch, one that arrived, and the end.
    changed: Condvar,
}

#[derive(Debug, Default)]
struct Queue {
    waiting: VecDeque<MessageBytes>,
    in_flight: usize,
    /// The tasks that have a batch the queue had no room for.
    blocked: Vec<InterruptState>,
    error: Option<Error>,
    is_closed: bool,
    /// The statement at the server ended by itself.
    is_finished: bool,
}

impl Sender {
    pub(super) fn start(
        connection: Arc<ClientConnection>,
        caller: Caller,
        stream_id: String,
        query_uuid: i128,
    ) -> Result<Self> {
        let threads = caller.async_threads();
        let mut sender = Self {
            shared: Arc::new(Shared {
                connection,
                caller,
                stream_id,
                query_uuid,
                room: threads,
                delay: DebugDelay::of_client(settings::DEBUG_SEND_DELAY),
                queue: Mutex::default(),
                changed: Condvar::new(),
            }),
            threads: Vec::with_capacity(threads),
            inserted: AtomicU64::new(u64::MAX),
        };
        for _ in 0..threads {
            let shared = Arc::clone(&sender.shared);
            let thread = std::thread::Builder::new()
                .name("quack-send".to_owned())
                .spawn(move || shared.send_batches())
                .map_err(|error| {
                    Error::new(
                        ErrorKind::Io,
                        format!("Failed to start a thread for Quack: {error}"),
                    )
                });
            match thread {
                Ok(thread) => sender.threads.push(thread),
                // Fewer threads do as well.
                Err(_) if !sender.threads.is_empty() => break,
                Err(error) => return Err(error),
            }
        }
        Ok(sender)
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
                queue = self.changed.wait(queue).unwrap_or_else(PoisonError::into_inner);
                continue;
            };
            queue.in_flight += 1;
            let blocked = std::mem::take(&mut queue.blocked);
            drop(queue);
            wake(&blocked);
            let sent = self
                .delay
                .wait(&self.caller)
                .and_then(|()| self.connection.send_data(&self.caller, message.as_slice()));
            drop(message);
            queue = self.queue();
            queue.in_flight -= 1;
            if let Err(error) = sent {
                queue.error.get_or_insert(error);
                queue.waiting.clear();
                let blocked = std::mem::take(&mut queue.blocked);
                drop(queue);
                wake(&blocked);
                queue = self.queue();
            }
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

fn wake(tasks: &[InterruptState]) {
    for task in tasks {
        task.callback();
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
        if queue.waiting.len() >= shared.room {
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
            queue
                .waiting
                .push_back(MessageBytes::from(message.as_slice().to_vec()));
        }
        queue.waiting.push_back(message);
        drop(queue);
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
        if let Some(rows) = row.and_then(|chunk| chunk.column(0).get_value(0).as_u64()) {
            self.inserted.store(rows, Ordering::Release);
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
            self.shared.queue().waiting.clear();
        }
        self.shared.close();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        if !is_finished {
            // The statement would wait for a batch until the next one comes.
            self.shared
                .connection
                .cancel(&self.shared.caller, self.shared.query_uuid);
        }
    }
}
