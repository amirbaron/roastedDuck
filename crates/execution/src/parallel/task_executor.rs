//! Tasks that a thread schedules and waits for (DuckDB's `TaskExecutor`,
//! `task_executor.cpp`): the scheduler's workers run them, and so does the waiting thread.
//! Functions that work in parallel (the TPC-H and TPC-DS generators) use it instead of
//! starting threads of their own.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use roastedduck_common::{Error, Result};
use roastedduck_function::{FunctionScheduler, ScheduledTask, TaskGroup};

use super::task_scheduler::{
    ProducerNotifier, ProducerToken, Task, TaskExecutionMode, TaskExecutionResult, TaskScheduler, on_task_stack,
};

/// The state an executor shares with its tasks.
#[derive(Debug)]
struct ExecutorState {
    /// The tasks that finished, ran or not (`completed_tasks`).
    completed: AtomicUsize,
    /// Set by the first failure, and by cancelling: tasks that have not started skip their
    /// work (`HasError() || IsCancelled()`).
    skip: AtomicBool,
    /// The first error of a task (`error_manager`).
    error: Mutex<Option<Error>>,
    notifier: ProducerNotifier,
}

impl ExecutorState {
    fn push_error(&self, error: Error) {
        self.error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert(error);
        self.skip.store(true, Ordering::Release);
    }

    /// `FinishTask`: counts a finished task and wakes the waiting thread.
    fn finish_task(&self) {
        self.completed.fetch_add(1, Ordering::AcqRel);
        self.notifier.notify();
    }
}

/// The wrapper around every scheduled task (`TaskExecutorTask`): skips the work after a
/// failure, turns a panic into an error and counts the task as finished on every path.
struct ExecutorTask {
    work: Option<ScheduledTask>,
    state: Arc<ExecutorState>,
}

impl Task for ExecutorTask {
    fn execute(&mut self, _mode: TaskExecutionMode) -> TaskExecutionResult {
        let Some(work) = self.work.take() else {
            return TaskExecutionResult::Finished;
        };
        let result = if self.state.skip.load(Ordering::Acquire) {
            drop(work);
            TaskExecutionResult::Finished
        } else {
            // The work (and what it holds) is consumed before the task counts as finished.
            match catch_unwind(AssertUnwindSafe(work)) {
                Ok(Ok(())) => TaskExecutionResult::Finished,
                Ok(Err(error)) => {
                    self.state.push_error(error);
                    TaskExecutionResult::Error
                }
                Err(panic) => {
                    let message = panic
                        .downcast_ref::<&str>()
                        .map(|message| (*message).to_owned())
                        .or_else(|| panic.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "unknown panic".to_owned());
                    self.state
                        .push_error(Error::internal(format!("task panicked: {message}")));
                    TaskExecutionResult::Error
                }
            }
        };
        self.state.finish_task();
        result
    }
}

impl Drop for ExecutorTask {
    fn drop(&mut self) {
        // A task discarded without running (its producer went away) finishes too, so a
        // drain always ends.
        if self.work.take().is_some() {
            self.state.finish_task();
        }
    }
}

/// Tasks scheduled together on the scheduler (DuckDB's `TaskExecutor`). The thread that
/// waits for them ([`TaskGroup::work_until`]) runs the queued ones itself, so they finish
/// even when every worker is busy. Dropping it cancels the tasks that have not started
/// and waits for the running ones (`~TaskExecutor`'s `CancelAndDrain`).
pub struct TaskExecutor {
    token: ProducerToken,
    state: Arc<ExecutorState>,
    /// The tasks scheduled (`total_tasks`).
    total: usize,
}

impl std::fmt::Debug for TaskExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskExecutor")
            .field("total", &self.total)
            .field("completed", &self.state.completed.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl TaskExecutor {
    /// An executor of tasks on `scheduler` (`TaskExecutor(scheduler)`).
    pub fn new(scheduler: &TaskScheduler) -> Self {
        let token = scheduler.create_producer(0);
        let state = Arc::new(ExecutorState {
            completed: AtomicUsize::new(0),
            skip: AtomicBool::new(false),
            error: Mutex::new(None),
            notifier: token.notifier(),
        });
        Self {
            token,
            state,
            total: 0,
        }
    }

    fn completed(&self) -> usize {
        self.state.completed.load(Ordering::Acquire)
    }

    /// Runs the queued tasks on this thread and waits for the running ones, until `done()`
    /// holds or every task finished (`DrainTasks`, which can also stop early).
    fn drain(&self, done: &dyn Fn() -> bool) {
        loop {
            let seen = self.completed();
            if seen == self.total || done() {
                return;
            }
            if let Some(mut task) = self.token.take_task() {
                let stack = self.token.stack();
                on_task_stack(stack, || task.execute(TaskExecutionMode::ProcessAll));
                on_task_stack(stack, move || drop(task));
                continue;
            }
            // Woken when one of our tasks is queued or finishes.
            self.token.wait(|| self.state.completed.load(Ordering::Acquire) != seen);
        }
    }
}

impl TaskGroup for TaskExecutor {
    fn schedule(&mut self, task: ScheduledTask) {
        self.total += 1;
        self.token.schedule_tasks(vec![Box::new(ExecutorTask {
            work: Some(task),
            state: Arc::clone(&self.state),
        })]);
    }

    fn unfinished(&self) -> usize {
        self.total - self.completed()
    }

    fn work_until(&self, done: &dyn Fn() -> bool) -> Result<()> {
        let state = Arc::clone(&self.state);
        self.drain(&|| state.skip.load(Ordering::Acquire) || done());
        if !self.state.skip.load(Ordering::Acquire) {
            return Ok(());
        }
        // A task failed: the others skip their work; the error is reported once none
        // runs any more.
        self.drain(&|| false);
        match self.state.error.lock().unwrap_or_else(PoisonError::into_inner).take() {
            Some(error) => Err(error),
            None => Err(Error::internal("tasks were cancelled")),
        }
    }
}

impl Drop for TaskExecutor {
    fn drop(&mut self) {
        // `CancelAndDrain`: tasks that have not started skip their work.
        self.state.skip.store(true, Ordering::Release);
        self.drain(&|| false);
    }
}

impl FunctionScheduler for super::super::ClientEnv {
    fn parallelism(&self) -> usize {
        self.scheduler.parallelism()
    }

    fn task_group(&self) -> Box<dyn TaskGroup> {
        Box::new(TaskExecutor::new(&self.scheduler))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use std::collections::HashSet;
    use std::thread::ThreadId;

    use super::*;

    fn group(scheduler: &TaskScheduler) -> TaskExecutor {
        TaskExecutor::new(scheduler)
    }

    #[test]
    fn every_task_runs_on_the_scheduler_threads() {
        let scheduler = TaskScheduler::new(4);
        let threads = Arc::new(Mutex::new(HashSet::<ThreadId>::new()));
        let count = Arc::new(AtomicUsize::new(0));
        let mut executor = group(&scheduler);
        for _ in 0..2_000 {
            let (threads, count) = (Arc::clone(&threads), Arc::clone(&count));
            executor.schedule(Box::new(move || {
                threads.lock().unwrap().insert(std::thread::current().id());
                count.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }));
        }
        executor.work_on_tasks().unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 2_000);
        // The three workers and the waiting thread, never a thread of its own.
        assert!(threads.lock().unwrap().len() <= 4);
        assert_eq!(scheduler.worker_count(), 3);
    }

    #[test]
    fn one_thread_runs_every_task_itself() {
        let scheduler = TaskScheduler::new(1);
        let threads = Arc::new(Mutex::new(HashSet::<ThreadId>::new()));
        let mut executor = group(&scheduler);
        for _ in 0..100 {
            let threads = Arc::clone(&threads);
            executor.schedule(Box::new(move || {
                threads.lock().unwrap().insert(std::thread::current().id());
                Ok(())
            }));
        }
        executor.work_on_tasks().unwrap();
        let threads = threads.lock().unwrap();
        assert_eq!(*threads, HashSet::from([std::thread::current().id()]));
    }

    #[test]
    fn a_failure_skips_the_queued_tasks_and_is_returned() {
        let scheduler = TaskScheduler::new(1);
        let ran = Arc::new(AtomicUsize::new(0));
        let mut executor = group(&scheduler);
        executor.schedule(Box::new(|| Err(Error::invalid_input("first"))));
        for _ in 0..10 {
            let ran = Arc::clone(&ran);
            executor.schedule(Box::new(move || {
                ran.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }));
        }
        let error = executor.work_on_tasks().unwrap_err();
        assert_eq!(error.raw_message(), "first");
        assert_eq!(ran.load(Ordering::SeqCst), 0);
        assert_eq!(executor.unfinished(), 0);
    }

    #[test]
    fn a_panic_becomes_an_error() {
        let scheduler = TaskScheduler::new(2);
        let mut executor = group(&scheduler);
        executor.schedule(Box::new(|| panic!("generator bug")));
        let error = executor.work_on_tasks().unwrap_err();
        assert!(error.raw_message().contains("generator bug"), "{}", error.raw_message());
    }

    #[test]
    fn work_until_stops_when_done_holds() {
        let scheduler = TaskScheduler::new(1);
        let ran = Arc::new(AtomicUsize::new(0));
        let mut executor = group(&scheduler);
        for _ in 0..10 {
            let ran = Arc::clone(&ran);
            executor.schedule(Box::new(move || {
                ran.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }));
        }
        let observed = Arc::clone(&ran);
        executor
            .work_until(&|| observed.load(Ordering::SeqCst) >= 3)
            .unwrap();
        assert_eq!(ran.load(Ordering::SeqCst), 3);
        assert_eq!(executor.unfinished(), 7);
        executor.work_on_tasks().unwrap();
        assert_eq!(ran.load(Ordering::SeqCst), 10);
    }

    #[test]
    fn dropping_the_executor_skips_the_queued_tasks() {
        let scheduler = TaskScheduler::new(1);
        let ran = Arc::new(AtomicUsize::new(0));
        let mut executor = group(&scheduler);
        for _ in 0..10 {
            let ran = Arc::clone(&ran);
            executor.schedule(Box::new(move || {
                ran.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }));
        }
        drop(executor);
        assert_eq!(ran.load(Ordering::SeqCst), 0);
    }

    #[derive(Debug)]
    struct Scheduled(TaskScheduler);

    impl FunctionScheduler for Scheduled {
        fn parallelism(&self) -> usize {
            self.0.parallelism()
        }

        fn task_group(&self) -> Box<dyn TaskGroup> {
            Box::new(group(&self.0))
        }
    }

    #[test]
    fn a_parallel_map_keeps_the_order_and_reports_the_first_failure() {
        for threads in [1, 4] {
            let client = Arc::new(roastedduck_function::FunctionClient::default());
            client.set_scheduler(Arc::new(Scheduled(TaskScheduler::new(threads))));
            assert!(client.map_in_parallel(0, Ok).unwrap().is_empty());
            let expected: Vec<usize> = (0..500).map(|index| index * 2).collect();
            assert_eq!(client.map_in_parallel(500, |index| Ok(index * 2)).unwrap(), expected);
            for _ in 0..50 {
                let result = client.map_in_parallel(500, |index| {
                    if index % 100 == 77 {
                        return Err(Error::invalid_input(format!("file {index}")));
                    }
                    Ok(roastedduck_function::file_system::opener().is_some())
                });
                assert_eq!(result.unwrap_err().raw_message(), "file 77");
            }
        }
    }

    #[test]
    fn parallelism_is_bounded_by_the_workers() {
        let scheduler = TaskScheduler::new(3);
        assert_eq!(scheduler.parallelism(), 3);
        scheduler.set_threads(1_000_000);
        assert!(scheduler.parallelism() <= 1_025);
    }
}
