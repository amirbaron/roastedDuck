//! Running deep recursion on a stack that fits it.
//!
//! roastedDuck, like DuckDB, transforms, binds, plans, optimizes, executes, serializes and
//! drops a statement by recursing along its tree, so the stack a statement needs grows with
//! its nesting (`max_expression_depth` bounds it at 1,000 expression levels; a UNION chain is
//! not bounded at all). The thread a client calls in may have a small stack: Rust's default
//! of 2 MiB for spawned threads, tokio's, 512 KiB. Work whose depth is known up front (the
//! parser measures every statement's tree) declares the stack it needs; [`with_stack`] runs
//! it on the caller's thread when that much stack is left there, and otherwise on a thread
//! of its own with a stack of that size.

use crate::{Error, Result};

/// Stack the caller's thread keeps beyond what the work declares.
const RED_ZONE: usize = 64 * 1024;
/// The stack trusted to be left where the platform does not tell how much is.
const UNKNOWN_STACK: usize = 256 * 1024;
/// The smallest and largest stacks of a thread for deep work. Thread stacks are reserved,
/// not committed, so a generous size costs address space only.
const MIN_THREAD_STACK: usize = 64 * 1024 * 1024;
const MAX_THREAD_STACK: usize = 1024 * 1024 * 1024;

/// The lowest address of the current thread's stack, if the platform tells.
#[cfg(target_os = "macos")]
fn stack_limit() -> Option<usize> {
    // SAFETY: both functions only read the calling thread's attributes.
    let (top, size) = unsafe {
        let thread = libc::pthread_self();
        (
            libc::pthread_get_stackaddr_np(thread) as usize,
            libc::pthread_get_stacksize_np(thread),
        )
    };
    top.checked_sub(size)
}

/// The lowest address of the current thread's stack, if the platform tells.
#[cfg(target_os = "linux")]
fn stack_limit() -> Option<usize> {
    // SAFETY: `attributes` is initialized by `pthread_getattr_np` before it is read and
    // destroyed once.
    unsafe {
        let mut attributes = std::mem::MaybeUninit::<libc::pthread_attr_t>::uninit();
        if libc::pthread_getattr_np(libc::pthread_self(), attributes.as_mut_ptr()) != 0 {
            return None;
        }
        let mut address = std::ptr::null_mut();
        let mut size = 0;
        let result = libc::pthread_attr_getstack(attributes.as_ptr(), &mut address, &mut size);
        libc::pthread_attr_destroy(attributes.as_mut_ptr());
        (result == 0).then_some(address as usize)
    }
}

/// The lowest address of the current thread's stack, if the platform tells.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn stack_limit() -> Option<usize> {
    None
}

thread_local! {
    /// [`stack_limit`] of this thread, looked up once.
    static STACK_LIMIT: Option<usize> = stack_limit();
}

/// The bytes of stack left below the caller's frame, if the platform tells.
#[inline(never)]
pub fn remaining() -> Option<usize> {
    let marker = 0u8;
    let here = std::ptr::addr_of!(marker) as usize;
    STACK_LIMIT.with(|limit| limit.map(|limit| here.saturating_sub(limit)))
}

/// Whether work that needs at most `needed` bytes of stack fits on the current thread.
pub fn fits(needed: usize) -> bool {
    needed.saturating_add(RED_ZONE) <= remaining().unwrap_or(UNKNOWN_STACK)
}

/// Runs `work`, which needs at most `needed` bytes of stack, on the current thread when that
/// much is left there ([`fits`]), and otherwise on a thread named `name` whose stack fits it.
/// A panic of the thread resumes on the caller.
pub fn with_stack<T: Send>(needed: usize, name: &str, work: impl FnOnce() -> Result<T> + Send) -> Result<T> {
    if fits(needed) {
        return work();
    }
    let size = needed
        .saturating_add(RED_ZONE)
        .clamp(MIN_THREAD_STACK, MAX_THREAD_STACK);
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name(name.to_owned())
            .stack_size(size)
            .spawn_scoped(scope, work)
            .map_err(|error| Error::internal(format!("Failed to start the {name} thread: {error}")))?
            .join()
            .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stack_left_shrinks_with_depth() {
        #[inline(never)]
        fn deeper(levels: usize) -> usize {
            let padding = [0u8; 256];
            std::hint::black_box(&padding);
            if levels == 0 {
                remaining().unwrap_or(0)
            } else {
                deeper(levels - 1)
            }
        }
        let Some(here) = remaining() else {
            return;
        };
        let below = deeper(100);
        assert!(below < here && here - below >= 100 * 256, "{here} {below}");
    }

    #[test]
    fn work_that_does_not_fit_gets_a_thread_of_its_own() {
        let caller = std::thread::current().id();
        // A thread with 256 KiB cannot hold 1 MiB of work; the work runs elsewhere, and
        // recursing 1 MiB deep there is fine.
        let worker = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || {
                with_stack(1024 * 1024, "deep-work", || {
                    #[inline(never)]
                    fn recurse(levels: usize) -> usize {
                        let padding = [1u8; 1024];
                        std::hint::black_box(&padding);
                        if levels == 0 { 0 } else { 1 + recurse(levels - 1) }
                    }
                    Ok((std::thread::current().name().map(str::to_owned), recurse(900)))
                })
            })
            .unwrap()
            .join()
            .unwrap()
            .unwrap();
        assert_eq!(worker, (Some("deep-work".to_owned()), 900));
        // Work that fits stays on the caller's thread.
        let inline = with_stack(1024, "small-work", || Ok(std::thread::current().id())).unwrap();
        assert_eq!(inline, caller);
    }

    #[test]
    #[should_panic(expected = "deep panic")]
    fn a_panic_on_the_thread_reaches_the_caller() {
        let _ = with_stack(usize::MAX / 2, "panicking-work", || -> Result<()> {
            panic!("deep panic")
        });
    }
}
