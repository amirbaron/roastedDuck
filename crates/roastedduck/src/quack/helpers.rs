//! The threads that wait for the network on behalf of a query, so that its tasks do not.

use std::sync::{Mutex, PoisonError};
use std::thread::JoinHandle;

use roastedduck_common::{Error, ErrorKind, Result};

/// Threads that are started when there is work for one more.
#[derive(Debug)]
pub(super) struct Helpers {
    name: &'static str,
    max: usize,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Helpers {
    pub(super) const fn new(name: &'static str, max: usize) -> Self {
        Self {
            name,
            max,
            threads: Mutex::new(Vec::new()),
        }
    }

    /// Starts another thread, unless there are enough. That the system has no more of them is
    /// an error only if there is none at all: the others do the work, only not as fast.
    pub(super) fn add(&self, work: impl FnOnce() + Send + 'static) -> Result<()> {
        let mut threads = self.threads.lock().unwrap_or_else(PoisonError::into_inner);
        if threads.len() >= self.max {
            return Ok(());
        }
        match std::thread::Builder::new().name(self.name.to_owned()).spawn(work) {
            Ok(thread) => threads.push(thread),
            Err(_) if !threads.is_empty() => {}
            Err(error) => {
                return Err(Error::new(
                    ErrorKind::Io,
                    format!("Failed to start a thread for Quack: {error}"),
                ));
            }
        }
        Ok(())
    }

    /// Waits until all of them ended, also those that one of them starts meanwhile.
    pub(super) fn join(&self) {
        loop {
            let thread = self.threads.lock().unwrap_or_else(PoisonError::into_inner).pop();
            let Some(thread) = thread else { return };
            let _ = thread.join();
        }
    }
}
