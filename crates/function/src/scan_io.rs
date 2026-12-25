//! Range reads own their handles and buffers. A worker can finish a read
//! after LIMIT or cancellation without accessing a decoder or its filters.

mod budget;
pub use budget::{Budget, MIN_JOB};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::FunctionClient;
use crate::logging::{LogLevel, LogScope};
use roastedduck_types::Value;
use roastedduck_common::{Error, Result};

#[derive(Debug)]
struct Task<R> {
    request: R,
    metrics: Option<Arc<roastedduck_common::profiling::QueryMetrics>>,
    done: mpsc::Sender<Result<()>>,
}

/// One completion channel per group. The consumer waits outside the queue lock.
#[derive(Debug, Default)]
pub struct Completion {
    receiver: Option<mpsc::Receiver<Result<()>>>,
    remaining: usize,
}

impl Completion {
    /// Whether tasks were dispatched to workers instead of running inline.
    pub fn scheduled(&self) -> bool {
        self.receiver.is_some()
    }

    pub fn wait(self, client: &FunctionClient) -> Result<()> {
        let Some(receiver) = self.receiver else {
            return Ok(());
        };
        let mut remaining = self.remaining;
        while remaining != 0 {
            client.interrupt_check()?;
            match receiver.recv_timeout(Duration::from_millis(10)) {
                Ok(result) => {
                    result?;
                    remaining -= 1;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => (),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(Error::internal(
                        "scan read-ahead worker exited before completing I/O",
                    ));
                }
            }
        }
        Ok(())
    }
}

/// A scan borrows process-wide helper slots only as requests arrive.
/// No slot is required for progress: the caller can do the read itself.
#[derive(Debug)]
pub struct Pool<R> {
    name: &'static str,
    execute: fn(R) -> Result<()>,
    limit: usize,
    workers: Vec<JoinHandle<()>>,
    sender: Option<mpsc::Sender<Task<R>>>,
    receiver: Arc<Mutex<mpsc::Receiver<Task<R>>>>,
    stopped: Arc<AtomicBool>,
    /// Queued requests run even though the query was interrupted.
    draining: Arc<AtomicBool>,
}

impl<R: Send + 'static> Pool<R> {
    pub fn new(limit: usize, name: &'static str, execute: fn(R) -> Result<()>) -> Self {
        let (sender, receiver) = mpsc::channel();
        Self {
            name,
            execute,
            limit,
            workers: Vec::new(),
            sender: Some(sender),
            receiver: Arc::new(Mutex::new(receiver)),
            stopped: Arc::default(),
            draining: Arc::default(),
        }
    }

    fn launch(&mut self, client: &Arc<FunctionClient>) -> bool {
        let Some(permit) = roastedduck_common::threads::HELPER_THREADS.try_acquire() else {
            return false;
        };
        let receiver = Arc::clone(&self.receiver);
        let stopped = Arc::clone(&self.stopped);
        let draining = Arc::clone(&self.draining);
        let client = Arc::clone(client);
        let execute = self.execute;
        let worker = std::thread::Builder::new().name(self.name.into()).spawn(move || {
            let _permit = permit;
            let _opener = crate::file_system::activate_opener(Arc::clone(&client));
            while !stopped.load(Ordering::Acquire) {
                let task = receiver.lock().unwrap_or_else(PoisonError::into_inner).recv();
                let Ok(task) = task else { break };
                if stopped.load(Ordering::Acquire) {
                    break;
                }
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if !draining.load(Ordering::Acquire) {
                        client.interrupt_check()?;
                    }
                    let _metrics = roastedduck_common::profiling::activate(task.metrics.as_ref());
                    execute(task.request)
                }))
                .unwrap_or_else(|_| Err(Error::internal("scan read-ahead task panicked")));
                let _ = task.done.send(result);
            }
        });
        if let Ok(worker) = worker {
            self.workers.push(worker);
            true
        } else {
            false
        }
    }

    pub fn schedule(
        &mut self,
        client: &Arc<FunctionClient>,
        requests: Vec<R>,
        queued: usize,
    ) -> Result<Completion> {
        if requests.is_empty() {
            return Ok(Completion::default());
        }
        let demand = queued.saturating_add(requests.len()).min(self.limit);
        while self.workers.len() < demand && self.launch(client) {}
        if self.workers.is_empty() {
            for request in requests {
                client.interrupt_check()?;
                (self.execute)(request)?;
            }
            return Ok(Completion::default());
        }
        let sender = self
            .sender
            .as_ref()
            .ok_or_else(|| Error::internal("Closed scan read-ahead pool"))?;
        let (done, receiver) = mpsc::channel();
        let remaining = requests.len();
        for request in requests {
            sender
                .send(Task {
                    request,
                    metrics: roastedduck_common::profiling::active_metrics(),
                    done: done.clone(),
                })
                .map_err(|_| Error::internal("Cannot schedule scan read-ahead"))?;
        }
        Ok(Completion {
            receiver: Some(receiver),
            remaining,
        })
    }
}

impl<R> Pool<R> {
    /// Runs every scheduled request and stops the workers. Dropping the pool
    /// instead discards the requests no worker has started.
    pub fn drain(mut self) {
        self.draining.store(true, Ordering::Release);
        self.join();
    }

    /// Closes the queue, which wakes a worker blocked on `recv`, and joins the workers.
    fn join(&mut self) {
        drop(self.sender.take());
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

impl<R> Drop for Pool<R> {
    fn drop(&mut self) {
        // Unstarted requests are dropped with the receiver, never detached
        // from the database.
        self.stopped.store(true, Ordering::Release);
        self.join();
    }
}


/// Per-assignment I/O when a decoder cannot claim future groups. In
/// synchronous mode the caller works on one range alongside the helpers.
/// The decoder waits for the batch without holding the submission lock.
#[derive(Debug)]
pub struct Batch<R> {
    pool: Mutex<Pool<R>>,
    synchronous: bool,
    execute: fn(R) -> Result<()>,
}

impl<R: Send + 'static> Batch<R> {
    pub fn new(client: &FunctionClient, name: &'static str, execute: fn(R) -> Result<()>) -> Self {
        let setting = |key: &str| client.settings()?.current_setting(key).ok();
        let workers = setting("async_threads")
            .and_then(|value| value.as_i64())
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(0)
            .min(std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get));
        let synchronous = setting("debug_physical_table_scan_execution_strategy")
            .and_then(|value| value.to_varchar().ok())
            .is_some_and(|strategy| strategy.eq_ignore_ascii_case("SYNCHRONOUS"));
        Self {
            pool: Mutex::new(Pool::new(workers, name, execute)),
            synchronous,
            execute,
        }
    }

    pub fn run(&self, client: &Arc<FunctionClient>, mut requests: Vec<R>) -> Result<()> {
        let count = requests.len();
        if count == 0 {
            return Ok(());
        }
        client.interrupt_check()?;
        let caller = if self.synchronous { requests.pop() } else { None };
        let completion = self
            .pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .schedule(client, requests, 0)?;
        if completion.scheduled()
            && let Some(logger) = client.logger()
            && logger.should_log(LogScope::Connection, "AsyncTaskSchedule", LogLevel::Debug)
        {
            let pool = if self.synchronous {
                "SYNCHRONOUS_ASYNC"
            } else {
                "ASYNC"
            };
            let message = Value::struct_value(vec![
                ("pool".into(), Value::varchar(pool)),
                ("task_count".into(), Value::bigint(count as i64)),
            ])
            .to_varchar_bytes()?;
            logger.write_log_bytes(
                LogScope::Connection,
                "AsyncTaskSchedule",
                LogLevel::Debug,
                message.as_bytes(),
            )?;
        }
        if let Some(request) = caller {
            (self.execute)(request)?;
        }
        completion.wait(client)
    }
}
