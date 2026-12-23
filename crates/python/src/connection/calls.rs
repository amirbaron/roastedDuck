//! The lock that serializes the calls of one connection.

use pyo3::Python;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::ThreadId;

/// Reentrant: `register()` of a connection runs `execute()` of it, for example.
#[derive(Default)]
pub struct CallLock {
    /// The thread that holds it, and how often.
    holder: Mutex<Option<(ThreadId, usize)>>,
    released: Condvar,
}

pub struct CallGuard<'a>(&'a CallLock);

impl CallLock {
    fn holder(&self) -> MutexGuard<'_, Option<(ThreadId, usize)>> {
        self.holder.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn try_lock(holder: &mut Option<(ThreadId, usize)>) -> bool {
        let thread = std::thread::current().id();
        match holder {
            Some((owner, count)) if *owner == thread => *count += 1,
            Some(_) => return false,
            None => *holder = Some((thread, 1)),
        }
        true
    }

    /// Waits without the GIL: the holder needs it to finish its call.
    pub fn lock(&self, py: Python<'_>) -> CallGuard<'_> {
        if !Self::try_lock(&mut self.holder()) {
            py.detach(|| {
                let mut holder = self.holder();
                while !Self::try_lock(&mut holder) {
                    holder = self.released.wait(holder).unwrap_or_else(PoisonError::into_inner);
                }
            });
        }
        CallGuard(self)
    }
}

impl Drop for CallGuard<'_> {
    fn drop(&mut self) {
        let mut holder = self.0.holder();
        match &mut *holder {
            Some((_, count)) if *count > 1 => *count -= 1,
            _ => {
                *holder = None;
                self.0.released.notify_one();
            }
        }
    }
}
