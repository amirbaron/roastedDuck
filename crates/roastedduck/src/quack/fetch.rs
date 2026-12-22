//! Reads the batches of a query ahead of the scan that uses them (`QuackFetcher`).

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_quack::message::{FetchRequest, FetchResponse};
use roastedduck_quack::stream_buffer::{Claim, DenseSet, Pop, StreamBuffer};
use roastedduck_types::DataChunk;

use super::client::{Caller, ClientConnection};
use super::{DebugDelay, settings};

/// The batches of one query on their way.
#[derive(Debug)]
pub(super) struct Fetcher {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

#[derive(Debug)]
struct Shared {
    connection: Arc<ClientConnection>,
    caller: Caller,
    query_uuid: i128,
    /// The batches that may be on their way or wait in the buffer at a time.
    depth: usize,
    delay: DebugDelay,
    buffer: StreamBuffer<Vec<DataChunk>>,
    progress: Mutex<Progress>,
    /// Signals that there is room for another batch, or that there will be no more.
    changed: Condvar,
}

#[derive(Debug, Default)]
struct Progress {
    last_requested: u64,
    /// The batches that are on their way.
    in_flight: usize,
    /// These, and those in the buffer.
    outstanding: usize,
    /// What arrived. The server may drop the batches up to the first gap.
    received: DenseSet,
    /// No more requests: the result ended, failed, or nobody wants it.
    has_ended: bool,
    /// The number of batches, which the server tells with the end of the result.
    total: Option<u64>,
}

impl Fetcher {
    /// Starts to fetch the batches after those the query was answered with.
    pub(super) fn start(connection: Arc<ClientConnection>, caller: Caller, query_uuid: i128) -> Result<Self> {
        let threads = caller.async_threads();
        let depth = match usize::try_from(settings::client_number(settings::FETCH_READ_AHEAD)) {
            Ok(0) => threads,
            depth => depth.unwrap_or(usize::MAX),
        };
        let shared = Arc::new(Shared {
            connection,
            caller,
            query_uuid,
            depth,
            delay: DebugDelay::of_client(settings::DEBUG_FETCH_DELAY),
            // The depth limits what is in the buffer.
            buffer: StreamBuffer::new(0),
            progress: Mutex::default(),
            changed: Condvar::new(),
        });
        let mut fetcher = Self {
            shared,
            threads: Vec::new(),
        };
        for _ in 0..threads.min(depth) {
            let shared = Arc::clone(&fetcher.shared);
            let thread = std::thread::Builder::new()
                .name("quack-fetch".to_owned())
                .spawn(move || shared.run());
            match thread {
                Ok(thread) => fetcher.threads.push(thread),
                // The others do the work, only not as fast.
                Err(_) if !fetcher.threads.is_empty() => break,
                Err(error) => {
                    return Err(Error::new(
                        ErrorKind::Io,
                        format!("Failed to start a thread for a Quack scan: {error}"),
                    ));
                }
            }
        }
        Ok(fetcher)
    }

    pub(super) fn claim(&self) -> Claim {
        self.shared.buffer.claim()
    }

    /// Takes a claimed batch if it is there, which makes room for the next one.
    pub(super) fn pop(&self, claim: Claim) -> Pop<Vec<DataChunk>> {
        let popped = self.shared.buffer.pop(claim);
        if matches!(popped, Pop::Batch(..)) {
            self.shared.progress().outstanding -= 1;
            self.shared.changed.notify_one();
        }
        popped
    }

    /// See [`StreamBuffer::wake_when_ready`].
    pub(super) fn wake_when_ready(&self, claim: Claim, wake: Box<dyn FnOnce() + Send>) -> bool {
        self.shared.buffer.wake_when_ready(claim, || wake)
    }

    /// Whether every batch arrived.
    pub(super) fn is_complete(&self) -> bool {
        self.shared.buffer.is_finished() && self.shared.buffer.error().is_none()
    }
}

impl Drop for Fetcher {
    /// Ends the requests and waits for their threads.
    fn drop(&mut self) {
        self.shared.end();
        if !self.is_complete() {
            // An answer may take as long as the query; the server gives it when it learns that
            // nobody wants it. If it does not, the threads stop waiting.
            self.shared
                .connection
                .cancel(&self.shared.caller, self.shared.query_uuid);
            self.shared.caller.abandon();
        }
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

impl Shared {
    fn progress(&self) -> MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn end(&self) {
        self.progress().has_ended = true;
        self.changed.notify_all();
    }

    /// Fetches batches until there are no more.
    fn run(&self) {
        while let Some(request) = self.next_request() {
            let outcome = self.connection.fetch(&self.caller, request).and_then(|response| {
                // Before the batch is published, so that batches come in another order.
                self.delay.wait(&self.caller)?;
                check(&request, response)
            });
            self.finish_request(request.batch_index, outcome);
        }
    }

    /// Waits for room for another batch. Requests go out in the order in which the scan
    /// threads want the batches.
    fn next_request(&self) -> Option<FetchRequest> {
        let mut progress = self
            .changed
            .wait_while(self.progress(), |progress| {
                !progress.has_ended && progress.outstanding >= self.depth
            })
            .unwrap_or_else(PoisonError::into_inner);
        if progress.has_ended {
            return None;
        }
        progress.last_requested += 1;
        progress.in_flight += 1;
        progress.outstanding += 1;
        Some(FetchRequest {
            query_uuid: self.query_uuid,
            batch_index: progress.last_requested,
            ack_index: progress.received.contiguous(),
        })
    }

    fn finish_request(&self, index: u64, outcome: Result<Fetched>) {
        let has_batch = match outcome {
            Ok(Fetched::Batch(chunks)) => {
                self.buffer.push(index, chunks, 0);
                true
            }
            Ok(Fetched::End { total }) => {
                let mut progress = self.progress();
                progress.has_ended = true;
                progress.total = progress.total.or(total);
                false
            }
            Err(error) => {
                self.buffer.fail(error);
                self.end();
                false
            }
        };
        let mut progress = self.progress();
        progress.in_flight -= 1;
        if has_batch {
            progress.received.insert(index);
        } else {
            progress.outstanding -= 1;
        }
        let (is_last, total) = (progress.has_ended && progress.in_flight == 0, progress.total);
        drop(progress);
        self.changed.notify_all();
        if is_last {
            // With the number of batches a lost one is an error.
            self.buffer.finish(total);
        }
    }
}

enum Fetched {
    Batch(Vec<DataChunk>),
    End { total: Option<u64> },
}

fn check(request: &FetchRequest, response: FetchResponse<Vec<DataChunk>>) -> Result<Fetched> {
    if response.rows.is_empty() {
        return Ok(Fetched::End {
            total: response.total_batches,
        });
    }
    let message = match response.batch_index {
        Some(index) if index == request.batch_index => return Ok(Fetched::Batch(response.rows)),
        Some(index) => format!(
            "fetch_response carries batch {index} but batch {} was requested",
            request.batch_index
        ),
        None => "fetch_response with data is missing its batch index".to_owned(),
    };
    Err(Error::new(ErrorKind::Io, message))
}
