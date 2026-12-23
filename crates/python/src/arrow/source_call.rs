//! Calls into the producers of Arrow data, which can run Python, and the interpreter's exit.
//!
//! The exit hook waits for the calls let in. From then on only a scan that an exit handler started
//! after it calls its source: a thread that waits for the GIL while the interpreter finalizes never
//! gets it, and the thread that finalizes may be waiting for that scan.

use crate::engine::exit;
use pyo3::prelude::*;
use roastedduck_arrow::ffi::{ArrowArray, ArrowSchema};
use std::cell::Cell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// The calls among them made on this thread, the only ones a forked child still has.
    static ON_THIS_THREAD: Cell<usize> = const { Cell::new(0) };
}

/// One call into a source, while it exists.
pub struct SourceCall(());

impl SourceCall {
    /// `None` once the interpreter exits, unless the scan was started by an exit handler.
    pub fn begin(started_during_exit: bool) -> Option<Self> {
        // Counted before the check, so that the exit hook sees either the call or its refusal.
        IN_FLIGHT.fetch_add(1, Ordering::SeqCst);
        if exit::exiting() && !started_during_exit {
            IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        ON_THIS_THREAD.set(ON_THIS_THREAD.get() + 1);
        Some(Self(()))
    }
}

impl Drop for SourceCall {
    fn drop(&mut self) {
        ON_THIS_THREAD.set(ON_THIS_THREAD.get() - 1);
        IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Waits, without the GIL, until no call is in flight. Not bounded: a call may need the GIL again
/// before it returns, so a slow source delays the exit instead of hanging it.
pub fn wait_for_all() {
    while IN_FLIGHT.load(Ordering::SeqCst) > 0 {
        std::thread::sleep(Duration::from_millis(1));
    }
}

pub fn after_fork_in_child() {
    IN_FLIGHT.store(ON_THIS_THREAD.get(), Ordering::SeqCst);
}

/// How what a source gave is released, on whatever thread its last user is.
#[derive(Clone, Copy, Debug)]
pub struct ReleaseRoute {
    /// Whether the source asked for the GIL around its callbacks.
    pub under_gil: bool,
    pub started_during_exit: bool,
}

impl ReleaseRoute {
    /// Runs a release callback, or skips it when the interpreter is past running it: even pyarrow's
    /// own can enter Python.
    pub fn run(self, release: impl FnOnce()) {
        let Some(_call) = SourceCall::begin(self.started_during_exit) else {
            return;
        };
        if self.under_gil {
            Python::try_attach(|_| release());
        } else {
            release();
        }
    }
}

/// An Arrow struct with a release callback of its own that no other callback depends on.
pub trait Routed: Sized {
    fn release_slot(&mut self) -> &mut Option<unsafe extern "C" fn(*mut Self)>;
    fn data_slot(&mut self) -> &mut *mut c_void;
}

impl Routed for ArrowArray {
    fn release_slot(&mut self) -> &mut Option<unsafe extern "C" fn(*mut Self)> {
        &mut self.release
    }
    fn data_slot(&mut self) -> &mut *mut c_void {
        &mut self.private_data
    }
}

impl Routed for ArrowSchema {
    fn release_slot(&mut self) -> &mut Option<unsafe extern "C" fn(*mut Self)> {
        &mut self.release
    }
    fn data_slot(&mut self) -> &mut *mut c_void {
        &mut self.private_data
    }
}

struct Original<T> {
    release: unsafe extern "C" fn(*mut T),
    data: *mut c_void,
    route: ReleaseRoute,
}

/// Makes the release of `value`, wherever it happens, go by `route`.
pub fn route_release<T: Routed>(value: &mut T, route: ReleaseRoute) {
    let Some(release) = value.release_slot().take() else {
        return;
    };
    let original = Box::new(Original {
        release,
        data: *value.data_slot(),
        route,
    });
    *value.data_slot() = Box::into_raw(original).cast();
    *value.release_slot() = Some(release_routed::<T>);
}

unsafe extern "C" fn release_routed<T: Routed>(value: *mut T) {
    // SAFETY: the consumer releases a value `route_release` changed, once.
    let value = unsafe { &mut *value };
    // SAFETY: made by `route_release`, and used once.
    let original = unsafe { Box::from_raw((*value.data_slot()).cast::<Original<T>>()) };
    *value.data_slot() = original.data;
    *value.release_slot() = Some(original.release);
    // SAFETY: the value is as its producer made it.
    original.route.run(|| unsafe { (original.release)(value) });
    *value.release_slot() = None;
}
