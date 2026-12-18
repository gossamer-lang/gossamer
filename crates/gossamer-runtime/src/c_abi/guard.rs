//! Runtime support for `runtime::Guard`: a value that runs a closure once,
//! when the last reference to it goes.
//!
//! The handle is a counted node of the finalized kind, so the release that
//! takes its strong count to zero runs [`GosGuard`]'s `Drop`, which queues
//! the closure on the releasing goroutine. The queue runs at the cleanup
//! points the compiler places (the end of a statement that released a guard,
//! a scope-bound binding's release) and when the goroutine or the program
//! ends, so a cleanup runs at the same point of the program on every tier,
//! whichever release inside a statement was the last. A panic in a cleanup
//! ends the program with its report.
//!
//! The same queue runs the `drop` of a value of an `impl Drop` type: the last
//! release of its box queues the type's drop glue with the box.

use std::sync::atomic::{AtomicPtr, Ordering};

/// `fn(env)` - the shape a zero-argument closure lowers to.
type CleanupFn = unsafe extern "C-unwind" fn(env: *const u8);

/// The node a `runtime::Guard` carries: the cleanup closure's environment,
/// or null once the cleanup has run.
pub struct GosGuard {
    env: AtomicPtr<u8>,
}

super::rc::managed_handle!(GosGuard);

impl Drop for GosGuard {
    fn drop(&mut self) {
        let env = self.env.swap(std::ptr::null_mut(), Ordering::AcqRel);
        if !env.is_null() {
            super::panic::queue_cleanup(env as usize);
        }
    }
}

/// Runs the cleanups queued on the running goroutine, oldest first,
/// including any a cleanup itself queues.
///
/// Each runs on its own: while one runs, the cleanup points inside it run
/// only the cleanups it queues, and the ones queued before it wait for it to
/// finish, so a batch of `drop`s runs one after another in its order.
pub(crate) fn run_cleanups() {
    while let Some(cleanup) = super::panic::next_cleanup() {
        let waiting = super::panic::swap_cleanups(std::collections::VecDeque::new());
        run_cleanup(cleanup);
        let mut left = super::panic::swap_cleanups(waiting);
        // What the cleanup queued and did not run goes before the ones that
        // waited for it.
        while let Some(queued) = left.pop_back() {
            super::panic::push_front_cleanup(queued);
        }
    }
}

fn run_cleanup(cleanup: super::panic::Cleanup) {
    match cleanup {
        super::panic::Cleanup::Closure(env) => run_closure_cleanup(env as *mut u8),
        super::panic::Cleanup::Drop { glue, payload } => {
            run_drop_cleanup(glue, payload as *mut u8);
        }
        // SAFETY: `collect` is the cycle collector, run on the calling thread
        // between cleanups.
        super::panic::Cleanup::Collect(collect) => unsafe { collect() },
    }
}

/// Runs a released guard's cleanup closure, then gives back the guard's
/// share of its environment.
fn run_closure_cleanup(env: *mut u8) {
    // SAFETY: `env` is the live environment of a cleanup closure, whose
    // first word is the closure's entry address (closure lowering
    // invariant); the queue holds the guard's share of it.
    let addr = unsafe { env.cast::<usize>().read() };
    if addr != 0 {
        // SAFETY: `addr` is the entry a zero-argument closure lowers to, the
        // `fn(env)` shape, with its exposed provenance recovered.
        let cleanup: CleanupFn =
            unsafe { std::mem::transmute(std::ptr::with_exposed_provenance::<()>(addr)) };
        // SAFETY: `cleanup` is that entry and `env` its live environment.
        let outcome =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { cleanup(env) }));
        if let Err(payload) = outcome {
            super::panic::end_for_unreleasable_fault(payload.as_ref());
        }
    }
    // SAFETY: the guard's own share of the environment, taken in
    // `gos_rt_runtime_guard_new` and given back once.
    unsafe { super::rc::gos_rt_rc_release(env) };
}

/// Runs a type's `drop` over the box its last value released, then gives
/// back the share the queue held, which frees the box and its fields.
fn run_drop_cleanup(glue: usize, payload: *mut u8) {
    // SAFETY: `glue` is the drop glue `gos_rt_drop_box_new` was given for this
    // box, a compiled function taking the box, with its exposed provenance
    // recovered.
    let run: CleanupFn =
        unsafe { std::mem::transmute(std::ptr::with_exposed_provenance::<()>(glue)) };
    // SAFETY: `payload` is the live box the queue holds a share of.
    let outcome =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { run(payload) }));
    if let Err(fault) = outcome {
        super::panic::end_for_unreleasable_fault(fault.as_ref());
    }
    // SAFETY: the queue's share of the box, given back once.
    unsafe { super::rc::gos_rt_rc_release(payload) };
}

/// Runs the cleanups queued on the running goroutine when dropped, so a
/// goroutine's last releases run theirs before it ends, on an unwind too.
/// wasm32 runs no goroutines.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct CleanupsAtExit;

#[cfg(not(target_arch = "wasm32"))]
impl Drop for CleanupsAtExit {
    fn drop(&mut self) {
        run_cleanups();
    }
}

/// The point a program runs the cleanups of the guards released since the
/// last one: the end of a statement that released a guard, and a
/// scope-bound binding's release.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_runtime_run_cleanups() {
    if super::panic::cleanups_queued() {
        run_cleanups();
    }
}

/// `runtime::Guard::new(f)`: a guard that calls `f` once, when the last
/// reference to it goes. The guard is a node of its own, so whatever else
/// holds the closure keeps it without holding the cleanup back.
///
/// # Safety
///
/// `env` is null or the live environment of a zero-argument closure.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_runtime_guard_new(env: *mut u8) -> *mut u8 {
    ffi_entry!({
        if !env.is_null() {
            // SAFETY: `env` is a live counted closure environment (contract);
            // the guard keeps this share until its cleanup has run.
            unsafe { super::rc::gos_rt_rc_retain(env) };
        }
        super::rc::alloc_managed(GosGuard {
            env: AtomicPtr::new(env),
        })
        .cast()
    })
}

/// [`gos_rt_runtime_guard_new`] over a closure written as the call's
/// argument, which nothing else can hold: the closure's environment becomes
/// the guard itself, armed to queue the closure as its cleanup when its last
/// share goes, so the guard costs no allocation of its own.
///
/// # Safety
///
/// `env` is null or the live environment of a zero-argument closure that
/// only the caller holds.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_runtime_guard_new_owned(env: *mut u8) -> *mut u8 {
    // SAFETY: `env` is null or a live closure environment (contract), read
    // before the guard takes its share so the caller's is the one counted.
    if !env.is_null() && unsafe { super::rc::arm_guard_env(env) } {
        // SAFETY: as above; the guard keeps this share until its cleanup
        // has run.
        unsafe { super::rc::gos_rt_rc_retain(env) };
        return env;
    }
    // SAFETY: forwarded from this function's own contract.
    unsafe { gos_rt_runtime_guard_new(env) }
}
