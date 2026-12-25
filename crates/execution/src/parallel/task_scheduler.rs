//! The worker thread pool shared by every query of a database (DuckDB's `TaskScheduler`,
//! `task_scheduler.cpp`).
//!
//! Executors queue their tasks under a [`ProducerToken`]. Background workers run tasks of
//! any producer; the thread that runs a query works on its own producer's tasks while it
//! waits for the query to finish, so a query always makes progress even when every
//! worker is busy (e.g. with the outer query of a nested execution).

use std::cell::Cell;
use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

/// How much of its work a task does per call (DuckDB's `TaskExecutionMode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TaskExecutionMode {
    /// Run until the task is complete.
    ProcessAll,
    /// Do a bounded amount of work, then return so the caller can check on the query.
    ProcessPartial,
}

/// The outcome of [`Task::execute`] (DuckDB's `TaskExecutionResult`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TaskExecutionResult {
    Finished,
    /// The task must be executed again (after [`TaskExecutionMode::ProcessPartial`]).
    NotFinished,
    /// The task failed; the error was handed to its executor.
    Error,
    /// An operator of the task is blocked (`TASK_BLOCKED`): the task is descheduled until
    /// the operator's interrupt callback reschedules it.
    Blocked,
}

/// A unit of work run by the scheduler's threads (DuckDB's `Task`).
pub(crate) trait Task: Send {
    fn execute(&mut self, mode: TaskExecutionMode) -> TaskExecutionResult;

    /// Parks a task that returned [`TaskExecutionResult::Blocked`] until it is rescheduled
    /// (`Deschedule`). Tasks that never block drop themselves.
    fn deschedule(self: Box<Self>) {}

    /// Whether the task is blocked with a chunk for the query's result collector
    /// (`TaskBlockedOnResult`).
    fn task_blocked_on_result(&self) -> bool {
        false
    }
}

/// A queued task and the producer it belongs to.
struct QueuedTask {
    producer: u64,
    /// The stack the producer's query needs ([`ProducerToken::stack`]).
    stack: usize,
    task: Box<dyn Task>,
}

thread_local! {
    /// The stack the task this thread runs needs: an executor that the task starts (a
    /// recursive CTE's) queues its tasks with at least that much.
    static TASK_STACK: Cell<usize> = const { Cell::new(0) };
}

/// Restores the thread's [`TASK_STACK`] when a task ends, panicking or not.
struct TaskStackGuard(usize);

impl Drop for TaskStackGuard {
    fn drop(&mut self) {
        TASK_STACK.with(|stack| stack.set(self.0));
    }
}

/// Runs `work` for a task of a query that needs `stack` bytes of stack: where the thread's
/// stack continues if that much is left, else on a new segment of it
/// ([`roastedduck_common::stack::grow_to`]). The plan's measure sizes `stack`: operators
/// and expressions recurse as deep on any thread that runs the query's tasks as on the one
/// that started it.
pub(crate) fn on_task_stack<R>(stack: usize, work: impl FnOnce() -> R) -> R {
    let _restore = TaskStackGuard(TASK_STACK.with(|current| current.replace(stack)));
    roastedduck_common::stack::grow_to(stack, work)
}

/// Runs a queued task.
fn run_queued(queued: &mut QueuedTask, mode: TaskExecutionMode) -> TaskExecutionResult {
    let task = &mut queued.task;
    on_task_stack(queued.stack, || task.execute(mode))
}

/// Drops a finished task, whose last reference to its query may drop the query's plan,
/// on the stack the query needs.
fn drop_queued(queued: QueuedTask) {
    let stack = queued.stack;
    on_task_stack(stack, move || drop(queued));
}

#[derive(Default)]
struct Queue {
    tasks: VecDeque<QueuedTask>,
    next_producer: u64,
    /// Workers waiting for a task, including those woken but not running yet.
    idle: usize,
    /// Workers woken for a task that are not running yet.
    waking: usize,
}

impl Queue {
    /// How many workers to wake so that one comes for every queued task. A worker on its way
    /// takes any task, so it counts for one queued since: waking takes a system call, and the
    /// thread running a small query is done with several tasks before a worker runs. `takers`
    /// threads that are awake take a task next.
    fn workers_to_wake(&mut self, takers: usize) -> usize {
        let missing = self.tasks.len().saturating_sub(self.waking + takers);
        let count = missing.min(self.idle - self.waking);
        self.waking += count;
        count
    }
}

/// The state shared by the scheduler, its workers and the producer tokens.
#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    /// Wakes background workers: one per queued task ([`Queue::workers_to_wake`]), and all
    /// of them when workers must stop.
    work: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The most background workers a scheduler starts, whatever `threads` asks for.
///
/// DuckDB starts `threads - 1` workers and stops at the first thread the system refuses
/// (`TaskSchedulerPool::RelaunchThreads`). roastedDuck's workers reserve a deep stack
/// ([`roastedduck_common::stack::WORKER_STACK`]), and starting about ten thousand of them
/// made the macOS kernel panic (a pthread spinlock timeout after `SET threads = 100000`,
/// 2026-12-15). More workers than this cannot run at once anyway; `threads` still reports
/// the requested value, so the difference is not visible to SQL. The workers of all the
/// process's schedulers also come from one budget
/// ([`roastedduck_common::threads::SCHEDULER_WORKERS`]), so a process that opens many
/// databases does not multiply them.
fn max_workers() -> usize {
    roastedduck_common::threads::max_threads()
}

/// A background worker and the flag that keeps it running.
struct WorkerThread {
    marker: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

/// The pool of worker threads (DuckDB's `TaskScheduler`). `threads` counts the thread
/// running the query too, so `threads - 1` background workers are started (lazily, when
/// the first query needs them).
pub struct TaskScheduler {
    shared: Arc<Shared>,
    workers: Mutex<Vec<WorkerThread>>,
    /// The `threads` setting.
    requested_threads: AtomicUsize,
}

impl fmt::Debug for TaskScheduler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaskScheduler")
            .field("threads", &self.number_of_threads())
            .finish_non_exhaustive()
    }
}

impl TaskScheduler {
    /// A scheduler running queries on `threads` threads (at least one).
    pub fn new(threads: usize) -> Self {
        Self {
            shared: Arc::default(),
            workers: Mutex::default(),
            requested_threads: AtomicUsize::new(threads.max(1)),
        }
    }

    /// The `threads` setting: how many threads may work on one query, the thread running
    /// it included (DuckDB's `NumberOfThreads`).
    pub fn number_of_threads(&self) -> usize {
        self.requested_threads.load(Ordering::Relaxed)
    }

    /// The background workers running.
    #[cfg(test)]
    pub(crate) fn worker_count(&self) -> usize {
        self.workers.lock().unwrap_or_else(PoisonError::into_inner).len()
    }

    /// How many threads can work on one query at once: the `threads` setting, at most the
    /// workers the scheduler starts ([`max_workers`]) and the thread running the query.
    pub fn parallelism(&self) -> usize {
        self.number_of_threads().min(max_workers() + 1)
    }

    /// `SET threads`: changes the number of threads; workers are relaunched by the next
    /// query (`TaskScheduler::SetThreads` with one external thread).
    pub fn set_threads(&self, threads: usize) {
        self.requested_threads.store(threads.max(1), Ordering::Relaxed);
    }

    /// Starts or stops background workers so that `threads - 1` are running, at most
    /// [`max_workers`] (`RelaunchThreads`). Stopped workers finish the task they are
    /// running first.
    fn relaunch_threads(&self) {
        let wanted = (self.number_of_threads() - 1).min(max_workers());
        let mut workers = self.workers.lock().unwrap_or_else(PoisonError::into_inner);
        if workers.len() == wanted {
            return;
        }
        if workers.len() > wanted {
            // Cleared under the queue lock, like in `drop`, so no stopping worker misses
            // the wake-up below.
            let _queue = self.shared.lock();
            while workers.len() > wanted {
                if let Some(worker) = workers.pop() {
                    worker.marker.store(false, Ordering::Release);
                }
            }
        }
        while workers.len() < wanted {
            // Without a thread of the process-wide budget the query threads run the tasks.
            let Some(permit) = roastedduck_common::threads::SCHEDULER_WORKERS.try_acquire() else {
                break;
            };
            let marker = Arc::new(AtomicBool::new(true));
            let shared = Arc::clone(&self.shared);
            let thread_marker = Arc::clone(&marker);
            // Workers run the tasks of any query, so their stacks are what the plan measure
            // gives the thread that starts a query, reserved and committed as used. A
            // query deeper than that still grows a task's stack (`on_task_stack`).
            let spawned = std::thread::Builder::new()
                .name("roastedduck-worker".to_owned())
                .stack_size(roastedduck_common::stack::WORKER_STACK)
                .spawn(move || {
                    // Given back when the worker ends.
                    let _permit = permit;
                    execute_forever(&shared, &thread_marker);
                });
            match spawned {
                Ok(handle) => workers.push(WorkerThread { marker, handle }),
                // Without more threads the query threads still run every task.
                Err(_) => break,
            }
        }
        drop(workers);
        self.shared.work.notify_all();
    }

    /// Runs queued tasks of any query on the calling thread, at most `max_tasks`, until
    /// none is queued or `marker` (if given) is cleared; returns how many ran
    /// (`ExecuteTasks`, for threads a client lends the database).
    pub fn execute_tasks(&self, marker: Option<&AtomicBool>, max_tasks: usize) -> usize {
        let mut completed = 0;
        while completed < max_tasks && marker.is_none_or(|marker| marker.load(Ordering::Acquire)) {
            let Some(mut queued) = self.shared.lock().tasks.pop_front() else {
                break;
            };
            match run_queued(&mut queued, TaskExecutionMode::ProcessAll) {
                TaskExecutionResult::NotFinished => self.shared.lock().tasks.push_back(queued),
                TaskExecutionResult::Blocked => queued.task.deschedule(),
                TaskExecutionResult::Finished | TaskExecutionResult::Error => drop_queued(queued),
            }
            completed += 1;
        }
        completed
    }

    /// Runs queued tasks of any query on the calling thread until `marker` is cleared,
    /// waiting for tasks when none is queued (`ExecuteForever`, for threads a client lends
    /// the database); [`TaskScheduler::signal`] wakes it to see the cleared marker.
    pub fn execute_forever(&self, marker: &AtomicBool) {
        execute_forever(&self.shared, marker);
    }

    /// Wakes the threads waiting for tasks in [`TaskScheduler::execute_forever`] after
    /// their marker was cleared (`Signal`).
    pub fn signal(&self) {
        drop(self.shared.lock());
        self.shared.work.notify_all();
    }

    /// A token under which an executor queues the tasks of a query that needs `stack`
    /// bytes of stack (`CreateProducer`); started by a task, at least as much as that
    /// task's. Makes sure the background workers for the current `threads` setting are
    /// running.
    pub(crate) fn create_producer(&self, stack: usize) -> ProducerToken {
        self.relaunch_threads();
        let id = {
            let mut queue = self.shared.lock();
            queue.next_producer += 1;
            queue.next_producer
        };
        ProducerToken {
            id,
            stack: stack.max(TASK_STACK.with(Cell::get)),
            shared: Arc::clone(&self.shared),
            done: Arc::default(),
        }
    }
}

impl Drop for TaskScheduler {
    fn drop(&mut self) {
        let workers = std::mem::take(self.workers.get_mut().unwrap_or_else(PoisonError::into_inner));
        {
            // The markers are cleared under the queue lock: a worker either sees the
            // cleared marker before waiting, or is already waiting when notified. Clearing
            // them outside the lock lost the wake-up of a worker between its check and its
            // wait, and the join below then hung.
            let _queue = self.shared.lock();
            for worker in &workers {
                worker.marker.store(false, Ordering::Release);
            }
        }
        self.shared.work.notify_all();
        for worker in workers {
            // A worker only panics if a task did; the task's executor has reported it.
            let _ = worker.handle.join();
        }
    }
}

/// A background worker's loop: run queued tasks until `marker` is cleared
/// (`ExecuteForever`).
fn execute_forever(shared: &Shared, marker: &AtomicBool) {
    let mut queue = shared.lock();
    loop {
        if !marker.load(Ordering::Acquire) {
            return;
        }
        let Some(mut queued) = queue.tasks.pop_front() else {
            queue.idle += 1;
            queue = shared.work.wait(queue).unwrap_or_else(PoisonError::into_inner);
            queue.idle -= 1;
            queue.waking = queue.waking.saturating_sub(1);
            continue;
        };
        drop(queue);
        let result = run_queued(&mut queued, TaskExecutionMode::ProcessAll);
        match result {
            TaskExecutionResult::NotFinished => {
                queue = shared.lock();
                queue.tasks.push_back(queued);
            }
            TaskExecutionResult::Blocked => {
                // Outside the lock: rescheduling the task queues it again.
                queued.task.deschedule();
                queue = shared.lock();
            }
            TaskExecutionResult::Finished | TaskExecutionResult::Error => {
                // Tasks are dropped outside the lock: their destructors may notify the queue.
                drop_queued(queued);
                queue = shared.lock();
            }
        }
    }
}

/// An executor's handle on the scheduler's queue (DuckDB's `ProducerToken`). Dropping it
/// discards the producer's tasks that are still queued.
pub(crate) struct ProducerToken {
    id: u64,
    /// The stack the producer's query needs, which its tasks run with.
    stack: usize,
    shared: Arc<Shared>,
    /// Wakes the query threads waiting in [`ProducerToken::wait`]: when tasks of this producer
    /// are queued and when its query may be complete. One per producer, so that the steps of a
    /// query inside a query (a recursive CTE's) do not wake the thread waiting for the outer.
    done: Arc<Condvar>,
}

impl fmt::Debug for ProducerToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProducerToken")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl ProducerToken {
    /// Queues `tasks` (`ScheduleTasks`).
    pub fn schedule_tasks(&self, tasks: Vec<Box<dyn Task>>) {
        self.schedule(tasks, 0);
    }

    /// Queues `tasks` for a thread that looks for a task as soon as it is done with what it
    /// is doing: no worker is woken for one of them.
    pub fn schedule_own_tasks(&self, tasks: Vec<Box<dyn Task>>) {
        self.schedule(tasks, 1);
    }

    fn schedule(&self, tasks: Vec<Box<dyn Task>>, takers: usize) {
        if tasks.is_empty() {
            return;
        }
        let mut queue = self.shared.lock();
        queue.tasks.extend(tasks.into_iter().map(|task| QueuedTask {
            producer: self.id,
            stack: self.stack,
            task,
        }));
        let wake = queue.workers_to_wake(takers);
        drop(queue);
        for _ in 0..wake {
            self.shared.work.notify_one();
        }
        self.done.notify_all();
    }

    /// The stack the producer's query needs.
    pub fn stack(&self) -> usize {
        self.stack
    }

    /// Takes the oldest queued task of this producer (`GetTaskFromProducer`).
    pub fn take_task(&self) -> Option<Box<dyn Task>> {
        let mut queue = self.shared.lock();
        let position = queue.tasks.iter().position(|queued| queued.producer == self.id)?;
        queue.tasks.remove(position).map(|queued| queued.task)
    }

    /// Like [`ProducerToken::wait`], but for at most `timeout`.
    pub fn wait_timeout(&self, done: impl Fn() -> bool, timeout: std::time::Duration) {
        let deadline = std::time::Instant::now() + timeout;
        let mut queue = self.shared.lock();
        while !done() && !queue.tasks.iter().any(|queued| queued.producer == self.id) {
            let now = std::time::Instant::now();
            if now >= deadline {
                return;
            }
            queue = self
                .done
                .wait_timeout(queue, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Blocks until a task of this producer is queued or `done()` holds. `done` is
    /// checked with the queue locked, so a state change followed by
    /// [`ProducerToken::notify`] is never missed.
    pub fn wait(&self, done: impl Fn() -> bool) {
        let mut queue = self.shared.lock();
        while !done() && !queue.tasks.iter().any(|queued| queued.producer == self.id) {
            queue = self.done.wait(queue).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Wakes the threads waiting in [`ProducerToken::wait`] to re-check their condition.
    pub fn notify(&self) {
        drop(self.shared.lock());
        self.done.notify_all();
    }

    /// A handle that does what [`ProducerToken::notify`] does, for the producer's tasks.
    pub fn notifier(&self) -> ProducerNotifier {
        ProducerNotifier(Arc::clone(&self.shared), Arc::clone(&self.done))
    }
}

/// Wakes the threads waiting in [`ProducerToken::wait`] (see [`ProducerToken::notifier`]).
#[derive(Clone)]
pub(crate) struct ProducerNotifier(Arc<Shared>, Arc<Condvar>);

impl fmt::Debug for ProducerNotifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ProducerNotifier")
    }
}

impl ProducerNotifier {
    pub fn notify(&self) {
        drop(self.0.lock());
        self.1.notify_all();
    }
}

impl Drop for ProducerToken {
    fn drop(&mut self) {
        let removed: VecDeque<QueuedTask> = {
            let mut queue = self.shared.lock();
            let (mine, others) = std::mem::take(&mut queue.tasks)
                .into_iter()
                .partition(|queued| queued.producer == self.id);
            queue.tasks = others;
            mine
        };
        // Tasks are dropped outside the lock: their destructors may notify the queue.
        drop(removed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Counter(Arc<AtomicUsize>, usize);

    impl Task for Counter {
        fn execute(&mut self, mode: TaskExecutionMode) -> TaskExecutionResult {
            self.0.fetch_add(1, Ordering::SeqCst);
            if mode == TaskExecutionMode::ProcessPartial && self.1 > 0 {
                self.1 -= 1;
                return TaskExecutionResult::NotFinished;
            }
            TaskExecutionResult::Finished
        }
    }

    struct Meeting(Arc<std::sync::Barrier>);

    impl Task for Meeting {
        fn execute(&mut self, _: TaskExecutionMode) -> TaskExecutionResult {
            self.0.wait();
            TaskExecutionResult::Finished
        }
    }

    /// A task that counts its runs and wakes the query thread, as an executor's tasks
    /// do when they finish (`ProducerToken::notify`).
    struct NotifyingCounter(Arc<AtomicUsize>, ProducerNotifier);

    impl Task for NotifyingCounter {
        fn execute(&mut self, _: TaskExecutionMode) -> TaskExecutionResult {
            self.0.fetch_add(1, Ordering::SeqCst);
            self.1.notify();
            TaskExecutionResult::Finished
        }
    }

    #[test]
    fn workers_and_the_producer_run_every_task() {
        let scheduler = TaskScheduler::new(4);
        let producer = scheduler.create_producer(0);
        let count = Arc::new(AtomicUsize::new(0));
        // The workers' last tasks may finish after the producer started waiting: they
        // must wake it.
        let tasks: Vec<Box<dyn Task>> = (0..100)
            .map(|_| Box::new(NotifyingCounter(Arc::clone(&count), producer.notifier())) as Box<dyn Task>)
            .collect();
        producer.schedule_tasks(tasks);
        while let Some(mut task) = producer.take_task() {
            task.execute(TaskExecutionMode::ProcessAll);
        }
        producer.wait(|| count.load(Ordering::SeqCst) == 100);
        assert_eq!(count.load(Ordering::SeqCst), 100);
    }

    #[test]
    fn one_worker_is_woken_per_queued_task() {
        let task = || QueuedTask {
            producer: 1,
            stack: 0,
            task: Box::new(Counter(Arc::default(), 0)),
        };
        let mut queue = Queue {
            idle: 3,
            ..Queue::default()
        };
        assert_eq!(queue.workers_to_wake(0), 0);
        queue.tasks.extend([task(), task()]);
        assert_eq!(queue.workers_to_wake(0), 2);
        // The query's thread took both tasks and queued another one: two workers are coming.
        queue.tasks.clear();
        queue.tasks.push_back(task());
        assert_eq!(queue.workers_to_wake(0), 0);
        // Only one more worker is idle.
        queue.tasks.extend([task(), task(), task()]);
        assert_eq!(queue.workers_to_wake(0), 1);
        assert_eq!(queue.workers_to_wake(0), 0);
    }

    /// Tasks that can only finish while all of them run: a wake-up lost for one hangs them.
    #[test]
    fn every_queued_task_gets_an_idle_worker() {
        let scheduler = TaskScheduler::new(5);
        let producer = scheduler.create_producer(0);
        for round in 0..2000 {
            let tasks = 1 + round % 4;
            let barrier = Arc::new(std::sync::Barrier::new(tasks + 1));
            for _ in 0..tasks {
                producer.schedule_tasks(vec![Box::new(Meeting(Arc::clone(&barrier)))]);
            }
            barrier.wait();
        }
    }

    #[test]
    fn set_threads_relaunches_workers() {
        let scheduler = TaskScheduler::new(3);
        drop(scheduler.create_producer(0));
        assert_eq!(scheduler.workers.lock().unwrap().len(), 2);
        scheduler.set_threads(1);
        drop(scheduler.create_producer(0));
        assert_eq!(scheduler.workers.lock().unwrap().len(), 0);
        assert_eq!(scheduler.number_of_threads(), 1);
    }

    #[test]
    fn huge_thread_counts_start_at_most_max_workers() {
        let scheduler = TaskScheduler::new(1);
        scheduler.set_threads(100_000);
        drop(scheduler.create_producer(0));
        assert_eq!(scheduler.workers.lock().unwrap().len(), max_workers());
        assert_eq!(scheduler.number_of_threads(), 100_000);
        scheduler.set_threads(2);
        drop(scheduler.create_producer(0));
        assert_eq!(scheduler.workers.lock().unwrap().len(), 1);
    }

    #[test]
    fn dropping_a_producer_discards_its_tasks() {
        let scheduler = TaskScheduler::new(1);
        let producer = scheduler.create_producer(0);
        let count = Arc::new(AtomicUsize::new(0));
        producer.schedule_tasks(vec![Box::new(Counter(Arc::clone(&count), 0))]);
        drop(producer);
        assert!(scheduler.shared.lock().tasks.is_empty());
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }
}
