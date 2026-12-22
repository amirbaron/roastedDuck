//! Ordered read-ahead for Parquet scans. Claim and prepare groups in batch
//! order, overlap range reads with decoding, then recheck the live filters.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use roastedduck_common::Result;
use roastedduck_function::logging::{ClientLogger, LogLevel, LogScope};
use roastedduck_types::Value;

use super::{Morsel, ParallelGlobal, ParallelLocal, ParquetBindData, ReaderScanState};
use roastedduck_function::scan_io::{Budget, Completion, MIN_JOB, Pool};

#[derive(Debug)]
struct Job {
    morsel: Morsel,
    state: Option<ReaderScanState>,
    completion: Completion,
    charge: u64,
}

#[derive(Debug)]
struct Queue {
    pool: Pool<crate::reader::PendingRead>,
    jobs: VecDeque<Job>,
    depth: u64,
    active: u64,
    pending: u64,
    budget: Option<Budget>,
    logger: Option<Arc<dyn ClientLogger>>,
    done: bool,
    failed: bool,
}

#[derive(Debug)]
pub(super) struct ReadAhead {
    queue: Mutex<Queue>,
    progress: Condvar,
}

impl ReadAhead {
    pub(super) fn new(data: &ParquetBindData) -> Option<Self> {
        let settings = data.client.settings()?;
        let value = |name: &str| settings.current_setting(name).ok();
        let depth = value("read_ahead_depth")?.as_i64()?;
        let workers = value("async_threads")?.as_i64()?;
        if workers <= 0 || depth == 0 {
            return None;
        }
        let regular = value("threads")?.as_i64()?.max(1).unsigned_abs();
        let budget = if depth < 0 {
            let cache = data.client.external_file_cache()?;
            let force = value("force_external").and_then(|v| v.as_bool()).unwrap_or(false);
            Some(Budget::new(
                cache.buffer_manager(),
                regular,
                data.client
                    .connections()
                    .map_or(1, |connections| connections.count()),
                force,
            ))
        } else {
            None
        };
        let mut depth = u64::try_from(depth).unwrap_or(u64::MAX);
        if data.files.files.len() > 1 {
            let limit = value("debug_file_descriptor_limit")
                .and_then(|v| v.as_u64())
                .filter(|v| *v != 0)
                .or_else(roastedduck_common::file_descriptor_limit)
                .unwrap_or(u64::MAX);
            depth = depth.min((limit / 8).max(1));
        }
        let workers = usize::try_from(workers)
            .unwrap_or(usize::MAX)
            .min(std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get));
        let logger = data.client.logger().filter(|log| {
            ["ReadAheadBudget", "AsyncTaskSchedule"]
                .iter()
                .any(|name| log.should_log(LogScope::Connection, name, LogLevel::Debug))
        });
        Some(Self {
            queue: Mutex::new(Queue {
                pool: Pool::new(workers, "parquet-io", crate::reader::PendingRead::execute),
                jobs: VecDeque::new(),
                active: 0,
                pending: 0,
                budget,
                depth,
                logger,
                done: false,
                failed: false,
            }),
            progress: Condvar::new(),
        })
    }

    /// Keep outstanding work charged until I/O completes. Waiting consumers
    /// release the producer lock and periodically check the query deadline.
    pub(super) fn acquire(
        &self,
        global: &ParallelGlobal,
        local: &mut ParallelLocal,
        data: &ParquetBindData,
        column_ids: &[u64],
    ) -> Result<Option<Morsel>> {
        let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        let job = loop {
            data.client.interrupt_check()?;
            if queue.failed {
                return Ok(None);
            }
            if let Err(error) = queue.fill(global, local, data, column_ids) {
                queue.failed = true;
                self.progress.notify_all();
                return Err(error);
            }
            if let Some(job) = queue.jobs.pop_front() {
                break job;
            }
            if queue.done {
                return Ok(None);
            }
            let (next, _) = self
                .progress
                .wait_timeout(queue, Duration::from_millis(10))
                .unwrap_or_else(PoisonError::into_inner);
            queue = next;
        };
        drop(queue);
        let result = job.completion.wait(&data.client);
        let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        queue.pending -= job.charge;
        queue.active -= 1;
        queue.failed |= result.is_err();
        if queue.active == 0
            && queue.done
            && let Some(budget) = &queue.budget
        {
            budget.release();
        }
        self.progress.notify_all();
        drop(queue);
        result?;
        local.state = job.state;
        Ok(Some(job.morsel))
    }
}

impl Queue {
    fn allowance(&self) -> u64 {
        self.budget.as_ref().map_or(u64::MAX, Budget::available)
    }

    fn fill(
        &mut self,
        global: &ParallelGlobal,
        local: &mut ParallelLocal,
        data: &ParquetBindData,
        column_ids: &[u64],
    ) -> Result<()> {
        // Even under severe memory pressure allow a single job for progress.
        while !self.done && self.active < self.depth && (self.active == 0 || self.pending < self.allowance())
        {
            data.client.interrupt_check()?;
            let Some(morsel) = global.next_morsel(data, column_ids)? else {
                self.done = true;
                if self.active == 0
                    && let Some(budget) = &self.budget
                {
                    budget.release();
                }
                break;
            };
            let mut state = local.take_reader(data, &morsel, global.logger.clone())?;
            let reads = match &mut state {
                Some(reader) => reader.prepare_next_group()?,
                None => Vec::new(),
            };
            let tasks = reads.len();
            let charge = reads
                .iter()
                .map(crate::reader::PendingRead::size)
                .sum::<u64>()
                .max(MIN_JOB);
            let completion = self.pool.schedule(&data.client, reads, self.jobs.len())?;
            self.jobs.push_back(Job {
                morsel,
                state,
                completion,
                charge,
            });
            self.active += 1;
            self.pending += charge;
            if let Some(budget) = &mut self.budget {
                budget.update(self.pending);
            }
            self.log_job(tasks)?;
        }
        Ok(())
    }

    fn log_job(&self, tasks: usize) -> Result<()> {
        let Some(logger) = &self.logger else { return Ok(()) };
        let log = |name, fields| -> Result<()> {
            if logger.should_log(LogScope::Connection, name, LogLevel::Debug) {
                let message = Value::struct_value(fields).to_varchar_bytes()?;
                logger.write_log_bytes(LogScope::Connection, name, LogLevel::Debug, message.as_bytes())?;
            }
            Ok(())
        };
        if tasks != 0 {
            log(
                "AsyncTaskSchedule",
                vec![
                    ("pool".into(), Value::varchar("READ_AHEAD")),
                    ("task_count".into(), Value::bigint(tasks as i64)),
                ],
            )?;
        }
        log(
            "ReadAheadBudget",
            vec![
                ("pending_bytes".into(), Value::ubigint(self.pending)),
                ("budget_bytes".into(), Value::ubigint(self.allowance())),
                ("active_jobs".into(), Value::ubigint(self.active)),
            ],
        )
    }
}
