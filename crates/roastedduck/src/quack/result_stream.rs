//! The result of a statement on its way to the client (`QuackResultStream`).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use roastedduck_common::{ByteString, Error, Result};
use roastedduck_quack::message::{FetchResponse, MessageBytes};
use roastedduck_quack::payload::ChunkPayload;
use roastedduck_quack::stream_buffer::{Claim, Pop, StreamBuffer};
use roastedduck_types::LogicalType;

/// The batches of one result: the query fills [`Self::buffer`], and the requests of the client
/// empty it.
#[derive(Debug)]
pub(super) struct ResultStream {
    pub buffer: StreamBuffer<ChunkPayload>,
    progress: Mutex<Progress>,
    changed: Condvar,
    /// How many batches the query made. A stream that ends with fewer has lost some.
    announced_total: OnceLock<u64>,
    /// The batches that went out with the answer to PREPARE. The client numbers the ones it
    /// fetches from 1 again.
    inlined: AtomicU64,
    kept: Mutex<Kept>,
    has_ended: AtomicBool,
}

/// The columns of a result.
#[derive(Clone, Debug, Default)]
pub(super) struct Columns {
    pub types: Vec<LogicalType>,
    pub names: Vec<ByteString>,
}

/// How far the statement is.
#[derive(Debug, Default)]
struct Progress {
    /// Set once the statement is planned.
    columns: Option<Columns>,
    /// The statement reads rows the client sends, and will not get further before it does.
    awaits_client: bool,
}

/// Batches the client may ask for again.
#[derive(Debug, Default)]
struct Kept {
    batches: BTreeMap<u64, KeptBatch>,
    rows: u64,
    /// The client has every batch up to this one.
    acknowledged: u64,
    /// Whether to keep those too, for a client that reconnects.
    keep_all: bool,
}

#[derive(Debug)]
struct KeptBatch {
    message: Arc<MessageBytes>,
    rows: u64,
}

impl Kept {
    /// Takes out what the client has. To free it takes a while, so the caller does that
    /// without the lock.
    fn take_acknowledged(&mut self) -> BTreeMap<u64, KeptBatch> {
        if self.keep_all
            || self
                .batches
                .first_key_value()
                .is_none_or(|(&first, _)| first > self.acknowledged)
        {
            return BTreeMap::new();
        }
        let others = self.batches.split_off(&self.acknowledged.saturating_add(1));
        let taken = std::mem::replace(&mut self.batches, others);
        self.rows -= taken.values().map(|batch| batch.rows).sum::<u64>();
        taken
    }
}

/// The answer to a FETCH.
#[derive(Debug)]
pub(super) enum Served {
    Batch(Arc<MessageBytes>),
    /// The result ended before the batch; `total` is how many the client was to fetch.
    End {
        total: Option<u64>,
    },
}

impl ResultStream {
    pub(super) fn new(capacity: u64, keep_all: bool) -> Self {
        Self {
            buffer: StreamBuffer::new(capacity),
            progress: Mutex::default(),
            changed: Condvar::new(),
            announced_total: OnceLock::new(),
            inlined: AtomicU64::new(0),
            kept: Mutex::new(Kept {
                keep_all,
                ..Kept::default()
            }),
            has_ended: AtomicBool::new(false),
        }
    }

    fn progress(&self) -> MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn kept(&self) -> MutexGuard<'_, Kept> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The statement is planned (`SignalBound`).
    pub(super) fn set_columns(&self, columns: Columns) {
        self.progress().columns = Some(columns);
        self.changed.notify_all();
    }

    pub(super) fn has_columns(&self) -> bool {
        self.progress().columns.is_some()
    }

    /// The columns; none as long as the statement waits for the client.
    pub(super) fn columns(&self) -> Columns {
        self.progress().columns.clone().unwrap_or_default()
    }

    /// The statement waits for the client's rows, so it has to be told that it may send them
    /// (`SignalClientDataPending`).
    pub(super) fn set_awaits_client(&self) {
        self.progress().awaits_client = true;
        self.changed.notify_all();
    }

    /// Waits until the statement runs, or for its error if it does not get that far
    /// (`WaitBound`).
    pub(super) fn wait_until_running(&self) -> Result<()> {
        let mut progress = self.progress();
        loop {
            if progress.columns.is_some() || progress.awaits_client {
                return Ok(());
            }
            if let Some(error) = self.buffer.error() {
                return Err(error);
            }
            progress = self
                .changed
                .wait(progress)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    pub(super) fn announce_total(&self, total: u64) {
        let _ = self.announced_total.set(total);
    }

    pub(super) fn fail(&self, error: Error) {
        self.buffer.fail(error);
        // Under the lock, so that a waiter either sees the error or gets the call.
        drop(self.progress());
        self.changed.notify_all();
    }

    /// The query is over and does nothing more. A result that is short of the announced
    /// batches ends with an error.
    pub(super) fn end(&self) {
        self.buffer.finish(self.announced_total.get().copied());
        let progress = self.progress();
        self.has_ended.store(true, Ordering::Release);
        drop(progress);
        self.changed.notify_all();
    }

    /// Waits up to `patience` for the end of the query; returns whether it is over.
    pub(super) fn wait_for_end(&self, patience: Duration) -> bool {
        let progress = self.progress();
        let is_running = |_: &mut Progress| !self.has_ended.load(Ordering::Acquire);
        drop(self.changed.wait_timeout_while(progress, patience, is_running));
        self.has_ended.load(Ordering::Acquire)
    }

    /// Takes the batches that go out with the answer to PREPARE: whole ones, until there are
    /// `max_rows`.
    pub(super) fn take_inline(&self, max_rows: u64) -> Result<Vec<ChunkPayload>> {
        let mut batches = Vec::new();
        let mut rows = 0;
        while rows < max_rows {
            let next = Claim::Batch(batches.len() as u64 + 1);
            match self.buffer.pop(next) {
                Pop::Batch(_, batch) => {
                    rows += batch.rows();
                    batches.push(batch);
                }
                Pop::Empty => self.buffer.wait(next),
                Pop::Finished => break,
                Pop::Failed(error) => return Err(error),
            }
        }
        self.inlined.store(batches.len() as u64, Ordering::Release);
        Ok(batches)
    }

    /// Keeps the batches that went out with the answer to PREPARE, as the answers to FETCH
    /// they would have been.
    pub(super) fn keep_inline(&self, batches: Vec<ChunkPayload>) -> Result<()> {
        for (index, batch) in (1..).zip(batches) {
            self.kept().keep(index, index, batch)?;
        }
        Ok(())
    }

    /// Waits for batch `index` of those the client fetches. `acknowledged` is the last one it
    /// has with all before it.
    ///
    /// A batch is kept until the client has it, so that a request it repeats after a lost
    /// connection gets the same batch.
    pub(super) fn serve(&self, index: u64, acknowledged: u64) -> Result<Served> {
        let inlined = self.inlined.load(Ordering::Acquire);
        let claim = index.saturating_add(inlined);
        let released = {
            let mut kept = self.kept();
            kept.acknowledged = kept.acknowledged.max(acknowledged.saturating_add(inlined));
            kept.take_acknowledged()
        };
        drop(released);
        loop {
            let popped = {
                // Under the lock from the look to the keeping: of two requests for the batch,
                // the second must find it kept.
                let mut kept = self.kept();
                if let Some(batch) = kept.batches.get(&claim) {
                    return Ok(Served::Batch(Arc::clone(&batch.message)));
                }
                match self.buffer.pop(Claim::Batch(claim)) {
                    Pop::Batch(_, batch) => return kept.keep(claim, index, batch).map(Served::Batch),
                    other => other,
                }
            };
            match popped {
                Pop::Failed(error) => return Err(error),
                Pop::Finished => {
                    let total = self.announced_total.get();
                    return Ok(Served::End {
                        total: total.map(|total| total.saturating_sub(inlined)),
                    });
                }
                Pop::Batch(..) | Pop::Empty => self.buffer.wait(Claim::Batch(claim)),
            }
        }
    }

    pub(super) fn kept_rows(&self) -> u64 {
        self.kept().rows
    }

    /// Goes back to keeping only what the client does not have (`DropRetention`).
    pub(super) fn stop_keeping(&self) {
        let mut kept = self.kept();
        kept.keep_all = false;
        let released = kept.take_acknowledged();
        drop(kept);
        drop(released);
    }
}

impl Kept {
    /// Keeps batch `position` of the result as the answer to a request for batch `index`.
    fn keep(&mut self, position: u64, index: u64, batch: ChunkPayload) -> Result<Arc<MessageBytes>> {
        let rows = batch.rows();
        let response = FetchResponse {
            rows: batch,
            total_batches: None,
            batch_index: Some(index),
        };
        let message = Arc::new(response.encode()?);
        self.rows += rows;
        self.batches.insert(
            position,
            KeptBatch {
                message: Arc::clone(&message),
                rows,
            },
        );
        Ok(message)
    }
}
