#![allow(
    unused_imports,
    dead_code,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_possible_truncation,
    clippy::missing_errors_doc,
    clippy::unnecessary_wraps,
    clippy::needless_pass_by_value
)]
//! `std::sync::RwLock` builtins for the bytecode VM - a reader-writer
//! lock guarding one value of any type. The handle is a struct whose one field
//! holds the lock's state, shared by every copy of the handle and freed
//! with the last one, so a handle minted on one goroutine worker thread
//! reaches the same lock on another.
//!
//! `with_read` calls back with the value read under the shared lock,
//! released first; `with_write` calls back holding the exclusive lock and
//! stores the answer. Both are `native` builtins so the closure can be
//! invoked through the interpreter dispatcher - a plain `BuiltinFnPub`
//! cannot call the callback. They are registered as
//! free data-last calls (`sync::RwLock::with_read(lock, f)`), the same
//! shape as `sync::Once::call`, and are the bit-identical VM mirror of
//! the compiled `gos_rt_rwlock_with_read` / `_with_write` shims.

use std::sync::Arc;

use crate::builtins::{BuiltinFnPub, value_to_int};
use crate::value::{NativeDispatch, RuntimeResult, Value};

/// A reader-writer lock over one value. A waiting goroutine is counted
/// among the program's waiters, so a lock nothing left can release is
/// reported as a deadlock, and the lock is held as a flag rather than an
/// OS guard, so a callback run under it may block or panic.
struct Lock {
    state: parking_lot::Mutex<RwState>,
    released: parking_lot::Condvar,
}

struct RwState {
    value: Value,
    readers: usize,
    writer: bool,
    /// Acquirers waiting for the lock.
    waiting: usize,
    /// Released with an acquirer waiting that has not taken it yet. Counted
    /// among the program's pending handoffs, so the woken acquirer is not
    /// read as asleep before it runs.
    ready: bool,
}

/// The access a holder of the lock has, given back when it is dropped.
struct Held<'a> {
    lock: &'a Lock,
    exclusive: bool,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let mut state = self.lock.state.lock();
        if self.exclusive {
            state.writer = false;
        } else {
            state.readers -= 1;
        }
        if state.waiting > 0 && !state.ready {
            state.ready = true;
            crate::vm::goroutine::adjust_pending_handoffs(true);
        }
        drop(state);
        self.lock.released.notify_all();
    }
}

impl Lock {
    fn new(value: Value) -> Self {
        Self {
            state: parking_lot::Mutex::new(RwState {
                value,
                readers: 0,
                writer: false,
                waiting: 0,
                ready: false,
            }),
            released: parking_lot::Condvar::new(),
        }
    }

    /// Releases access an earlier `acquire` took and did not release.
    fn release(&self, exclusive: bool) {
        drop(Held {
            lock: self,
            exclusive,
        });
    }

    /// Takes the lock for shared or exclusive access, waiting until it is
    /// free. Answers `None`, holding nothing, when every participant is
    /// waiting and nothing is left that could release it.
    fn acquire(&self, exclusive: bool) -> Option<Held<'_>> {
        let busy = |state: &RwState| state.writer || (exclusive && state.readers > 0);
        let mut state = self.state.lock();
        while busy(&state) {
            if !gossamer_runtime::platform::CAN_BLOCK {
                return None;
            }
            state.waiting += 1;
            let Some(waiting) =
                crate::vm::goroutine::ChannelWait::enter_ignoring_cancellation("RwLock", || {
                    crate::stdlib_builtins::context::deadline_pending()
                        || crate::stdlib_builtins::cohort::deadline_pending()
                })
            else {
                state.waiting -= 1;
                return None;
            };
            self.released.wait(&mut state);
            // The wait is given up before the readiness that woke it, so no
            // reading sees this acquirer asleep with nothing left to wake it.
            drop(waiting);
            state.waiting -= 1;
            if state.ready {
                state.ready = false;
                crate::vm::goroutine::adjust_pending_handoffs(false);
            }
        }
        if exclusive {
            state.writer = true;
        } else {
            state.readers += 1;
        }
        Some(Held {
            lock: self,
            exclusive,
        })
    }
}

fn blocked() -> crate::value::RuntimeError {
    if gossamer_runtime::platform::CAN_BLOCK {
        crate::value::deadlock_error("RwLock")
    } else {
        crate::value::RuntimeError::WouldNeverWake("RwLock")
    }
}

pub(crate) fn install_rwlock(globals: &mut Vec<(&'static str, Value)>) {
    let plain: &[(&str, BuiltinFnPub)] = &[
        ("RwLock::new", builtin_rwlock_new),
        ("sync::RwLock::new", builtin_rwlock_new),
        ("sync::RwLock::read", builtin_rwlock_get),
        ("RwLock::read", builtin_rwlock_get),
        ("sync::RwLock::write", builtin_rwlock_set),
        ("RwLock::write", builtin_rwlock_set),
        ("__gos_rwlock_box_new", builtin_rwlock_new),
        ("__gos_rwlock_box_get", builtin_rwlock_get),
        ("__gos_rwlock_box_set", builtin_rwlock_set),
        ("__gos_rwlock_box_read_lock", builtin_rwlock_box_read_lock),
        (
            "__gos_rwlock_box_read_unlock",
            builtin_rwlock_box_read_unlock,
        ),
        ("__gos_rwlock_box_write_lock", builtin_rwlock_box_write_lock),
        (
            "__gos_rwlock_box_write_lock_write_last",
            builtin_rwlock_box_write_lock,
        ),
        (
            "__gos_rwlock_box_store_unlock",
            builtin_rwlock_box_store_unlock,
        ),
        (
            "__gos_rwlock_box_write_unlock",
            builtin_rwlock_box_write_unlock,
        ),
        // The VM's lock hands out a copy, so the box the call wrote is stored.
        (
            "__gos_rwlock_box_commit_unlock",
            builtin_rwlock_box_store_unlock,
        ),
    ];
    for (name, call) in plain {
        globals.push((*name, crate::builtins::builtin_pub(name, *call)));
    }
    // `with_read` / `with_write` run a closure, so they must be native.
    let native: &[&str] = &[
        "sync::RwLock::with_read",
        "RwLock::with_read",
        "sync::RwLock::with_write",
        "RwLock::with_write",
    ];
    for name in native {
        let call = if name.ends_with("with_read") {
            native_rwlock_with_read
        } else {
            native_rwlock_with_write
        };
        globals.push((*name, Value::native(name, call)));
    }
}

fn lock_handle(lock: Lock) -> Value {
    crate::value::state_handle("sync::RwLock", "__rwlock", Arc::new(lock))
}

fn lock_of(value: &Value) -> Option<Arc<Lock>> {
    crate::value::handle_state(value, "sync::RwLock", "__rwlock")
}

pub(crate) fn builtin_rwlock_new(args: &[Value]) -> RuntimeResult<Value> {
    let init = args.first().cloned().unwrap_or(Value::Int(0));
    Ok(lock_handle(Lock::new(init)))
}

pub(crate) fn builtin_rwlock_get(args: &[Value]) -> RuntimeResult<Value> {
    let Some(lock) = args.first().and_then(lock_of) else {
        return Ok(Value::Int(0));
    };
    let held = lock.acquire(false).ok_or_else(blocked)?;
    let value = lock.state.lock().value.clone();
    drop(held);
    Ok(value)
}

pub(crate) fn builtin_rwlock_set(args: &[Value]) -> RuntimeResult<Value> {
    let value = args.get(1).cloned().unwrap_or(Value::Int(0));
    if let Some(lock) = args.first().and_then(lock_of) {
        let _held = lock.acquire(true).ok_or_else(blocked)?;
        lock.state.lock().value = value;
    }
    Ok(Value::Unit)
}

/// Takes the shared lock and returns the value; `read_unlock` releases it.
fn builtin_rwlock_box_read_lock(args: &[Value]) -> RuntimeResult<Value> {
    lock_and_read(args, false)
}

/// Takes the exclusive lock and returns the value; `store_unlock` or
/// `write_unlock` releases it.
fn builtin_rwlock_box_write_lock(args: &[Value]) -> RuntimeResult<Value> {
    lock_and_read(args, true)
}

fn lock_and_read(args: &[Value], exclusive: bool) -> RuntimeResult<Value> {
    let Some(lock) = args.first().and_then(lock_of) else {
        return Ok(Value::Unit);
    };
    std::mem::forget(lock.acquire(exclusive).ok_or_else(blocked)?);
    let state = lock.state.lock();
    // A write works on a copy of its own, which the unlock stores; a panic
    // before then leaves the lock's value as it was.
    if exclusive {
        Ok(crate::vm::run::map_like_deep_clone(&state.value))
    } else {
        Ok(state.value.clone())
    }
}

fn builtin_rwlock_box_read_unlock(args: &[Value]) -> RuntimeResult<Value> {
    if let Some(lock) = args.first().and_then(lock_of) {
        lock.release(false);
    }
    Ok(Value::Unit)
}

fn builtin_rwlock_box_store_unlock(args: &[Value]) -> RuntimeResult<Value> {
    if let (Some(lock), Some(value)) = (args.first().and_then(lock_of), args.get(1)) {
        lock.state.lock().value = value.clone();
        lock.release(true);
    }
    Ok(Value::Unit)
}

fn builtin_rwlock_box_write_unlock(args: &[Value]) -> RuntimeResult<Value> {
    if let Some(lock) = args.first().and_then(lock_of) {
        lock.release(true);
    }
    Ok(Value::Unit)
}

pub(crate) fn native_rwlock_with_read(
    dispatch: &mut dyn NativeDispatch,
    args: &[Value],
) -> RuntimeResult<Value> {
    let Some(arc) = args.first().and_then(lock_of) else {
        return Ok(Value::Int(0));
    };
    let Some(f) = args.get(1).cloned() else {
        return Ok(Value::Int(0));
    };
    let value = {
        let _held = arc.acquire(false).ok_or_else(blocked)?;
        arc.state.lock().value.clone()
    };
    dispatch.call_value(&f, vec![value])
}

pub(crate) fn native_rwlock_with_write(
    dispatch: &mut dyn NativeDispatch,
    args: &[Value],
) -> RuntimeResult<Value> {
    let Some(arc) = args.first().and_then(lock_of) else {
        return Ok(Value::Int(0));
    };
    let Some(f) = args.get(1).cloned() else {
        return Ok(Value::Int(0));
    };
    let _held = arc.acquire(true).ok_or_else(blocked)?;
    let current = arc.state.lock().value.clone();
    let next = dispatch.call_value(&f, vec![current])?;
    arc.state.lock().value = next.clone();
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lock_is_freed_with_its_last_handle() {
        let handle = builtin_rwlock_new(&[Value::Int(7)]).expect("RwLock::new");
        let copy = handle.clone();
        let lock = lock_of(&handle).expect("a lock handle");
        assert!(matches!(lock.state.lock().value, Value::Int(7)));
        drop(handle);
        drop(copy);
        assert_eq!(
            Arc::strong_count(&lock),
            1,
            "only this test still holds the lock"
        );
    }
}
