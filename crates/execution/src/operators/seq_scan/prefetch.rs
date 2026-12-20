//! Read-ahead for native table scans. Assign row groups in batch order
//! and overlap their I/O with decoding. At depth zero only schedule the
//! current assignment, preserving the caller's scan and sampling state.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use roastedduck_buffer::{BufferManager, PrefetchRun};
use roastedduck_common::{ErrorKind, Result};
use roastedduck_function::FunctionClient;
use roastedduck_function::logging::{LogLevel, LogScope};
use roastedduck_function::scan_io::{Budget, Completion, MIN_JOB, Pool};
use roastedduck_storage::TableScanState;
use roastedduck_types::Value;

use super::PhysicalSeqScan;
use crate::ExecutionContext;

#[derive(Debug)]
struct Read {
    buffers: BufferManager,
    run: PrefetchRun,
}

impl Read {
    fn execute(self) -> Result<()> {
        match self.buffers.prefetch_run(&self.run) {
            // A speculative reservation can require spilling. The scan
            // will retry on demand without the staging buffer.
            Err(error) if error.kind() == ErrorKind::OutOfMemory => Ok(()),
            result => result,
        }
    }
}

#[derive(Debug)]
struct Job {
    scan: TableScanState,
    completion: Completion,
    bytes: u64,
}

#[derive(Debug)]
struct Queue {
    jobs: VecDeque<Job>,
    outstanding: usize,
    pending_bytes: u64,
    budget: Option<Budget>,
    exhausted: bool,
    failed: bool,
    pool: Pool<Read>,
}

#[derive(Debug)]
pub(super) struct Prefetch {
    client: Arc<FunctionClient>,
    buffers: BufferManager,
    queue: Mutex<Queue>,
    progress: Condvar,
    depth: usize,
    synchronous: bool,
    force_single: bool,
}

impl Prefetch {
    pub(super) fn new(scan: &PhysicalSeqScan, ctx: &ExecutionContext) -> Option<Self> {
        let file = scan.table.io().file_block_manager()?;
        let client =
            roastedduck_function::file_system::opener().or_else(|| scan.casts.as_ref()?.client().cloned())?;
        let settings = client.settings()?;
        let setting = |name: &str| settings.current_setting(name).ok();
        let mode = setting("storage_block_prefetch")?
            .to_varchar()
            .ok()?
            .to_ascii_uppercase();
        match mode.as_str() {
            "ALWAYS_PREFETCH" | "DEBUG_FORCE_ALWAYS" => {}
            "REMOTE_ONLY" if file.file_system().is_registered() => {}
            _ => return None,
        }
        let configured = setting("async_threads")?.as_i64()?;
        let strategy = setting("debug_physical_table_scan_execution_strategy")?
            .to_varchar()
            .ok()?;
        let synchronous = configured <= 0 || strategy.eq_ignore_ascii_case("SYNCHRONOUS");
        let workers = if synchronous {
            0
        } else {
            usize::try_from(configured)
                .unwrap_or(usize::MAX)
                .min(std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get))
        };
        let buffers = scan.table.io().buffer_manager().clone();
        let configured_depth = setting("read_ahead_depth")?.as_i64()?;
        // Keep a sampler's RNG stream on its original scan. The per-thread
        // path can still prefetch a sampled assignment.
        let depth = if synchronous || scan.sampling.is_some() || configured_depth == 0 {
            0
        } else {
            usize::try_from(configured_depth).unwrap_or(usize::MAX)
        };
        let budget = (depth > 0 && configured_depth < 0).then(|| {
            Budget::new(
                &buffers,
                ctx.env.threads().max(1) as u64,
                client.connection_count().unwrap_or(1),
                setting("force_external")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
            )
        });
        Some(Self {
            client,
            buffers,
            depth,
            synchronous,
            force_single: mode == "DEBUG_FORCE_ALWAYS",
            queue: Mutex::new(Queue {
                jobs: VecDeque::new(),
                outstanding: 0,
                pending_bytes: 0,
                budget,
                exhausted: false,
                failed: false,
                pool: Pool::new(workers, "native-scan-io", Read::execute),
            }),
            progress: Condvar::new(),
        })
    }

    fn schedule(&self, state: &TableScanState, queue: &mut Queue) -> Result<(Completion, u64)> {
        let runs = state.prefetch_runs()?;
        let mut bytes = 0;
        let mut requests = Vec::new();
        for run in runs {
            if self.synchronous && !self.force_single && run.block_count() == 1 {
                continue;
            }
            bytes += run.bytes() as u64;
            requests.push(Read {
                buffers: self.buffers.clone(),
                run,
            });
        }
        let tasks = requests.len();
        let completion = queue.pool.schedule(&self.client, requests, queue.outstanding)?;
        if completion.scheduled()
            && let Some(logger) = self.client.logger()
            && logger.should_log(LogScope::Connection, "AsyncTaskSchedule", LogLevel::Debug)
        {
            let pool = if self.depth == 0 { "ASYNC" } else { "READ_AHEAD" };
            let message = Value::struct_value(vec![
                ("pool".into(), Value::varchar(pool)),
                ("task_count".into(), Value::bigint(tasks as i64)),
            ])
            .to_varchar_bytes()?;
            logger.write_log_bytes(
                LogScope::Connection,
                "AsyncTaskSchedule",
                LogLevel::Debug,
                message.as_bytes(),
            )?;
        }
        Ok((completion, bytes))
    }

    pub(super) fn ahead(&self) -> bool {
        self.depth > 0
    }

    pub(super) fn current(&self, state: &TableScanState) -> Result<()> {
        let (completion, _) = {
            let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
            self.schedule(state, &mut queue)?
        };
        completion.wait(&self.client)
    }

    pub(super) fn acquire(
        &self,
        ctx: &ExecutionContext,
        mut assign: impl FnMut() -> Result<Option<TableScanState>>,
    ) -> Result<Option<TableScanState>> {
        let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        let job = loop {
            ctx.check_interrupted()?;
            if queue.failed {
                return Ok(None);
            }
            if let Err(error) = self.fill(&mut queue, &mut assign) {
                queue.failed = true;
                self.progress.notify_all();
                return Err(error);
            }
            if let Some(job) = queue.jobs.pop_front() {
                break job;
            }
            if queue.exhausted {
                return Ok(None);
            }
            let (next, _) = self
                .progress
                .wait_timeout(queue, Duration::from_millis(10))
                .unwrap_or_else(PoisonError::into_inner);
            queue = next;
        };
        // Allow other decoders to claim work while this group is loading.
        drop(queue);
        let result = job.completion.wait(&self.client);
        let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        queue.outstanding -= 1;
        queue.pending_bytes -= job.bytes;
        queue.failed |= result.is_err();
        if queue.outstanding == 0
            && queue.exhausted
            && let Some(budget) = &queue.budget
        {
            budget.release();
        }
        self.progress.notify_all();
        result?;
        Ok(Some(job.scan))
    }

    fn fill(
        &self,
        queue: &mut Queue,
        assign: &mut impl FnMut() -> Result<Option<TableScanState>>,
    ) -> Result<()> {
        while !queue.exhausted
            && queue.outstanding < self.depth
            && (queue.outstanding == 0
                || queue.pending_bytes < queue.budget.as_ref().map_or(u64::MAX, Budget::available))
        {
            self.client.interrupt_check()?;
            let Some(scan) = assign()? else {
                queue.exhausted = true;
                if queue.outstanding == 0
                    && let Some(budget) = &queue.budget
                {
                    budget.release();
                }
                break;
            };
            let (completion, bytes) = self.schedule(&scan, queue)?;
            // Charge even metadata-only jobs against automatic read-ahead.
            let bytes = bytes.max(MIN_JOB);
            queue.jobs.push_back(Job {
                scan,
                completion,
                bytes,
            });
            queue.outstanding += 1;
            queue.pending_bytes += bytes;
            if let Some(budget) = &mut queue.budget {
                budget.update(queue.pending_bytes);
            }
            if let Some(logger) = self.client.logger()
                && logger.should_log(LogScope::Connection, "ReadAheadBudget", LogLevel::Debug)
            {
                let allowance = queue.budget.as_ref().map_or(u64::MAX, Budget::available);
                let message = Value::struct_value(vec![
                    ("pending_bytes".into(), Value::ubigint(queue.pending_bytes)),
                    ("budget_bytes".into(), Value::ubigint(allowance)),
                    ("active_jobs".into(), Value::ubigint(queue.outstanding as u64)),
                ])
                .to_varchar_bytes()?;
                logger.write_log_bytes(
                    LogScope::Connection,
                    "ReadAheadBudget",
                    LogLevel::Debug,
                    message.as_bytes(),
                )?;
            }
        }
        Ok(())
    }
}
