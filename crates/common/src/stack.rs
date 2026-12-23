//! Running deep recursion on a stack that fits it.
//!
//! roastedDuck, like DuckDB, transforms, binds, plans, optimizes, executes, serializes and
//! drops a statement by recursing along its tree, so the stack a statement needs grows with
//! its nesting (`max_expression_depth` bounds it at 1,000 expression and binder levels; a
//! UNION chain is not bounded at all). The thread a client calls in may have a small stack:
//! Rust's default of 2 MiB for spawned threads, tokio's, 512 KiB. Two mechanisms keep deep
//! work off the end of the stack:
//!
//! - Work whose depth is known up front declares the stack it needs. The parser measures
//!   every statement's tree, and a bound plan is measured before it is optimized and run.
//!   [`with_stack`] runs such work on the caller's thread when that much stack is left
//!   there, and otherwise on a thread of its own with a stack of that size; [`grow_to`]
//!   continues it on a new segment of the caller's stack instead.
//! - Work whose depth only shows while it runs grows the stack at its recursion points:
//!   binding expands views, table macros, CTEs, joins and set operations that the parser
//!   cannot see. [`grow`] continues the work on a new stack segment when the one in use runs
//!   low, as `stacker::maybe_grow` does for rustc.
//!
//! Stack segments and thread stacks are reserved, not committed, so a generous size costs
//! address space only. A thread keeps the last segment it ran work on for its next work, so
//! work that needs a segment again and again (each chunk a client fetches from a deep
//! statement, each task step it drives) maps one once instead of every time. `stacker` maps
//! a new segment for every `grow` and keeps the stack limit of the segment in use private,
//! so the segments are mapped here and switched to with `psm::on_stack` (the primitive
//! `stacker` itself uses), and this module keeps the limit of the stack in use; `stacker`
//! only tells the limit of a thread's own stack.

use crate::{Error, Result};

/// Stack the caller's thread keeps beyond what the work declares.
const RED_ZONE: usize = 64 * 1024;
/// The stack trusted to be left where the platform does not tell how much is.
const UNKNOWN_STACK: usize = 256 * 1024;
/// The smallest and largest stacks of a thread or segment for deep work.
const MIN_THREAD_STACK: usize = 64 * 1024 * 1024;
const MAX_THREAD_STACK: usize = 1024 * 1024 * 1024;
/// The stack a recursion point of [`grow`] keeps: below it, the work continues on a new
/// segment. It covers the work between two recursion points, which is one level of
/// binding: a query node, a table reference or an expression, and what binding one of
/// them does without recursing (a table function's bind, a function's overload
/// resolution). It is the budget a statement's measure gives work that does not nest
/// (`StatementDepth`'s base), with the red zone.
const GROW_RED_ZONE: usize = 256 * 1024 + RED_ZONE;
/// The size of a segment [`grow`] adds.
const GROW_SEGMENT: usize = MIN_THREAD_STACK;
/// The stack of the threads that run any query's tasks (the scheduler's workers): what a
/// thread or segment gets for deep work. Reserved, it costs address space only; a task of
/// a deeper plan still grows its stack ([`grow_to`]).
pub const WORKER_STACK: usize = MIN_THREAD_STACK;

/// The bytes of stack left below the caller's frame, if the platform tells.
#[inline]
pub fn remaining() -> Option<usize> {
    segment::remaining()
}

/// Whether work that needs at most `needed` bytes of stack fits on the current thread.
pub fn fits(needed: usize) -> bool {
    needed.saturating_add(RED_ZONE) <= remaining().unwrap_or(UNKNOWN_STACK)
}

/// The stack of a thread or segment for work that needs `needed` bytes.
fn stack_for(needed: usize) -> usize {
    needed
        .saturating_add(RED_ZONE)
        .clamp(MIN_THREAD_STACK, MAX_THREAD_STACK)
}

/// Runs `work`, which needs at most `needed` bytes of stack, on the current thread when that
/// much is left there ([`fits`]), and otherwise on a thread named `name` whose stack fits it.
/// A panic of the thread resumes on the caller.
pub fn with_stack<T: Send>(needed: usize, name: &str, work: impl FnOnce() -> Result<T> + Send) -> Result<T> {
    if fits(needed) {
        return work();
    }
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name(name.to_owned())
            .stack_size(stack_for(needed))
            .spawn_scoped(scope, work)
            .map_err(|error| Error::internal(format!("Failed to start the {name} thread: {error}")))?
            .join()
            .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
    })
}

/// Runs `work`, which needs at most `needed` bytes of stack, where the current stack
/// continues when that much is left there ([`fits`]), and otherwise on a new segment of the
/// current thread's stack that fits it. Unlike [`with_stack`], the work stays on the
/// caller's thread, with its thread-local state.
pub fn grow_to<R>(needed: usize, work: impl FnOnce() -> R) -> R {
    if fits(needed) {
        return work();
    }
    segment::run_on(stack_for(needed), work)
}

/// Runs `work`, one level of a recursion whose depth only shows while it runs, on the
/// current stack while it has enough left for the level, and otherwise on a new segment of
/// the current thread's stack. A recursion that calls this at every level never runs off
/// the stack, however deep it goes; while the stack lasts, the check costs a comparison.
#[inline]
pub fn grow<R>(work: impl FnOnce() -> R) -> R {
    if remaining().is_some_and(|left| left >= GROW_RED_ZONE) {
        work()
    } else {
        segment::run_on(GROW_SEGMENT, work)
    }
}

/// How many levels of a recursion run between two checks of the stack in [`grow_every`].
pub const GROW_INTERVAL: usize = 16;

/// The most stack one level of a recursion that uses [`grow_every`] may take: the
/// [`GROW_INTERVAL`] levels between two checks fit in what a check keeps, and leave
/// [`RED_ZONE`] for the next check and what the last level calls.
pub const GROW_EVERY_LEVEL: usize = (GROW_RED_ZONE - RED_ZONE) / GROW_INTERVAL;

/// [`grow`] for a recursion of many small levels (each takes at most [`GROW_EVERY_LEVEL`]
/// bytes of stack), such as the walks of a JSON value, which run once per value of every
/// row: only the levels at a `depth` that is a multiple of [`GROW_INTERVAL`] check the
/// stack, so a shallow value pays one check, at its root.
#[inline]
pub fn grow_every<R>(depth: usize, work: impl FnOnce() -> R) -> R {
    if depth.is_multiple_of(GROW_INTERVAL) {
        grow(work)
    } else {
        work()
    }
}

#[cfg(unix)]
psm::psm_stack_manipulation! {
    yes {
        /// Stack segments that a thread keeps for its next work.
        ///
        /// `stacker` maps a new segment for every `grow` and unmaps it after, and the stack
        /// limit it reads is private to it: a segment of our own would leave its
        /// `remaining_stack` measuring from the thread's stack. So the segments are mapped
        /// here, switched to with `psm::on_stack` (stacker's own primitive), and the limit of
        /// the stack in use is kept here; `stacker` only tells the limit of a thread's own
        /// stack.
        mod segment {
            use std::cell::Cell;

            /// A stack segment as `stacker` maps one: `size` bytes, reserved and committed as
            /// used, between two guard pages.
            pub(super) struct Segment {
                mapping: *mut libc::c_void,
                length: usize,
                page: usize,
            }

            impl Segment {
                fn new(size: usize) -> Self {
                    // SAFETY: `sysconf` has no preconditions.
                    let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
                        .unwrap_or(16 * 1024);
                    let length = (size.div_ceil(page).max(1) + 2) * page;
                    // SAFETY: an anonymous private mapping of `length` bytes; the pages
                    // between the first and the last are then made usable.
                    unsafe {
                        let mapping = libc::mmap(
                            std::ptr::null_mut(),
                            length,
                            libc::PROT_NONE,
                            libc::MAP_PRIVATE | libc::MAP_ANON,
                            -1,
                            0,
                        );
                        assert_ne!(
                            mapping,
                            libc::MAP_FAILED,
                            "mmap failed to allocate stack: {}",
                            std::io::Error::last_os_error()
                        );
                        let usable = mapping.cast::<u8>().add(page).cast();
                        let result =
                            libc::mprotect(usable, length - 2 * page, libc::PROT_READ | libc::PROT_WRITE);
                        let failure = (result == -1).then(std::io::Error::last_os_error);
                        if failure.is_some() {
                            libc::munmap(mapping, length);
                        }
                        assert!(failure.is_none(), "mprotect failed: {failure:?}");
                        Self { mapping, length, page }
                    }
                }

                /// The lowest usable address.
                fn base(&self) -> *mut u8 {
                    // SAFETY: the first page is part of the mapping.
                    unsafe { self.mapping.cast::<u8>().add(self.page) }
                }

                fn size(&self) -> usize {
                    self.length - 2 * self.page
                }
            }

            impl Drop for Segment {
                fn drop(&mut self) {
                    // SAFETY: the mapping is ours, and no work runs on it any more.
                    unsafe {
                        libc::munmap(self.mapping, self.length);
                    }
                }
            }

            thread_local! {
                /// The lowest usable address of the stack the thread runs on: of the
                /// segment it runs on, or of its own stack (`stacker`'s guess, read once);
                /// 0 before that is known.
                static LIMIT: Cell<usize> = const { Cell::new(0) };
                /// The segment the thread ran work on last, mapped for the next.
                static SPARE: Cell<Option<Segment>> = const { Cell::new(None) };
            }

            /// The bytes of stack left below the caller's frame, if the platform tells.
            #[inline]
            pub(super) fn remaining() -> Option<usize> {
                let pointer = psm::stack_pointer() as usize;
                let mut limit = LIMIT.get();
                if limit == 0 {
                    limit = pointer.checked_sub(stacker::remaining_stack()?)?;
                    LIMIT.set(limit);
                }
                Some(pointer.saturating_sub(limit))
            }

            /// Runs `work` on a segment of at least `size` bytes: the one the thread kept if
            /// it is large enough, else a new one, which the thread keeps afterwards.
            ///
            /// Work that runs while the thread exits, after the kept segment's thread-local
            /// is destroyed (a destructor of another thread-local), gets a segment of its
            /// own, unmapped when the work returns: `SPARE` cannot be read or set any more.
            pub(super) fn run_on<R>(size: usize, work: impl FnOnce() -> R) -> R {
                // The limit of the stack this runs on must be known before it switches.
                let _ = remaining();
                let spare = SPARE.try_with(Cell::take).ok().flatten();
                let segment = match spare {
                    Some(spare) if spare.size() >= size => spare,
                    _ => Segment::new(size),
                };
                let previous = LIMIT.replace(segment.base() as usize);
                // SAFETY: the segment is mapped, usable from `base` for `size` bytes, and
                // used by nothing else until the work returns; the work does not unwind
                // across the switch (`catch_unwind`).
                let outcome = unsafe {
                    psm::on_stack(segment.base(), segment.size(), move || {
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
                    })
                };
                LIMIT.set(previous);
                // A segment the work kept (it needed one more) gives way to the larger one.
                // Once `SPARE` is destroyed, the closure, and the segment with it, is dropped
                // instead.
                let _ = SPARE.try_with(move |spare| {
                    let keep = match spare.take() {
                        Some(other) if other.size() > segment.size() => other,
                        _ => segment,
                    };
                    spare.set(Some(keep));
                });
                outcome.unwrap_or_else(|payload| std::panic::resume_unwind(payload))
            }

            #[cfg(test)]
            mod tests {
                use super::*;
                use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

                /// Work that needs a segment while the thread exits, after the kept segment's
                /// thread-local is destroyed, runs on a segment of its own (re-review 4,
                /// backlog 6: reading the destroyed thread-local panicked, and a panic in a
                /// thread-local's destructor aborts the process).
                #[test]
                fn a_destructor_run_after_the_kept_segment_is_gone_gets_a_segment() {
                    const SIZE: usize = 8 * 1024 * 1024;
                    static SPARE_GONE: AtomicBool = AtomicBool::new(false);
                    static LEFT: AtomicUsize = AtomicUsize::new(0);
                    struct GrowsOnDrop;
                    impl Drop for GrowsOnDrop {
                        fn drop(&mut self) {
                            SPARE_GONE.store(SPARE.try_with(|_| ()).is_err(), Ordering::SeqCst);
                            let left = run_on(SIZE, || remaining().unwrap_or(0));
                            LEFT.store(left, Ordering::SeqCst);
                        }
                    }
                    thread_local! {
                        static GUARD: GrowsOnDrop = const { GrowsOnDrop };
                    }
                    std::thread::Builder::new()
                        .stack_size(256 * 1024)
                        .spawn(|| {
                            // Thread-locals are destroyed in the reverse order of their first
                            // use: `GUARD` after `SPARE`.
                            GUARD.with(|_| {});
                            run_on(SIZE, || {});
                            assert!(SPARE.with(|spare| {
                                let kept = spare.take();
                                let some = kept.is_some();
                                spare.set(kept);
                                some
                            }));
                        })
                        .unwrap()
                        .join()
                        .unwrap();
                    assert!(SPARE_GONE.load(Ordering::SeqCst), "the kept segment outlived the guard");
                    let left = LEFT.load(Ordering::SeqCst);
                    assert!(left > SIZE - 64 * 1024 && left <= SIZE, "{left}");
                }
            }
        }
    }
    no {
        /// Without `psm::on_stack`, `stacker` maps a segment per use.
        mod segment {
            #[inline]
            pub(super) fn remaining() -> Option<usize> {
                stacker::remaining_stack()
            }

            pub(super) fn run_on<R>(size: usize, work: impl FnOnce() -> R) -> R {
                stacker::grow(size, work)
            }
        }
    }
}

/// Without `psm::on_stack` on this platform's `mmap`, `stacker` maps a segment per use.
#[cfg(not(unix))]
mod segment {
    #[inline]
    pub(super) fn remaining() -> Option<usize> {
        stacker::remaining_stack()
    }

    pub(super) fn run_on<R>(size: usize, work: impl FnOnce() -> R) -> R {
        stacker::grow(size, work)
    }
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

    /// 20,000 levels of 4 KiB (80 MiB) on a 256 KiB thread: each level grows the stack when
    /// it runs low, on the same thread.
    #[test]
    fn a_recursion_that_grows_at_every_level_never_runs_off_the_stack() {
        #[inline(never)]
        fn recurse(levels: usize, thread: std::thread::ThreadId) -> usize {
            grow(|| {
                let padding = [1u8; 4096];
                std::hint::black_box(&padding);
                assert_eq!(std::thread::current().id(), thread);
                if levels == 0 {
                    0
                } else {
                    1 + recurse(levels - 1, thread)
                }
            })
        }
        let depth = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(|| recurse(20_000, std::thread::current().id()))
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(depth, 20_000);
    }

    /// The same with a check every [`GROW_INTERVAL`] levels, of levels as large as they may be.
    #[test]
    fn a_recursion_that_grows_every_few_levels_never_runs_off_the_stack() {
        #[inline(never)]
        #[allow(clippy::large_stack_arrays, reason = "a level as large as grow_every allows")]
        fn recurse(depth: usize, levels: usize) -> usize {
            grow_every(depth, || {
                let padding = [1u8; GROW_EVERY_LEVEL - 1024];
                std::hint::black_box(&padding);
                if depth == levels {
                    0
                } else {
                    1 + recurse(depth + 1, levels)
                }
            })
        }
        let depth = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(|| recurse(0, 10_000))
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(depth, 10_000);
    }

    /// Work of a known size that does not fit continues on a segment of the same thread,
    /// where the stack left is that of the segment; work that fits stays where it is.
    #[test]
    fn work_of_a_known_size_gets_a_segment_that_fits_it() {
        let (inline, segment) = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(|| {
                let here = remaining();
                let inline = grow_to(16 * 1024, remaining);
                let segment = grow_to(8 * 1024 * 1024, || {
                    #[inline(never)]
                    fn recurse(levels: usize) -> usize {
                        let padding = [1u8; 1024];
                        std::hint::black_box(&padding);
                        if levels == 0 { 0 } else { 1 + recurse(levels - 1) }
                    }
                    (recurse(4000), remaining())
                });
                (here.zip(inline), segment)
            })
            .unwrap()
            .join()
            .unwrap();
        if let Some((here, inline)) = inline {
            assert!(inline <= here && here - inline < 16 * 1024, "{here} {inline}");
        }
        assert_eq!(segment.0, 4000);
        assert!(
            segment.1.is_some_and(|left| left > 8 * 1024 * 1024),
            "{:?}",
            segment.1
        );
    }

    #[test]
    #[should_panic(expected = "deep panic on a segment")]
    fn a_panic_on_a_segment_reaches_the_caller() {
        grow_to(usize::MAX / 2, || panic!("deep panic on a segment"));
    }

    /// Work that needs a segment again and again runs on the same one, a nested one is
    /// mapped when that is in use, and the stack left is the thread's again after each, also
    /// after a panic.
    #[test]
    fn segments_are_reused_and_the_stack_left_is_restored() {
        let address = || {
            let local = 0u8;
            std::ptr::from_ref(std::hint::black_box(&local)).addr()
        };
        std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || {
                let Some(here) = remaining() else {
                    return;
                };
                let need = 8 * 1024 * 1024;
                // Frames of the same segment lie within a few bytes of each other; two
                // segments are mappings of 64 MiB or more.
                let same = |a: usize, b: usize| a.abs_diff(b) < 1024 * 1024;
                let first = grow_to(need, address);
                let second = grow_to(need, address);
                assert!(same(first, second), "the kept segment is used again");
                assert!(!same(first, address()), "work that needs it runs on a segment");
                let (outer, inner, left_inside) = grow_to(need, || {
                    let outer = address();
                    let inner = grow_to(2 * need + 64 * 1024 * 1024, address);
                    (outer, inner, remaining())
                });
                assert!(same(outer, first));
                assert!(!same(inner, outer), "a nested segment is another one");
                assert!(left_inside.is_some_and(|left| left > need), "{left_inside:?}");
                let caught = std::panic::catch_unwind(|| grow_to(need, || panic!("on a segment")));
                assert!(caught.is_err());
                let after = remaining().unwrap();
                assert!(after <= here && here - after < 16 * 1024, "{here} {after}");
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
