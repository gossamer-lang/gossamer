//! Tells `AddressSanitizer` of each switch between stacks. It keeps the
//! bounds of the running stack, and clears the records of the frames a panic
//! unwinds by them. Without the sanitizer everything here compiles to
//! nothing.
//!
//! A switch has two halves: the stack being left announces where the thread
//! goes, and the stack arrived on completes it before anything else runs.

#[cfg(asan)]
pub(crate) use announced::{Away, Bounds, Stay, Visit, bounds_of};
#[cfg(not(asan))]
pub(crate) use unannounced::{Away, Bounds, Stay, Visit, bounds_of};

#[cfg(asan)]
mod announced {
    use std::cell::Cell;
    use std::ffi::c_void;
    use std::ptr::null_mut;

    unsafe extern "C" {
        fn __sanitizer_start_switch_fiber(
            fake_stack_save: *mut *mut c_void,
            bottom: *const c_void,
            size: usize,
        );
        fn __sanitizer_finish_switch_fiber(
            fake_stack_save: *mut c_void,
            bottom_old: *mut *const c_void,
            size_old: *mut usize,
        );
    }

    /// The lowest address of a stack, and its length.
    pub(crate) type Bounds = (usize, usize);

    thread_local! {
        /// The stack this thread resumed its running goroutine from.
        static WORKER: Cell<Bounds> = const { Cell::new((0, 0)) };
        /// The sanitizer's records of locals for that stack.
        static WORKER_LOCALS: Cell<*mut c_void> = const { Cell::new(null_mut()) };
        /// Such records of a stack this thread left for good, to be freed.
        static ENDED: Cell<*mut c_void> = const { Cell::new(null_mut()) };
    }

    /// The bounds of `stack`.
    pub(crate) fn bounds_of(stack: &impl corosensei::stack::Stack) -> Bounds {
        let bottom = stack.limit().get();
        (bottom, stack.base().get() - bottom)
    }

    /// Announces the switch to the stack at `to`, and answers the records of
    /// locals of the stack being left.
    fn start(to: Bounds) -> *mut c_void {
        let mut locals = null_mut();
        // SAFETY: the caller switches to the stack at `to` right after this.
        unsafe { __sanitizer_start_switch_fiber(&raw mut locals, to.0 as *const c_void, to.1) };
        locals
    }

    /// Completes a switch on the stack arrived on, whose records of locals
    /// are `locals`, null for a new stack. Answers the bounds of the stack
    /// that was left.
    fn finish(locals: *mut c_void) -> Bounds {
        let (mut bottom, mut size) = (std::ptr::null(), 0);
        // SAFETY: the first call after a switch `start` announced, with the
        // records `start` answered when this stack was left.
        unsafe { __sanitizer_finish_switch_fiber(locals, &raw mut bottom, &raw mut size) };
        (bottom as usize, size)
    }

    /// Frees the records of a stack this thread left for good. Only the
    /// records in use can be freed, so they are put in use for a moment; no
    /// other function may run while they are.
    fn free_ended() {
        let ended = ENDED.with(|e| e.replace(null_mut()));
        if ended.is_null() {
            return;
        }
        let (mut locals, mut bottom, mut size) = (null_mut(), std::ptr::null(), 0);
        // SAFETY: the thread stays on its stack, whose bounds and records the
        // last call puts back. No live frame keeps a local in `ended`.
        unsafe {
            __sanitizer_start_switch_fiber(&raw mut locals, std::ptr::null(), 0);
            __sanitizer_finish_switch_fiber(ended, &raw mut bottom, &raw mut size);
            __sanitizer_start_switch_fiber(null_mut(), bottom, size);
            __sanitizer_finish_switch_fiber(locals, null_mut(), null_mut());
        }
    }

    /// Held by code whose stack is left until the thread comes back to it, on
    /// an unwind too.
    pub(crate) struct Away {
        locals: *mut c_void,
        kind: Kind,
    }

    enum Kind {
        /// Off to a stack made for one call.
        Call,
        /// A goroutine off to its worker's stack.
        ToWorker,
        /// A worker off to a goroutine, with the worker state it replaced.
        ToGoroutine(Bounds, *mut c_void),
    }

    impl Away {
        /// Off to the stack at `to`, for one call.
        pub(crate) fn on_call(to: Bounds) -> Self {
            Self {
                locals: start(to),
                kind: Kind::Call,
            }
        }

        /// The running goroutine off to the stack of its worker.
        pub(crate) fn to_worker() -> Self {
            Self {
                locals: start(WORKER.with(Cell::get)),
                kind: Kind::ToWorker,
            }
        }

        /// The worker off to a goroutine whose stack is at `to`.
        pub(crate) fn to_goroutine(to: Bounds) -> Self {
            let outer = (WORKER.with(Cell::get), WORKER_LOCALS.with(Cell::get));
            let locals = start(to);
            WORKER_LOCALS.with(|l| l.set(locals));
            Self {
                locals,
                kind: Kind::ToGoroutine(outer.0, outer.1),
            }
        }

        /// Back on the worker: the bounds of the stack the goroutine is on.
        pub(crate) fn back(self) -> Bounds {
            let this = std::mem::ManuallyDrop::new(self);
            this.complete()
        }

        fn complete(&self) -> Bounds {
            let left = match self.kind {
                Kind::Call => finish(self.locals),
                Kind::ToWorker => {
                    let worker = finish(self.locals);
                    WORKER.with(|w| w.set(worker));
                    worker
                }
                Kind::ToGoroutine(worker, locals) => {
                    let left = finish(WORKER_LOCALS.with(Cell::get));
                    WORKER.with(|w| w.set(worker));
                    WORKER_LOCALS.with(|l| l.set(locals));
                    left
                }
            };
            free_ended();
            left
        }
    }

    impl Drop for Away {
        fn drop(&mut self) {
            self.complete();
        }
    }

    /// Held first thing on a new stack, until it is left for good.
    pub(crate) struct Stay {
        /// Where a stack made for one call returns to; a goroutine ends on
        /// whichever worker runs it then.
        caller: Option<Bounds>,
    }

    impl Stay {
        /// On a stack made for one call.
        pub(crate) fn for_call() -> Self {
            Self {
                caller: Some(finish(null_mut())),
            }
        }

        /// On a goroutine's own stack.
        pub(crate) fn for_goroutine() -> Self {
            WORKER.with(|w| w.set(finish(null_mut())));
            Self { caller: None }
        }
    }

    impl Drop for Stay {
        fn drop(&mut self) {
            let locals = start(self.caller.unwrap_or_else(|| WORKER.with(Cell::get)));
            ENDED.with(|e| e.set(locals));
        }
    }

    /// Held by a goroutine's work on its worker's stack.
    pub(crate) struct Visit {
        goroutine: Bounds,
    }

    impl Visit {
        pub(crate) fn new() -> Self {
            Self {
                goroutine: finish(WORKER_LOCALS.with(Cell::get)),
            }
        }
    }

    impl Drop for Visit {
        fn drop(&mut self) {
            let locals = start(self.goroutine);
            WORKER_LOCALS.with(|l| l.set(locals));
        }
    }
}

#[cfg(not(asan))]
mod unannounced {
    /// Nothing reads a stack's bounds.
    #[derive(Clone, Copy)]
    pub(crate) struct Bounds;
    pub(crate) struct Away;
    pub(crate) struct Stay;
    pub(crate) struct Visit;

    pub(crate) fn bounds_of(_stack: &impl corosensei::stack::Stack) -> Bounds {
        Bounds
    }

    impl Away {
        pub(crate) fn on_call(_to: Bounds) -> Self {
            Self
        }

        pub(crate) fn to_worker() -> Self {
            Self
        }

        pub(crate) fn to_goroutine(_to: Bounds) -> Self {
            Self
        }

        pub(crate) fn back(self) -> Bounds {
            Bounds
        }
    }

    impl Stay {
        pub(crate) fn for_call() -> Self {
            Self
        }

        pub(crate) fn for_goroutine() -> Self {
            Self
        }
    }

    impl Visit {
        pub(crate) fn new() -> Self {
            Self
        }
    }
}
