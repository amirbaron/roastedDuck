//! The metrics of a running query (DuckDB's `QueryMetrics` and `MetricsTimer` of
//! `profiling_utils.hpp`, `MetricTiming` of `gathered_metrics.hpp`).
//!
//! DuckDB reaches the running query's metrics through the `ClientContext` it passes
//! everywhere (`QueryProfiler::Get(context).TrackBytesRead(...)`). Storage and file system
//! code here does not see the connection, so the connection activates its [`QueryMetrics`]
//! on the threads working on the query ([`activate`]), and the functions of this module
//! record into the active ones.
//!
//! The [`LiveMetrics`] are counted for every query, profiled or not: another connection can
//! read them while the query runs. Timings and named counters are only kept while the query
//! is profiled.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The names of the metrics the engine records itself (`metrics.json`).
pub mod metric {
    pub const OPTIMIZER_TOTAL_TIME: &str = "optimizer.total_time";
    pub const PARSER_TOTAL_TIME: &str = "parser.total_time";
    pub const PHYSICAL_PLANNER_COLUMN_BINDING: &str = "physical_planner.column_binding";
    pub const PHYSICAL_PLANNER_CREATE_PLAN: &str = "physical_planner.create_plan";
    pub const PHYSICAL_PLANNER_RESOLVE_TYPES: &str = "physical_planner.resolve_types";
    pub const PHYSICAL_PLANNER_TOTAL_TIME: &str = "physical_planner.total_time";
    pub const PLANNER_BINDING_TIME: &str = "planner.binding_time";
    pub const PLANNER_TOTAL_TIME: &str = "planner.total_time";
    pub const QUERY_CPU_TIME: &str = "query.cpu_time";
    pub const QUERY_SQL: &str = "query.sql";
    pub const QUERY_TOTAL_BYTES_SCANNED: &str = "query.total_bytes_scanned";
    pub const QUERY_TOTAL_INTERMEDIATE_ROWS: &str = "query.total_intermediate_rows";
    pub const QUERY_TOTAL_INTERMEDIATE_SIZE_BYTES: &str = "query.total_intermediate_size_bytes";
    pub const QUERY_TOTAL_ROW_GROUPS_SCANNED: &str = "query.total_row_groups_scanned";
    pub const QUERY_TOTAL_ROW_GROUPS_TO_SCAN: &str = "query.total_row_groups_to_scan";
    pub const QUERY_TOTAL_ROWS_SCANNED: &str = "query.total_rows_scanned";
    pub const QUERY_TOTAL_TIME: &str = "query.total_time";
    pub const STORAGE_ATTACH_LOAD_STORAGE_LATENCY: &str = "storage.attach_load_storage_latency";
    pub const STORAGE_ATTACH_REPLAY_WAL_LATENCY: &str = "storage.attach_replay_wal_latency";
    pub const STORAGE_CHECKPOINT_LATENCY: &str = "storage.checkpoint_latency";
    pub const STORAGE_COMMIT_LOCAL_STORAGE_LATENCY: &str = "storage.commit_local_storage_latency";
    pub const STORAGE_TOTAL_VACUUM_TIME: &str = "storage.total_vacuum_time";
    pub const STORAGE_WAITING_TO_ATTACH_LATENCY: &str = "storage.waiting_to_attach_latency";
    pub const STORAGE_WAL_REPLAY_ENTRY_COUNT: &str = "storage.wal_replay_entry_count";
    pub const STORAGE_WRITE_TO_WAL_LATENCY: &str = "storage.write_to_wal_latency";
    pub const SYSTEM_BLOCKED_THREAD_TIME: &str = "system.blocked_thread_time";
    pub const SYSTEM_PEAK_BUFFER_MEMORY: &str = "system.peak_buffer_memory";
    pub const SYSTEM_PEAK_STREAMING_BUFFER_SIZE: &str = "system.peak_streaming_buffer_size";
    pub const SYSTEM_PEAK_TEMP_DIR_SIZE: &str = "system.peak_temp_dir_size";
}

/// A metric's name: `category.name`.
pub type MetricName = Cow<'static, str>;

/// Microseconds since the Unix epoch (`Timestamp::GetCurrentTimestamp`).
pub fn current_timestamp() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| {
        i64::try_from(elapsed.as_micros()).unwrap_or(i64::MAX)
    })
}

/// The time spent in a phase of a query, and when it first started and last ended if
/// known.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MetricTiming {
    pub duration: Duration,
    /// Microseconds since the Unix epoch: the earliest start and the latest end.
    pub bounds: Option<(i64, i64)>,
}

impl MetricTiming {
    fn add(&mut self, duration: Duration, (start, end): (i64, i64)) {
        self.duration += duration;
        self.bounds = Some(match self.bounds {
            Some((first, last)) => (first.min(start), last.max(end)),
            None => (start, end),
        });
    }
}

/// The metrics other connections can read while the query runs (the ones marked `live` in
/// `metrics.json`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LiveMetrics {
    pub bytes_read: u64,
    pub bytes_written: u64,
    pub read_operations: u64,
    /// In seconds.
    pub read_time: f64,
    pub write_operations: u64,
    /// In seconds.
    pub write_time: f64,
    pub bytes_spilled: u64,
    pub memory_allocated: u64,
}

/// The value of a live metric.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LiveValue {
    Count(u64),
    Seconds(f64),
}

impl LiveMetrics {
    /// The metrics by name, in name order.
    pub const fn by_name(&self) -> [(&'static str, LiveValue); 8] {
        [
            ("io.total_bytes_read", LiveValue::Count(self.bytes_read)),
            ("io.total_bytes_written", LiveValue::Count(self.bytes_written)),
            ("io.total_read_operations", LiveValue::Count(self.read_operations)),
            ("io.total_read_time", LiveValue::Seconds(self.read_time)),
            (
                "io.total_write_operations",
                LiveValue::Count(self.write_operations),
            ),
            ("io.total_write_time", LiveValue::Seconds(self.write_time)),
            ("system.total_bytes_spilled", LiveValue::Count(self.bytes_spilled)),
            (
                "system.total_memory_allocated",
                LiveValue::Count(self.memory_allocated),
            ),
        ]
    }
}

/// Requests to a file system: how many there were, the bytes they moved and the time they
/// took.
#[derive(Debug, Default)]
struct Transfers {
    bytes: AtomicU64,
    operations: AtomicU64,
    micros: AtomicU64,
}

impl Transfers {
    fn add(&self, bytes: u64, elapsed: Duration) {
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
        self.operations.fetch_add(1, Ordering::Relaxed);
        let micros = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        self.micros.fetch_add(micros, Ordering::Relaxed);
    }

    fn reset(&self) {
        for counter in [&self.bytes, &self.operations, &self.micros] {
            counter.store(0, Ordering::Relaxed);
        }
    }

    fn seconds(&self) -> f64 {
        Duration::from_micros(self.micros.load(Ordering::Relaxed)).as_secs_f64()
    }
}

/// The metrics of a connection's current query, or of its most recent one if it is idle
/// (DuckDB's `QueryMetrics`).
#[derive(Debug, Default)]
pub struct QueryMetrics {
    reads: Transfers,
    writes: Transfers,
    bytes_spilled: AtomicU64,
    memory_allocated: AtomicU64,
    /// Whether the query is profiled: timings and counters are kept.
    profiled: AtomicBool,
    timings: Mutex<BTreeMap<MetricName, MetricTiming>>,
    counters: Mutex<BTreeMap<MetricName, u64>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl QueryMetrics {
    /// The live metrics (`QueryMetrics::GetLiveMetrics`).
    pub fn live(&self) -> LiveMetrics {
        LiveMetrics {
            bytes_read: self.reads.bytes.load(Ordering::Relaxed),
            bytes_written: self.writes.bytes.load(Ordering::Relaxed),
            read_operations: self.reads.operations.load(Ordering::Relaxed),
            read_time: self.reads.seconds(),
            write_operations: self.writes.operations.load(Ordering::Relaxed),
            write_time: self.writes.seconds(),
            bytes_spilled: self.bytes_spilled.load(Ordering::Relaxed),
            memory_allocated: self.memory_allocated.load(Ordering::Relaxed),
        }
    }

    /// Starts the live metrics of a new query (`QueryMetrics::ResetLiveMetrics`). They
    /// outlive their query, so that an idle connection shows those of its last one.
    pub fn reset_live(&self) {
        self.reads.reset();
        self.writes.reset();
        self.bytes_spilled.store(0, Ordering::Relaxed);
        self.memory_allocated.store(0, Ordering::Relaxed);
    }

    /// Forgets the timings and counters (`QueryMetrics::Reset`), and keeps those recorded
    /// from now on if the query is `profiled`.
    pub fn reset(&self, profiled: bool) {
        lock(&self.timings).clear();
        lock(&self.counters).clear();
        self.set_profiled(profiled);
    }

    /// Whether timings and counters are kept from now on.
    pub fn set_profiled(&self, profiled: bool) {
        self.profiled.store(profiled, Ordering::Release);
    }

    fn is_profiled(&self) -> bool {
        self.profiled.load(Ordering::Acquire)
    }

    /// Adds `duration`, between the timestamps `bounds`, to the timing of `name`
    /// (`QueryMetrics::UpdateMetric`), if the query is profiled.
    pub fn add_timing(&self, name: impl Into<MetricName>, duration: Duration, bounds: (i64, i64)) {
        if self.is_profiled() {
            lock(&self.timings)
                .entry(name.into())
                .or_default()
                .add(duration, bounds);
        }
    }

    /// The timings recorded so far.
    pub fn timings(&self) -> BTreeMap<MetricName, MetricTiming> {
        lock(&self.timings).clone()
    }

    /// The timing of `name` in seconds; 0 if it was not timed.
    pub fn seconds(&self, name: &str) -> f64 {
        lock(&self.timings)
            .get(name)
            .map_or(0.0, |timing| timing.duration.as_secs_f64())
    }

    /// The counters recorded so far.
    pub fn counters(&self) -> BTreeMap<MetricName, u64> {
        lock(&self.counters).clone()
    }

    /// Times `name` until the timer ends or is dropped, if the query is profiled
    /// (`QueryProfiler::StartTimer`).
    #[must_use]
    pub fn start_timer(self: &Arc<Self>, name: impl Into<MetricName>) -> MetricsTimer {
        MetricsTimer {
            running: self
                .is_profiled()
                .then(|| RunningTimer::new(Arc::clone(self), name.into())),
        }
    }
}

thread_local! {
    /// The metrics of the query this thread works on.
    static ACTIVE: RefCell<Option<Arc<QueryMetrics>>> = const { RefCell::new(None) };
}

/// Restores the thread's previously active metrics when dropped.
#[derive(Debug)]
pub struct ActiveMetricsGuard {
    #[allow(clippy::option_option, reason = "the outer `None`: nothing was replaced")]
    previous: Option<Option<Arc<QueryMetrics>>>,
}

impl Drop for ActiveMetricsGuard {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            ACTIVE.with(|active| *active.borrow_mut() = previous);
        }
    }
}

/// Makes `metrics` the metrics this thread records into until the guard is dropped;
/// `None` leaves the thread's metrics as they are.
#[must_use]
pub fn activate(metrics: Option<&Arc<QueryMetrics>>) -> ActiveMetricsGuard {
    ActiveMetricsGuard {
        previous: metrics
            .map(|metrics| ACTIVE.with(|active| active.borrow_mut().replace(Arc::clone(metrics)))),
    }
}

/// The metrics this thread records into, if it works on a query.
pub fn active_metrics() -> Option<Arc<QueryMetrics>> {
    ACTIVE.with(|active| active.borrow().clone())
}

/// Runs `record` on the metrics of the query this thread works on.
fn with_active(record: impl FnOnce(&Arc<QueryMetrics>)) {
    ACTIVE.with(|active| {
        if let Some(metrics) = active.borrow().as_ref() {
            record(metrics);
        }
    });
}

/// Counts a read of the running query (`QueryProfiler::TrackBytesRead`).
pub fn track_read(bytes: u64, elapsed: Duration) {
    with_active(|metrics| metrics.reads.add(bytes, elapsed));
}

/// Counts a write of the running query (`QueryProfiler::TrackBytesWritten`).
pub fn track_write(bytes: u64, elapsed: Duration) {
    with_active(|metrics| metrics.writes.add(bytes, elapsed));
}

/// Counts the reads of a file as reads of the running query.
#[derive(Debug)]
pub struct TrackedReader<R>(pub R);

impl<R: Read> Read for TrackedReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let started = Instant::now();
        let read = self.0.read(buffer)?;
        track_read(read as u64, started.elapsed());
        Ok(read)
    }
}

/// Counts bytes the running query moved to the temporary directory
/// (`QueryProfiler::TrackBytesSpilled`).
pub fn track_spill(bytes: u64) {
    with_active(|metrics| {
        metrics.bytes_spilled.fetch_add(bytes, Ordering::Relaxed);
    });
}

/// Counts memory the running query allocated (`QueryProfiler::TrackTotalMemoryAllocated`).
pub fn track_memory_allocated(bytes: u64) {
    with_active(|metrics| {
        metrics.memory_allocated.fetch_add(bytes, Ordering::Relaxed);
    });
}

/// Adds `amount` to the counter `name` of the running query, if it is profiled
/// (`QueryProfiler::AddToMetricCounter`).
pub fn add_to_counter(name: impl Into<MetricName>, amount: u64) {
    with_active(|metrics| {
        if metrics.is_profiled() {
            *lock(&metrics.counters).entry(name.into()).or_default() += amount;
        }
    });
}

/// Times `name` of the running query until the timer ends or is dropped, if it is profiled
/// (`QueryProfiler::StartTimer`).
#[must_use]
pub fn start_timer(name: &'static str) -> MetricsTimer {
    start_timer_with(|| Cow::Borrowed(name))
}

/// [`start_timer`] for a name that is only worth making for a profiled query.
#[must_use]
pub fn start_timer_with(name: impl FnOnce() -> MetricName) -> MetricsTimer {
    let mut running = None;
    with_active(|metrics| {
        if metrics.is_profiled() {
            running = Some(RunningTimer::new(Arc::clone(metrics), name()));
        }
    });
    MetricsTimer { running }
}

#[derive(Debug)]
struct RunningTimer {
    metrics: Arc<QueryMetrics>,
    name: MetricName,
    start: Instant,
    start_time: i64,
}

impl RunningTimer {
    fn new(metrics: Arc<QueryMetrics>, name: MetricName) -> Self {
        Self {
            metrics,
            name,
            start_time: current_timestamp(),
            start: Instant::now(),
        }
    }
}

/// A running timer of a metric (DuckDB's `MetricsTimer`); idle when the query is not
/// profiled.
#[derive(Debug, Default)]
pub struct MetricsTimer {
    running: Option<RunningTimer>,
}

impl MetricsTimer {
    /// Adds the elapsed time to the metric; the timer then stops.
    pub fn end(&mut self) {
        if let Some(timer) = self.running.take() {
            let elapsed = timer.start.elapsed();
            let bounds = (timer.start_time, current_timestamp());
            timer.metrics.add_timing(timer.name, elapsed, bounds);
        }
    }
}

impl Drop for MetricsTimer {
    fn drop(&mut self) {
        self.end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_metrics_are_counted_without_profiling() {
        let metrics = Arc::new(QueryMetrics::default());
        track_read(1, Duration::ZERO);
        {
            let _active = activate(Some(&metrics));
            track_read(100, Duration::from_millis(1));
            track_read(28, Duration::from_millis(1));
            track_write(5, Duration::ZERO);
            track_spill(7);
            track_memory_allocated(9);
            add_to_counter("storage.entries", 3);
            drop(start_timer("query.phase"));
        }
        track_write(1, Duration::ZERO);
        let live = metrics.live();
        assert_eq!((live.bytes_read, live.read_operations), (128, 2));
        assert_eq!((live.bytes_written, live.write_operations), (5, 1));
        assert_eq!((live.bytes_spilled, live.memory_allocated), (7, 9));
        assert!((live.read_time - 0.002).abs() < 1e-9);
        assert!(metrics.timings().is_empty() && metrics.counters().is_empty());
        metrics.reset_live();
        assert_eq!(metrics.live(), LiveMetrics::default());
    }

    #[test]
    fn a_profiled_query_keeps_timings_and_counters() {
        let metrics = Arc::new(QueryMetrics::default());
        metrics.reset(true);
        let _active = activate(Some(&metrics));
        add_to_counter("storage.entries", 3);
        add_to_counter("storage.entries", 4);
        assert_eq!(metrics.counters()["storage.entries"], 7);
        metrics.add_timing("phase", Duration::from_secs(1), (10, 20));
        metrics.add_timing("phase", Duration::from_secs(2), (5, 12));
        let timing = metrics.timings()["phase"];
        assert_eq!(timing.duration, Duration::from_secs(3));
        assert_eq!(timing.bounds, Some((5, 20)));
        drop(start_timer_with(|| "timed".into()));
        assert!(metrics.timings().contains_key("timed"));
        metrics.reset(false);
        assert!(metrics.timings().is_empty() && metrics.counters().is_empty());
        drop(start_timer("timed"));
        assert!(metrics.timings().is_empty());
    }

    #[test]
    fn live_metrics_are_sorted_by_name() {
        let names = LiveMetrics::default().by_name().map(|(name, _)| name);
        assert!(names.is_sorted());
    }
}
