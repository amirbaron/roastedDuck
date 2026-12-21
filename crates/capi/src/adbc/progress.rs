//! Which statement a connection's query progress belongs to, and the progress options of
//! statements (`ExecutionProgressGuard` and `GetStatementProgress`).
//!
//! `DuckDB` runs one query per connection at a time, so the connection has a single query
//! progress. Executions are numbered, and a statement reads that progress only for its own
//! execution: one that ended keeps reporting its own completion. Everything here is atomic,
//! as ADBC lets a client read the options from any thread while the statement executes.
use super::*;
use std::sync::atomic::{AtomicBool, AtomicU64};

/// The scale of `adbc.statement.exec.progress`, reported by
/// `adbc.statement.exec.max_progress`: progress is a fraction of the query.
pub(super) const MAX_PROGRESS: f64 = 1.0;
/// Progress is kept as a fixed-point fraction packed with its execution.
const PROGRESS_BITS: u32 = 20;
const PROGRESS_SCALE: f64 = 1_000_000.0;

/// The executions of a connection.
#[derive(Default)]
pub(super) struct Executions {
    counter: AtomicU64,
    /// The execution the connection's progress belongs to, 0 when none runs.
    running: AtomicU64,
}
impl Executions {
    fn begin(&self) -> u64 {
        let execution = self.counter.fetch_add(1, Ordering::SeqCst) + 1;
        self.running.store(execution, Ordering::SeqCst);
        execution
    }
    fn is_running(&self, execution: u64) -> bool {
        execution != 0 && self.running.load(Ordering::SeqCst) == execution
    }
    /// Ends `execution` and records on its statement whether it completed. The first ending
    /// wins, and a later execution keeps the connection's progress.
    fn finish(&self, statement: Option<&StatementProgress>, execution: u64, completed: bool) {
        let ended = self
            .running
            .compare_exchange(execution, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok();
        if let Some(statement) = statement
            && ended
            && statement.execution.load(Ordering::SeqCst) == execution
        {
            statement.completed.store(completed, Ordering::SeqCst);
        }
    }
}

/// The progress of a statement's last execution, shared with the stream of its result,
/// which can outlive the statement.
#[derive(Default)]
pub(super) struct StatementProgress {
    /// The number of the last execution, 0 before the first.
    execution: AtomicU64,
    /// Whether it ran to completion; only meaningful once it no longer runs.
    completed: AtomicBool,
    /// The highest progress seen, with the execution it was measured for: a reading taken
    /// just before a new execution started must not count for that one.
    floor: AtomicU64,
}
impl StatementProgress {
    /// The fraction the last execution completed.
    pub fn read(&self, connection: &ConnectionState) -> f64 {
        // A sample counts only if this statement owns the running execution before and after.
        for _ in 0..4 {
            let execution = self.execution.load(Ordering::SeqCst);
            if execution == 0 {
                return 0.0;
            }
            if !connection.executions.is_running(execution) {
                if self.completed.load(Ordering::SeqCst) {
                    return MAX_PROGRESS;
                }
                // An incomplete execution keeps its last observed progress.
                return unpack(self.floor.load(Ordering::SeqCst), execution);
            }
            // SAFETY: the handle is NULL or live: ADBC forbids releasing the connection
            // while one of its statements is used.
            let fraction = unsafe { duckdb_query_progress(connection.handle()) }.percentage / 100.0;
            if self.execution.load(Ordering::SeqCst) != execution
                || !connection.executions.is_running(execution)
            {
                continue;
            }
            if fraction < 0.0 {
                // -1 before the query starts, and again once it ended while the client still
                // has rows of its stream to read.
                return unpack(self.floor.load(Ordering::SeqCst), execution);
            }
            let packed = pack(execution, fraction);
            let mut floor = self.floor.load(Ordering::SeqCst);
            loop {
                let stored = unpack(floor, execution);
                if fraction <= stored {
                    return stored.min(MAX_PROGRESS);
                }
                match self
                    .floor
                    .compare_exchange_weak(floor, packed, Ordering::SeqCst, Ordering::SeqCst)
                {
                    Ok(_) => return unpack(packed, execution),
                    Err(current) => floor = current,
                }
            }
        }
        // The statement kept being executed again; there is no reading to report.
        0.0
    }
}
fn pack(execution: u64, fraction: f64) -> u64 {
    (execution << PROGRESS_BITS) | (fraction * PROGRESS_SCALE).min(PROGRESS_SCALE) as u64
}
/// The fraction stored for `execution`, 0 if another one is.
fn unpack(packed: u64, execution: u64) -> f64 {
    if packed >> PROGRESS_BITS == execution {
        (packed & ((1 << PROGRESS_BITS) - 1)) as f64 / PROGRESS_SCALE
    } else {
        0.0
    }
}

/// An execution that owns its connection's progress until it is dropped. A result handed out
/// as a stream takes it along, and so ends it when it is exhausted, fails, is released or is
/// buffered. Without [`Execution::end`], the execution ends as not completed.
pub(super) struct Execution {
    connection: Arc<ConnectionState>,
    statement: Option<Arc<StatementProgress>>,
    number: u64,
}
impl Execution {
    pub fn begin(connection: &Arc<ConnectionState>, statement: Option<&Arc<StatementProgress>>) -> Self {
        // The connection's progress is taken before the statement publishes its execution: a
        // reader in between would find it already ended.
        let number = connection.executions.begin();
        if let Some(statement) = statement {
            statement.execution.store(number, Ordering::SeqCst);
            statement.completed.store(false, Ordering::SeqCst);
        }
        Self {
            connection: Arc::clone(connection),
            statement: statement.map(Arc::clone),
            number,
        }
    }
    pub fn connection(&self) -> &Arc<ConnectionState> {
        &self.connection
    }
    pub fn end(&self, completed: bool) {
        self.connection
            .executions
            .finish(self.statement.as_deref(), self.number, completed);
    }
}
impl Drop for Execution {
    fn drop(&mut self) {
        self.end(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_is_kept_per_execution() {
        let packed = pack(7, 0.25);
        assert!((unpack(packed, 7) - 0.25).abs() < 1e-6);
        assert_eq!(unpack(packed, 8), 0.0);
        assert_eq!(unpack(pack(7, 3.0), 7), MAX_PROGRESS);
    }

    #[test]
    fn the_first_ending_of_an_execution_wins() {
        let connection = Arc::<ConnectionState>::default();
        let statement = Arc::<StatementProgress>::default();
        let first = Execution::begin(&connection, Some(&statement));
        first.end(true);
        first.end(false);
        assert_eq!(statement.read(&connection), MAX_PROGRESS);
        let second = Execution::begin(&connection, Some(&statement));
        drop(first);
        assert!(connection.executions.is_running(second.number));
        drop(second);
        assert_eq!(statement.read(&connection), 0.0);
    }
}
