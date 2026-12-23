//! What the module does when the interpreter exits, and in a forked child.

use crate::arrow::{self, source_call};
use crate::connection::DefaultConnection;
use crate::engine::{exit, result};
use crate::function::{Nothing, builtin, native_functions};
use crate::gil;
use pyo3::prelude::*;
use pyo3::types::PyCapsule;

native_functions! {
    OnExit = c"_on_exit" "()" "" => |_call| { on_exit(); Ok(Nothing) };
}

/// Runs among the handlers of `atexit`, when every thread still works. After it, only the thread that
/// exits runs Python for a query, since any other that waits for the GIL would never get it.
fn on_exit() {
    exit::begin();
    let running = result::live_results();
    gil::without(|| {
        for result in &running {
            result.end_if_running();
        }
        drop(running);
        source_call::wait_for_all();
    });
}

/// A forked child has only the thread that forked, and none of the work of the others.
extern "C" fn after_fork_in_child() {
    source_call::after_fork_in_child();
    result::after_fork_in_child();
}

pub fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = module.py();
    // SAFETY: a function of the process's lifetime.
    unsafe { libc::pthread_atfork(None, None, Some(after_fork_in_child)) };
    py.import("atexit")?
        .call_method1("register", (builtin::<OnExit>(module)?,))?;
    // The module's own references go when its dict does.
    let cleanup =
        PyCapsule::new_with_value_and_destructor(py, 0_u8, c"_clean_default_connection", |_, _| {
            // PyO3 does not know that a destructor runs attached, and would only put off the release of
            // the connection, which then never closes.
            // SAFETY: Python calls destructors with the GIL.
            unsafe {
                Python::attach_unchecked(|_| {
                    DefaultConnection::release();
                    arrow::release_package();
                });
            }
        })?;
    module.setattr("_clean_default_connection", cleanup)
}
