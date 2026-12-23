//! Waking operators that blocked (DuckDB's `InterruptState`, `parallel/interrupt.cpp`).
//!
//! An operator that cannot continue (a streaming result collector whose buffer is full)
//! keeps the interrupt state of its task and returns `Blocked`; the task is descheduled.
//! Once the operator can continue, [`InterruptState::callback`] reschedules the task.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use super::executor::ExecutorShared;

/// Who to wake when a blocked operator can continue (`InterruptState`).
#[derive(Clone, Debug, Default)]
pub struct InterruptState {
    mode: InterruptMode,
}

#[derive(Clone, Debug, Default)]
enum InterruptMode {
    /// The operator is not run by a task and must not block (`NO_INTERRUPTS`).
    #[default]
    NoInterrupts,
    /// Reschedule task `task_id` of the executor (`TASK`); a no-op once the query ended.
    Task {
        executor: Weak<ExecutorShared>,
        task_id: u64,
    },
}

impl InterruptState {
    /// The state of task `task_id` of `executor`.
    pub(crate) fn task(executor: Weak<ExecutorShared>, task_id: u64) -> Self {
        Self {
            mode: InterruptMode::Task { executor, task_id },
        }
    }

    /// Whether an operator may block with this state.
    pub fn can_block(&self) -> bool {
        matches!(self.mode, InterruptMode::Task { .. })
    }

    /// Wakes the query thread waiting for tasks: a streaming result has a chunk to read.
    pub fn wake_query_thread(&self) {
        if let InterruptMode::Task { executor, .. } = &self.mode
            && let Some(executor) = executor.upgrade()
        {
            executor.wake_query_thread();
        }
    }

    /// Reschedules the blocked task (`Callback`).
    pub fn callback(&self) {
        match &self.mode {
            InterruptMode::Task { executor, task_id } => {
                if let Some(executor) = executor.upgrade() {
                    executor.reschedule_task(*task_id);
                }
            }
            InterruptMode::NoInterrupts => {
                debug_assert!(
                    false,
                    "Callback made on InterruptState without valid interrupt mode specified"
                );
            }
        }
    }
}

/// How long a thread that cannot park its task waits before it checks for interruption.
const WAIT_INTERVAL: Duration = Duration::from_millis(10);

/// The tasks of an operator that can only go on once others have made progress
/// (`StateWithBlockableTasks`). The task is parked, not its thread: that thread may be the
/// only one left to read the result another task's output waits for.
#[derive(Debug, Default)]
pub(crate) struct ParkedTasks {
    tasks: Mutex<Vec<InterruptState>>,
    /// Wakes threads that run the operator outside a task.
    changed: Condvar,
}

impl ParkedTasks {
    /// Parks the calling task (`BlockSource`) and returns true: the operator must return
    /// `Blocked`. Outside a task, waits on the thread for a moment and returns false.
    ///
    /// `state` is the lock under which the caller found that it has nothing to do. Progress
    /// is made under the same lock, before [`Self::unblock`], so no wake-up is lost.
    pub fn park<T>(&self, interrupt: &InterruptState, state: MutexGuard<'_, T>) -> bool {
        if interrupt.can_block() {
            self.tasks
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(interrupt.clone());
            return true;
        }
        drop(
            self.changed
                .wait_timeout(state, WAIT_INTERVAL)
                .unwrap_or_else(PoisonError::into_inner),
        );
        false
    }

    /// Lets all parked tasks and waiting threads look for work again (`UnblockTasks`), without
    /// the lock given to [`Self::park`].
    pub fn unblock(&self) {
        let tasks = std::mem::take(&mut *self.tasks.lock().unwrap_or_else(PoisonError::into_inner));
        self.changed.notify_all();
        for task in tasks {
            task.callback();
        }
    }
}

/// What a source task that finished its work does next.
#[derive(Debug)]
pub(crate) enum NextTask<T> {
    Task(T),
    /// Nothing for now, but the state has changed or may have: look again.
    Retry,
    /// Other tasks must progress first; this one is parked until then.
    Parked,
    /// Every task has been handed out.
    Finished,
}
