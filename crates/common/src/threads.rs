//! Bounds on the threads roastedDuck starts.
//!
//! On 2026-12-15 `SET threads = 100000` started about ten thousand scheduler workers with
//! 64 MiB stack reservations, and the macOS kernel panicked. So no setting, input or data
//! size decides alone how many threads run: parallel work runs as tasks on the scheduler,
//! whose workers come from the process-wide [`SCHEDULER_WORKERS`] budget, and the few
//! helpers that start threads of their own (I/O transfers, pool reapers) take them from
//! [`HELPER_THREADS`] and do without when the budget is spent.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The most threads the process runs for one purpose, whatever a setting or the data asks
/// for: 8 × the cores, at least 256 and at most 1,024. More could not run at once anyway.
pub fn max_threads() -> usize {
    // Every query asks, and the answer takes a system call.
    static MAX_THREADS: OnceLock<usize> = OnceLock::new();
    *MAX_THREADS.get_or_init(|| {
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        cores.saturating_mul(8).clamp(256, 1024)
    })
}

/// A process-wide budget of threads: a counting semaphore that never waits. A thread is
/// started only with a [`ThreadPermit`] of the budget, and gives it back when it ends.
#[derive(Debug)]
pub struct ThreadBudget {
    used: AtomicUsize,
    /// How many threads the budget allows.
    limit: fn() -> usize,
}

impl ThreadBudget {
    /// A budget of `limit()` threads.
    pub const fn new(limit: fn() -> usize) -> Self {
        Self {
            used: AtomicUsize::new(0),
            limit,
        }
    }

    /// A permit for one more thread, or `None` once `limit()` threads hold one.
    pub fn try_acquire(&'static self) -> Option<ThreadPermit> {
        let limit = (self.limit)();
        self.used
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                (used < limit).then_some(used + 1)
            })
            .ok()
            .map(|_| ThreadPermit { budget: self })
    }

    /// The threads running with a permit of this budget.
    pub fn used(&self) -> usize {
        self.used.load(Ordering::Acquire)
    }
}

/// One thread of a [`ThreadBudget`], given back when dropped (when the thread ends).
#[derive(Debug)]
pub struct ThreadPermit {
    budget: &'static ThreadBudget,
}

impl Drop for ThreadPermit {
    fn drop(&mut self) {
        self.budget.used.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The workers of every database's task scheduler in the process: twice [`max_threads`].
/// A scheduler starts at most `threads - 1` workers and at most [`max_threads`], so one
/// database never takes the whole budget, and a process that opens many databases holds at
/// most twice that many workers in all. A query whose scheduler got fewer workers than
/// `threads` asks for runs the rest of its tasks on the thread that runs it.
pub static SCHEDULER_WORKERS: ThreadBudget = ThreadBudget::new(scheduler_workers);

fn scheduler_workers() -> usize {
    max_threads() * 2
}

/// The threads helpers start beside the scheduler: S3 part uploads, parallel Azure reads,
/// PostgreSQL pool reapers; [`max_threads`] of them. Without a permit a transfer runs on
/// the calling thread, and a pool expires its connections when they are acquired.
pub static HELPER_THREADS: ThreadBudget = ThreadBudget::new(max_threads);

/// The threads of this process, if the platform tells.
#[cfg(target_os = "macos")]
pub fn process_thread_count() -> Option<usize> {
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
    let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_taskinfo>()).ok()?;
    // SAFETY: `info` is a writable buffer of `size` bytes for the `PROC_PIDTASKINFO` flavor.
    let written = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    // SAFETY: `proc_pidinfo` filled the whole structure.
    let info = unsafe { info.assume_init() };
    usize::try_from(info.pti_threadnum).ok()
}

/// The threads of this process, if the platform tells.
#[cfg(target_os = "linux")]
pub fn process_thread_count() -> Option<usize> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("Threads:"))
        .and_then(|count| count.trim().parse().ok())
}

/// The threads of this process, if the platform tells.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn process_thread_count() -> Option<usize> {
    None
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_budget_hands_out_at_most_max_threads_permits() {
        static BUDGET: ThreadBudget = ThreadBudget::new(max_threads);
        let permits: Vec<_> = std::iter::from_fn(|| BUDGET.try_acquire()).take(5_000).collect();
        assert_eq!(permits.len(), max_threads());
        assert!(BUDGET.try_acquire().is_none());
        drop(permits);
        assert_eq!(BUDGET.used(), 0);
        assert!(BUDGET.try_acquire().is_some());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn the_process_thread_count_sees_a_new_thread() {
        let before = process_thread_count().unwrap();
        assert!(before >= 1);
        let (started, wait) = std::sync::mpsc::channel();
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            started.send(()).unwrap();
            stopped.recv().ok();
        });
        wait.recv().unwrap();
        // Other tests of this binary start and stop threads meanwhile: only a lower bound
        // holds for sure.
        assert!(process_thread_count().unwrap() >= 2);
        stop.send(()).unwrap();
        thread.join().unwrap();
    }
}
