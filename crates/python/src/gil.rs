//! Entering and leaving Python from the threads of a query, also while the interpreter exits.

use crate::engine::connection::{CallbackScope, ConnectionState};
use crate::engine::exit;
use crate::error::Result;
use pyo3::ffi;
use pyo3::prelude::*;
use roastedduck_common::Error;

/// Whether a query's work may run Python code now, and whether it is let in only because its
/// connection was claimed after the exit hook ran.
fn admit(state: Option<&ConnectionState>, opened_during_exit: bool) -> Result<bool, Error> {
    // CPython clears this right after it marks the interpreter as finalizing.
    // SAFETY: always safe to call.
    let finalizing = unsafe { ffi::Py_IsInitialized() } == 0;
    if !exit::exiting() {
        // Without the exit hook no thread is known to be the finalizing one, so none is let in.
        return if finalizing {
            Err(shutting_down())
        } else {
            Ok(false)
        };
    }
    // The thread that ran the exit hook runs the later exit handlers and then finalizes, and
    // CPython still lets it in; what it opens while finalizing must not let other threads in.
    if exit::on_exit_thread() {
        return Ok(!finalizing);
    }
    if finalizing || !(opened_during_exit || state.is_some_and(ConnectionState::admitted_during_exit)) {
        return Err(shutting_down());
    }
    Ok(true)
}

fn shutting_down() -> Error {
    Error::invalid_input("this query cannot run Python code: the Python interpreter is shutting down")
}

/// Runs Python code for the work of a query, or fails before entering Python when the
/// interpreter can no longer take this thread, which would then hang or crash the process.
/// A failure inside becomes the error of the query. The code must not use the connection of `state`.
pub fn enter<T>(
    state: Option<&ConnectionState>,
    work: impl for<'py> FnOnce(Python<'py>) -> Result<T>,
) -> Result<T, Error> {
    enter_continuing(state, false, |py, _| work(py))
}

/// As [`enter`], for work that continues on something opened by work let in after the exit hook
/// (`opened_during_exit`). The code is told whether it was let in that way itself.
pub fn enter_continuing<T>(
    state: Option<&ConnectionState>,
    opened_during_exit: bool,
    work: impl for<'py> FnOnce(Python<'py>, bool) -> Result<T>,
) -> Result<T, Error> {
    let admitted_during_exit = admit(state, opened_during_exit)?;
    // SAFETY: the interpreter is initialized, or finalizing on this thread, which it still lets in.
    unsafe {
        Python::attach_unchecked(|py| {
            // Also while the failure becomes text: what its traceback holds goes then.
            let _scope = state.map(CallbackScope::new);
            work(py, admitted_during_exit).map_err(|failure| failure.into_engine(py))
        })
    }
}

/// Runs work that waits on the engine without the GIL, whether or not this thread holds it: the
/// callbacks of a stream arrive either way, and the work may wait for tasks that need the GIL.
pub fn without<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    if is_held() {
        // SAFETY: just checked.
        unsafe { Python::assume_attached() }.detach(work)
    } else {
        work()
    }
}

/// Whether this thread holds the GIL.
#[cfg(Py_3_12)]
fn is_held() -> bool {
    // The stable ABI cannot ask, but swapping the thread's state out and back in tells.
    // SAFETY: from 3.12 on, a thread without a state gets null and nothing changes.
    unsafe {
        let state = ffi::PyThreadState_Swap(std::ptr::null_mut());
        if state.is_null() {
            return false;
        }
        ffi::PyThreadState_Swap(state);
    }
    true
}

#[cfg(not(Py_3_12))]
fn is_held() -> bool {
    // Before 3.12 the current thread state is process wide, so it must also be this thread's own.
    // SAFETY: both only read.
    unsafe {
        let current = ffi::compat::PyThreadState_GetUnchecked();
        !current.is_null() && current == ffi::PyGILState_GetThisThreadState()
    }
}
