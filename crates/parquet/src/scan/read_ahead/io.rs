//! Range reads own their handles and buffers. A worker can finish a read
//! after LIMIT or cancellation without accessing a decoder or its filters.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use roastedduck_common::{Error, Result};
use roastedduck_function::FunctionClient;

use crate::reader::PendingRead;

#[derive(Debug)]
struct Task {
    request: PendingRead,
    done: mpsc::Sender<Result<()>>,
}

/// One completion channel per group. The consumer waits outside the queue lock.
#[derive(Debug, Default)]
pub(super) struct Completion {
    receiver: Option<mpsc::Receiver<Result<()>>>,
    remaining: usize,
}

impl Completion {
    pub(super) fn wait(self, client: &FunctionClient) -> Result<()> {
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
                        "Parquet read-ahead worker exited before completing I/O",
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
pub(super) struct Pool {
    limit: usize,
    workers: Vec<JoinHandle<()>>,
    sender: Option<mpsc::Sender<Task>>,
    receiver: Arc<Mutex<mpsc::Receiver<Task>>>,
    stopped: Arc<AtomicBool>,
}

impl Pool {
    pub(super) fn new(limit: usize) -> Self {
        let (sender, receiver) = mpsc::channel();
        Self {
            limit,
            workers: Vec::new(),
            sender: Some(sender),
            receiver: Arc::new(Mutex::new(receiver)),
            stopped: Arc::default(),
        }
    }

    fn launch(&mut self, client: &Arc<FunctionClient>) -> bool {
        let Some(permit) = roastedduck_common::threads::HELPER_THREADS.try_acquire() else {
            return false;
        };
        let receiver = Arc::clone(&self.receiver);
        let stopped = Arc::clone(&self.stopped);
        let client = Arc::clone(client);
        let worker = std::thread::Builder::new()
            .name("parquet-io".into())
            .spawn(move || {
                let _permit = permit;
                let _opener = roastedduck_function::file_system::activate_opener(Arc::clone(&client));
                while !stopped.load(Ordering::Acquire) {
                    let task = receiver.lock().unwrap_or_else(PoisonError::into_inner).recv();
                    let Ok(task) = task else { break };
                    if stopped.load(Ordering::Acquire) {
                        break;
                    }
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        client.interrupt_check()?;
                        task.request.execute()
                    }))
                    .unwrap_or_else(|_| Err(Error::internal("Parquet read-ahead task panicked")));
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

    pub(super) fn schedule(
        &mut self,
        client: &Arc<FunctionClient>,
        requests: Vec<PendingRead>,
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
                request.execute()?;
            }
            return Ok(Completion::default());
        }
        let sender = self
            .sender
            .as_ref()
            .ok_or_else(|| Error::internal("Closed Parquet read-ahead pool"))?;
        let (done, receiver) = mpsc::channel();
        let remaining = requests.len();
        for request in requests {
            sender
                .send(Task {
                    request,
                    done: done.clone(),
                })
                .map_err(|_| Error::internal("Cannot schedule Parquet read-ahead"))?;
        }
        Ok(Completion {
            receiver: Some(receiver),
            remaining,
        })
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        // Wake a worker blocked on recv before joining it. Unstarted requests
        // are dropped with the receiver, never detached from the database.
        drop(self.sender.take());
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}
