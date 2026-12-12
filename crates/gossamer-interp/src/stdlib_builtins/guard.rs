//! `std::runtime::Guard` for the bytecode VM: a value that runs a closure
//! once, when the last reference to it goes.
//!
//! The handle shares one [`VmGuard`] between every copy, so the release of
//! the last copy drops it. A release can happen while the interpreter's own
//! state is borrowed (a frame being torn down), so the guard's `Drop` queues
//! its cleanup on the releasing thread, which runs one goroutine. The queue
//! runs at the cleanup points the compiler places (the end of a statement
//! that released a guard, a scope-bound binding's release) and when the
//! goroutine or the program ends, as on the compiled tiers. A panic in a
//! cleanup ends the program with its report.

use std::sync::Arc;

use crate::value::{RuntimeError, RuntimeResult, Value};

/// A cleanup released on this thread and not yet run.
enum Pending {
    /// A released guard's cleanup, called with no arguments.
    Call(Value),
    /// A function of the program called by name: an `impl Drop` type's drop
    /// glue, over the box its last value released.
    Named(String, Vec<Value>),
    /// Work of the runtime's own that follows the cleanups queued before it.
    Then(Box<dyn FnOnce() + Send>),
}

thread_local! {
    /// Cleanups released on this thread, oldest first, not yet run.
    static PENDING: std::cell::RefCell<Vec<Pending>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Whether [`PENDING`] holds any, read on the interpreter's hot path.
    static ANY_PENDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the program has made a guard, so a call return in a program
/// that never does pays one relaxed load for its cleanup point.
static GUARDS_MADE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The state every copy of one guard shares: its cleanup, until it runs.
struct VmGuard {
    cleanup: parking_lot::Mutex<Option<Value>>,
}

impl Drop for VmGuard {
    fn drop(&mut self) {
        if let Some(cleanup) = self.cleanup.get_mut().take() {
            // A thread whose queue is already gone is ending, with no program
            // left on it to run the cleanup.
            queue_pending(Pending::Call(cleanup));
        }
    }
}

/// Queues `pending` on this thread. A thread whose queue is already gone is
/// ending, with no program left on it to run the cleanup.
fn queue_pending(pending: Pending) {
    let queued = PENDING.try_with(|queue| queue.borrow_mut().push(pending));
    if queued.is_ok() {
        ANY_PENDING.with(|flag| flag.set(true));
    }
}

/// Queues the call of the drop glue named `glue` over `boxed`, the box of an
/// `impl Drop` value whose last copy went, to run at this thread's next
/// cleanup point.
pub(crate) fn queue_drop(glue: String, boxed: Value) {
    GUARDS_MADE.store(true, std::sync::atomic::Ordering::Relaxed);
    queue_pending(Pending::Named(glue, vec![boxed]));
}

/// Queues `then` after the cleanups queued so far, such as the `drop`s of a
/// dead cycle's boxes and then the taking apart of the cycle.
pub(crate) fn queue_after_drops(then: Box<dyn FnOnce() + Send>) {
    GUARDS_MADE.store(true, std::sync::atomic::Ordering::Relaxed);
    queue_pending(Pending::Then(then));
}

/// Runs the cleanups released on this thread, oldest first, including any a
/// cleanup itself releases. A cleanup's fault ends the program.
#[inline]
pub fn run_pending_cleanups(vm: &crate::vm::Vm) {
    crate::stdlib_builtins::drop_box::run_handed_over();
    if !GUARDS_MADE.load(std::sync::atomic::Ordering::Relaxed)
        || !ANY_PENDING.with(std::cell::Cell::get)
    {
        return;
    }
    while let Some(cleanup) = take_pending() {
        let waiting = set_aside();
        let outcome = match cleanup {
            Pending::Call(cleanup) => vm.apply_value(cleanup, Vec::new()),
            Pending::Named(name, args) => match vm.lookup_global(&name) {
                Some(callee) => vm.apply(callee, args),
                None => Err(vm.unresolved(&name)),
            },
            Pending::Then(then) => {
                then();
                Ok(Value::Unit)
            }
        };
        put_back(waiting);
        if let Err(err) = outcome {
            end_for_cleanup_fault(err);
            return;
        }
    }
}

thread_local! {
    /// The fault a cleanup raised where the process cannot end, which ends
    /// the program's run instead.
    static CLEANUP_FAULT: std::cell::RefCell<Option<RuntimeError>> =
        const { std::cell::RefCell::new(None) };
}

/// The fault a cleanup raised where the process could not end, taken once.
pub fn take_cleanup_fault() -> Option<RuntimeError> {
    CLEANUP_FAULT.with(|fault| fault.borrow_mut().take())
}

/// Drops the cleanups waiting on this thread without running them: those a
/// finished program's last releases queued, which no program is left to run.
pub fn discard_pending_cleanups() {
    // Taken out before it drops: a cleanup's environment may hold a guard
    // whose release queues another.
    let Ok(stale) = PENDING.try_with(|queue| std::mem::take(&mut *queue.borrow_mut())) else {
        return;
    };
    drop(stale);
    let _ = PENDING.try_with(|queue| queue.borrow_mut().clear());
    ANY_PENDING.with(|flag| flag.set(false));
}

/// Ends the program for a fault a cleanup raised: an exit ends the process
/// with its code, and any other fault is reported as a fault in `main` is.
/// Where the process cannot end (a wasm module), the fault is kept for the
/// run to report and the cleanups still waiting are dropped.
fn end_for_cleanup_fault(err: RuntimeError) {
    if !gossamer_runtime::platform::CAN_END_PROCESS {
        CLEANUP_FAULT.with(|fault| *fault.borrow_mut() = Some(err));
        discard_pending_cleanups();
        return;
    }
    crate::flush_runtime_stdout();
    if let Some(code) = crate::exit_status(&err) {
        crate::run_exit_hooks();
        std::process::exit(code);
    }
    crate::run_exit_hooks();
    crate::flush_runtime_stdout();
    eprintln!("{err}");
    std::process::exit(101);
}

pub(crate) fn install_guard(globals: &mut Vec<(&'static str, Value)>) {
    for name in ["Guard::new", "runtime::Guard::new"] {
        globals.push((name, crate::builtins::builtin_pub(name, builtin_guard_new)));
    }
    for name in [
        "__gos_keep",
        "__gos_release_answered",
        "__gos_release_binding",
        "__gos_release_scrutinee",
    ] {
        globals.push((name, crate::builtins::builtin_pub(name, builtin_keep)));
    }
    globals.push((
        "__gos_run_cleanups",
        Value::native("__gos_run_cleanups", native_run_cleanups),
    ));
}

/// A read of a binding that keeps it to that point. The compiler gives a
/// local binding's `__gos_release_binding` its own op, which empties the
/// binding's register.
fn builtin_keep(_args: &[Value]) -> RuntimeResult<Value> {
    Ok(Value::Unit)
}

/// Runs the cleanups the binding releases just before it released, at the
/// point in the block the compiled tiers run them.
fn native_run_cleanups(
    dispatch: &mut dyn crate::value::NativeDispatch,
    _args: &[Value],
) -> RuntimeResult<Value> {
    crate::stdlib_builtins::drop_box::run_handed_over();
    while let Some(cleanup) = take_pending() {
        let waiting = set_aside();
        let outcome = match cleanup {
            Pending::Call(cleanup) => dispatch.call_value(&cleanup, Vec::new()),
            Pending::Named(name, args) => dispatch.call_fn(&name, args),
            Pending::Then(then) => {
                then();
                Ok(Value::Unit)
            }
        };
        put_back(waiting);
        if let Err(err) = outcome {
            end_for_cleanup_fault(err);
            break;
        }
    }
    Ok(Value::Unit)
}

/// Sets aside the cleanups waiting on this thread while one of them runs, so
/// the cleanup points inside it run only the cleanups it queues: a batch of
/// `drop`s runs one after another in its order.
fn set_aside() -> Vec<Pending> {
    let waiting = PENDING.with(|queue| std::mem::take(&mut *queue.borrow_mut()));
    ANY_PENDING.with(|flag| flag.set(false));
    waiting
}

/// Puts back the cleanups [`set_aside`] took, after what the cleanup that ran
/// queued and did not run.
fn put_back(waiting: Vec<Pending>) {
    PENDING.with(|queue| {
        let mut queue = queue.borrow_mut();
        queue.extend(waiting);
        ANY_PENDING.with(|flag| flag.set(!queue.is_empty()));
    });
}

/// The oldest cleanup waiting on this thread, if any.
fn take_pending() -> Option<Pending> {
    PENDING.with(|queue| {
        let mut queue = queue.borrow_mut();
        if queue.is_empty() {
            ANY_PENDING.with(|flag| flag.set(false));
            None
        } else {
            Some(queue.remove(0))
        }
    })
}

/// `runtime::Guard::new(f)`: a guard that calls `f` once, when the last
/// reference to it goes.
pub(crate) fn builtin_guard_new(args: &[Value]) -> RuntimeResult<Value> {
    let cleanup = args
        .first()
        .filter(|f| matches!(f, Value::Closure(_) | Value::Builtin(_) | Value::Native(_)))
        .cloned();
    Ok(guard_value(cleanup))
}

fn guard_value(cleanup: Option<Value>) -> Value {
    GUARDS_MADE.store(true, std::sync::atomic::Ordering::Relaxed);
    crate::value::state_handle(
        "runtime::Guard",
        "__guard",
        Arc::new(VmGuard {
            cleanup: parking_lot::Mutex::new(cleanup),
        }),
    )
}
