//! Whether the interpreter is exiting, and on which thread.

use std::sync::OnceLock;
use std::thread::ThreadId;

static EXIT_THREAD: OnceLock<ThreadId> = OnceLock::new();

/// Called by the client's exit hook, on the thread that runs the exit handlers and then
/// finalizes the interpreter. From then on another thread runs Python only for the work of a
/// connection that thread claimed last.
pub fn begin() {
    let _ = EXIT_THREAD.set(std::thread::current().id());
}

pub fn exiting() -> bool {
    EXIT_THREAD.get().is_some()
}

/// Whether this is the thread that ran the exit hook, once it has.
pub fn on_exit_thread() -> bool {
    EXIT_THREAD
        .get()
        .is_some_and(|thread| *thread == std::thread::current().id())
}
