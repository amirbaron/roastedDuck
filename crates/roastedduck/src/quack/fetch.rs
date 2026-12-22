//! Reads the batches of a query ahead of the scan that uses them (`QuackFetcher`).

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_quack::message::{FetchRequest, FetchResponse};
use roastedduck_quack::stream_buffer::{Claim, DenseSet, Pop, StreamBuffer};
use roastedduck_types::DataChunk;

use super::client::{Caller, ClientConnection};
use super::helpers::Helpers;
use super::{DebugDelay, settings};

/// The batches of one query on their way.
#[derive(Debug)]
pub(super) struct Fetcher(Arc<Shared>);

#[derive(Debug)]
struct Shared {
    connection: Arc<ClientConnection>,
    caller: Caller,
    query_uuid: i128,
    read_ahead: ReadAhead,
    helpers: Helpers,
    delay: DebugDelay,
    buffer: StreamBuffer<Vec<DataChunk>>,
    progress: Mutex<Progress>,
    /// Signals that there is room for another batch, or that there will be no more.
    changed: Condvar,
}

/// How many batches may be on their way or wait in the buffer at a time.
#[derive(Clone, Copy, Debug)]
struct ReadAhead {
    /// One for each task of the scan, however large they are.
    min: usize,
    max: usize,
    /// What they may take together, or 0 for no limit.
    bytes: u64,
}

impl ReadAhead {
    /// DuckDB reads as many batches as it has threads for (`GetReadAheadDepth`), of 32 MiB each.
    /// That is for a slow network, where many small batches should be on their way. The large
    /// ones only fill the memory.
    fn depth(self, largest: u64) -> usize {
        match self.bytes.checked_div(largest) {
            Some(count) if self.bytes > 0 => usize::try_from(count)
                .unwrap_or(usize::MAX)
                .clamp(self.min, self.max),
            _ => self.max,
        }
    }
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
    /// The bytes of the largest batch so far.
    largest: u64,
    /// No more requests: the result ended, failed, or nobody wants it.
    has_ended: bool,
    /// The number of batches, which the server tells with the end of the result.
    total: Option<u64>,
}

impl Fetcher {
    /// Starts to fetch the batches after `first`, which came with the answer to the query.
    pub(super) fn start(
        connection: Arc<ClientConnection>,
        caller: Caller,
        query_uuid: i128,
        first: &[DataChunk],
    ) -> Result<Self> {
        let threads = caller.async_threads();
        let read_ahead = match usize::try_from(settings::client_number(settings::FETCH_READ_AHEAD)) {
            Ok(0) => ReadAhead {
                min: caller.threads().min(threads),
                max: threads,
                bytes: connection.stream_buffer_bytes(),
            },
            depth => ReadAhead {
                min: 1,
                max: depth.unwrap_or(usize::MAX),
                bytes: 0,
            },
        };
        let shared = Arc::new(Shared {
            connection,
            caller,
            query_uuid,
            read_ahead,
            helpers: Helpers::new("quack-fetch", threads),
            delay: DebugDelay::of_client(settings::DEBUG_FETCH_DELAY),
            // The number of batches is limited instead.
            buffer: StreamBuffer::new(0),
            progress: Mutex::new(Progress {
                largest: size_of(first),
                ..Progress::default()
            }),
            changed: Condvar::new(),
        });
        shared.add_thread()?;
        Ok(Self(shared))
    }

    pub(super) fn claim(&self) -> Claim {
        self.0.buffer.claim()
    }

    /// Takes a claimed batch if it is there, which makes room for the next one.
    pub(super) fn pop(&self, claim: Claim) -> Pop<Vec<DataChunk>> {
        let popped = self.0.buffer.pop(claim);
        if matches!(popped, Pop::Batch(..)) {
            self.0.progress().outstanding -= 1;
            self.0.changed.notify_one();
        }
        popped
    }

    /// See [`StreamBuffer::wake_when_ready`].
    pub(super) fn wake_when_ready(&self, claim: Claim, wake: Box<dyn FnOnce() + Send>) -> bool {
        self.0.buffer.wake_when_ready(claim, || wake)
    }

    /// Whether every batch arrived.
    pub(super) fn is_complete(&self) -> bool {
        self.0.buffer.is_finished() && self.0.buffer.error().is_none()
    }
}

impl Drop for Fetcher {
    /// Ends the requests and waits for their threads.
    fn drop(&mut self) {
        self.0.end();
        if !self.is_complete() {
            // An answer may take as long as the query; the server gives it when it learns that
            // nobody wants it. If it does not, the threads stop waiting.
            self.0.connection.cancel(&self.0.caller, self.0.query_uuid);
            self.0.caller.abandon();
        }
        self.0.helpers.join();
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

    fn add_thread(self: &Arc<Self>) -> Result<()> {
        let shared = Arc::clone(self);
        self.helpers.add(move || shared.run())
    }

    /// Fetches batches until there are no more.
    fn run(self: &Arc<Self>) {
        while let Some((request, has_room)) = self.next_request() {
            if has_room {
                // This thread is there, so it cannot fail.
                let _ = self.add_thread();
            }
            let outcome = self.connection.fetch(&self.caller, request).and_then(|response| {
                // Before the batch is published, so that batches come in another order.
                self.delay.wait(&self.caller)?;
                check(&request, response)
            });
            self.finish_request(request.batch_index, outcome);
        }
    }

    /// Waits for room for another batch, and tells whether there is room for one more. Requests
    /// go out in the order in which the scan threads want the batches.
    fn next_request(&self) -> Option<(FetchRequest, bool)> {
        let mut progress = self
            .changed
            .wait_while(self.progress(), |progress| {
                !progress.has_ended && progress.outstanding >= self.read_ahead.depth(progress.largest)
            })
            .unwrap_or_else(PoisonError::into_inner);
        if progress.has_ended {
            return None;
        }
        progress.last_requested += 1;
        progress.in_flight += 1;
        progress.outstanding += 1;
        let request = FetchRequest {
            query_uuid: self.query_uuid,
            batch_index: progress.last_requested,
            ack_index: progress.received.contiguous(),
        };
        let has_room = progress.outstanding < self.read_ahead.depth(progress.largest);
        Some((request, has_room))
    }

    fn finish_request(&self, index: u64, outcome: Result<Fetched>) {
        let batch = match outcome {
            Ok(Fetched::Batch(chunks)) => {
                let bytes = size_of(&chunks);
                self.buffer.push(index, chunks, 0);
                Some(bytes)
            }
            Ok(Fetched::End { total }) => {
                let mut progress = self.progress();
                progress.has_ended = true;
                progress.total = progress.total.or(total);
                None
            }
            Err(error) => {
                self.buffer.fail(error);
                self.end();
                None
            }
        };
        let mut progress = self.progress();
        progress.in_flight -= 1;
        if let Some(bytes) = batch {
            progress.received.insert(index);
            progress.largest = progress.largest.max(bytes);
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

fn size_of(batch: &[DataChunk]) -> u64 {
    batch.iter().map(|chunk| chunk.allocation_size() as u64).sum()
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
