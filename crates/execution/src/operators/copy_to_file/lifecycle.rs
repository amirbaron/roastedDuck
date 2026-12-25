//! Open output writers while upstream operators produce rows and finish
//! rotated writers while the next file is populated. No worker borrows a
//! sink or partition lock. All callbacks own the state they need.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, mpsc};

use roastedduck_common::{Error, Result};
use roastedduck_function::FunctionClient;
use roastedduck_function::copy::CopyFunctionFileStatistics;
use roastedduck_function::scan_io::{Completion, Pool};

use super::CopyInner;

type Task = Box<dyn FnOnce() -> Result<()> + Send>;
type Stats = Option<CopyFunctionFileStatistics>;

struct Waiting<T> {
    client: Arc<FunctionClient>,
    completion: Completion,
    output: mpsc::Receiver<T>,
}

/// A writer can supply the shared format state for many batches. Publish
/// the writer or its error once, including for inline fallback.
pub(super) struct Pending<T> {
    waiting: Mutex<Option<Waiting<T>>>,
    ready: OnceLock<Result<T>>,
}

impl<T> Pending<T> {
    fn wait(&self) -> Result<T> {
        let job = self
            .waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .ok_or_else(|| Error::internal("COPY operation already consumed"))?;
        job.completion.wait(&job.client)?;
        job.output
            .recv()
            .map_err(|_| Error::internal("COPY worker returned no output"))
    }

    pub(super) fn get(&self) -> Result<&T> {
        self.ready
            .get_or_init(|| self.wait())
            .as_ref()
            .map_err(Clone::clone)
    }

    fn into_result(mut self) -> Result<T> {
        self.ready.take().unwrap_or_else(|| self.wait())
    }
}

pub(super) struct Lifecycle {
    client: Arc<FunctionClient>,
    pool: Pool<Task>,
    limit: usize,
}

impl Lifecycle {
    pub(super) fn new() -> Option<Self> {
        let client = roastedduck_function::file_system::opener()?;
        let configured = client
            .settings()?
            .current_setting("async_threads")
            .ok()?
            .as_i64()?;
        if configured <= 0 {
            return None;
        }
        let workers = usize::try_from(configured)
            .unwrap_or(usize::MAX)
            .min(std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get));
        Some(Self {
            client,
            pool: Pool::new(workers, "copy-file-io", |task: Task| task()),
            // Backpressure bounds the open handles and format buffers kept
            // alive by pending finalizers, even for very small partitions.
            limit: workers.saturating_mul(2),
        })
    }

    /// Runs the opens and finalizers already queued (`WaitForLifecycleTasks`).
    pub(super) fn drain(self) {
        self.pool.drain();
    }
}

pub(super) type Finishing = VecDeque<(Option<usize>, Pending<Stats>)>;

impl CopyInner {
    pub(super) fn submit<T: Send + 'static>(
        &mut self,
        work: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<Pending<T>> {
        let Some(io) = self.io.as_mut() else {
            return Ok(Pending {
                waiting: Mutex::new(None),
                ready: OnceLock::from(Ok(work()?)),
            });
        };
        let (sender, output) = mpsc::channel();
        let task: Task = Box::new(move || {
            let result = work()?;
            // Cancellation can drop the receiver while the operation runs.
            let _ = sender.send(result);
            Ok(())
        });
        let completion = io.pool.schedule(&io.client, vec![task], self.finishing.len())?;
        Ok(Pending {
            ready: OnceLock::new(),
            waiting: Mutex::new(Some(Waiting {
                client: Arc::clone(&io.client),
                completion,
                output,
            })),
        })
    }

    pub(super) fn queue_finalizer(&mut self, index: Option<usize>, job: Pending<Stats>) -> Result<()> {
        self.finishing.push_back((index, job));
        let limit = self.io.as_ref().map_or(1, |io| io.limit);
        if self.finishing.len() >= limit {
            self.finish_next()?;
        }
        Ok(())
    }

    fn finish_next(&mut self) -> Result<()> {
        if let Some((index, job)) = self.finishing.pop_front() {
            let stats = job.into_result()?;
            if let Some(index) = index {
                self.written_files[index].stats = stats;
            }
        }
        Ok(())
    }

    pub(super) fn drain_files(&mut self) -> Result<()> {
        while !self.finishing.is_empty() {
            self.finish_next()?;
        }
        Ok(())
    }
}
