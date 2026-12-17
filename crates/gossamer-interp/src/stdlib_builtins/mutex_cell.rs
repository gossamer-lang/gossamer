#![allow(
    unused_imports,
    dead_code,
    clippy::needless_pass_by_value,
    clippy::missing_errors_doc
)]
//! `std::sync::MutexCell` builtins for the bytecode VM - a value one
//! goroutine publishes and any number reach under a lock.
//!
//! The handle is a struct carrying an `id`; the real
//! `parking_lot::RwLock<Value>` lives in a process-global registry keyed
//! by that id (the shape `sync::Map`, `sync::Once`, and `sync::RwLock`
//! use), so a handle minted on one goroutine worker thread resolves on
//! another. This is the bit-identical VM mirror of the compiled
//! `gos_rt_mutex_cell_*` shims; the difference is only in what a slot holds -
//! a `Value` here, the word carrying it there.
//!
//! `with` / `update` run a closure, so they are `native` builtins: a
//! plain `BuiltinFnPub` cannot call back into the interpreter. Both hold
//! the lock across the callback, which is what makes a read-modify-write
//! whole rather than a read and a later write that another goroutine can
//! land between.

use std::collections::HashMap as StdHashMap;
use std::sync::Arc;

use crate::builtins::BuiltinFnPub;
use crate::value::{NativeDispatch, RuntimeResult, Value};

/// A builtin the interpreter dispatches through, so it can call a closure.
type NativeBuiltin = fn(&mut dyn NativeDispatch, &[Value]) -> RuntimeResult<Value>;

/// `with` and `get` share the lock; `set` and `update` take it alone.
type Cell = parking_lot::RwLock<Value>;

pub(crate) fn install_mutex_cell(globals: &mut Vec<(&'static str, Value)>) {
    let plain: &[(&str, BuiltinFnPub)] = &[
        ("MutexCell::new", builtin_mutex_cell_new),
        ("sync::MutexCell::new", builtin_mutex_cell_new),
        ("MutexCell::get", builtin_mutex_cell_get),
        ("sync::MutexCell::get", builtin_mutex_cell_get),
        ("MutexCell::set", builtin_mutex_cell_set),
        ("sync::MutexCell::set", builtin_mutex_cell_set),
        ("__gos_mutex_cell_box_new", builtin_mutex_cell_box_new),
        ("__gos_mutex_cell_box_get", builtin_mutex_cell_box_get),
        ("__gos_mutex_cell_box_set", builtin_mutex_cell_box_set),
        ("__gos_mutex_cell_box_lock", builtin_mutex_cell_box_lock),
        // The VM's update runs on a copy of the value, so it keeps no journal
        // to skip.
        (
            "__gos_mutex_cell_box_lock_write_last",
            builtin_mutex_cell_box_lock,
        ),
        (
            "__gos_mutex_cell_box_lock_read",
            builtin_mutex_cell_box_lock_read,
        ),
        (
            "__gos_mutex_cell_box_store_unlock",
            builtin_mutex_cell_box_store_unlock,
        ),
        ("__gos_mutex_cell_box_unlock", builtin_mutex_cell_box_unlock),
        ("__gos_mutex_cell_box_lent", builtin_mutex_cell_box_lent),
        // The VM's box is a value of its own, which the update wrote: it is
        // stored as an update's answer is.
        (
            "__gos_mutex_cell_box_commit_unlock",
            builtin_mutex_cell_box_store_unlock,
        ),
    ];
    for (name, call) in plain {
        globals.push((*name, crate::builtins::builtin_pub(name, *call)));
    }
    let native: &[(&str, NativeBuiltin)] = &[
        ("MutexCell::with", native_mutex_cell_with),
        ("sync::MutexCell::with", native_mutex_cell_with),
        ("MutexCell::update", native_mutex_cell_update),
        ("sync::MutexCell::update", native_mutex_cell_update),
    ];
    for (name, call) in native {
        globals.push((*name, Value::native(name, *call)));
    }
}

fn cell_of(value: &Value) -> Option<Arc<Cell>> {
    crate::value::handle_state(value, "sync::MutexCell", "__mutex_cell")
}

pub(crate) fn builtin_mutex_cell_new(args: &[Value]) -> RuntimeResult<Value> {
    let initial = args.first().cloned().unwrap_or(Value::Unit);
    Ok(crate::value::state_handle(
        "sync::MutexCell",
        "__mutex_cell",
        Arc::new(Cell::new(initial)),
    ))
}

pub(crate) fn builtin_mutex_cell_get(args: &[Value]) -> RuntimeResult<Value> {
    Ok(args
        .first()
        .and_then(cell_of)
        .map_or(Value::Unit, |cell| cell.read_recursive().clone()))
}

pub(crate) fn builtin_mutex_cell_set(args: &[Value]) -> RuntimeResult<Value> {
    let next = args.get(1).cloned().unwrap_or(Value::Unit);
    if let Some(cell) = args.first().and_then(cell_of) {
        *cell.write() = next;
    }
    Ok(Value::Unit)
}

pub(crate) fn native_mutex_cell_with(
    dispatch: &mut dyn NativeDispatch,
    args: &[Value],
) -> RuntimeResult<Value> {
    let Some(cell) = args.first().and_then(cell_of) else {
        return Ok(Value::Unit);
    };
    let Some(f) = args.get(1).cloned() else {
        return Ok(Value::Unit);
    };
    // The guard is held across the callback so a reader sees one whole
    // value rather than a state a writer is midway through. The callback
    // cannot write the value, so readers share it.
    let guard = cell.read_recursive();
    let value = guard.clone();
    let result = dispatch.call_value(&f, vec![value]);
    drop(guard);
    result
}

pub(crate) fn native_mutex_cell_update(
    dispatch: &mut dyn NativeDispatch,
    args: &[Value],
) -> RuntimeResult<Value> {
    let Some(cell) = args.first().and_then(cell_of) else {
        return Ok(Value::Unit);
    };
    let Some(f) = args.get(1).cloned() else {
        return Ok(Value::Unit);
    };
    let mut guard = cell.write();
    let current = guard.clone();
    // The lock spans the read and the write, so two goroutines updating
    // at once cannot lose one another's work.
    let next = dispatch.call_value(&f, vec![current])?;
    *guard = next.clone();
    drop(guard);
    Ok(next)
}

/// A `MutexCell` whose value is wider than a word, the VM mirror of the
/// compiled `gos_rt_mutex_cell_box_*` shims: the guarded value is the
/// one-element vector the value is boxed in. An update takes the lock in one
/// call and gives it back in another, with the program's own code between,
/// so the lock is a state waited on rather than a guard one call holds: one
/// writer alone, or any number of `with` readers, whose closures cannot
/// write the value.
struct BoxCell {
    state: parking_lot::Mutex<BoxState>,
    released: parking_lot::Condvar,
}

struct BoxState {
    value: Value,
    writer: bool,
    readers: usize,
}

impl BoxCell {
    /// Waits until no one holds the lock and takes it alone.
    fn acquire(&self) -> parking_lot::MutexGuard<'_, BoxState> {
        let mut state = self.unheld();
        state.writer = true;
        state
    }

    /// The state once no one holds the lock, for a write that ends before
    /// the guard goes.
    fn unheld(&self) -> parking_lot::MutexGuard<'_, BoxState> {
        let mut state = self.state.lock();
        while state.writer || state.readers > 0 {
            self.released.wait(&mut state);
        }
        state
    }

    /// The state once no writer holds the lock, for a read that ends before
    /// the guard goes.
    fn unwritten(&self) -> parking_lot::MutexGuard<'_, BoxState> {
        let mut state = self.state.lock();
        while state.writer {
            self.released.wait(&mut state);
        }
        state
    }

    /// Waits until no writer holds the lock and takes a reader's share of it.
    fn acquire_read(&self) -> parking_lot::MutexGuard<'_, BoxState> {
        let mut state = self.unwritten();
        state.readers += 1;
        state
    }

    /// Gives back the caller's hold, storing `value` when there is one. A
    /// reader's hold excludes a writer's, so the state names the caller's.
    fn release(&self, value: Option<Value>) {
        let mut state = self.state.lock();
        if let Some(value) = value {
            state.value = value;
        }
        if state.writer {
            state.writer = false;
        } else {
            state.readers = state.readers.saturating_sub(1);
        }
        drop(state);
        self.released.notify_all();
    }
}

fn box_cell_of(value: &Value) -> Option<Arc<BoxCell>> {
    crate::value::handle_state(value, "sync::MutexCell", "__mutex_cell_box")
}

fn builtin_mutex_cell_box_new(args: &[Value]) -> RuntimeResult<Value> {
    let initial = args.first().cloned().unwrap_or(Value::Unit);
    Ok(crate::value::state_handle(
        "sync::MutexCell",
        "__mutex_cell_box",
        Arc::new(BoxCell {
            state: parking_lot::Mutex::new(BoxState {
                value: initial,
                writer: false,
                readers: 0,
            }),
            released: parking_lot::Condvar::new(),
        }),
    ))
}

fn builtin_mutex_cell_box_get(args: &[Value]) -> RuntimeResult<Value> {
    Ok(args
        .first()
        .and_then(box_cell_of)
        .map_or(Value::Unit, |cell| cell.unwritten().value.clone()))
}

fn builtin_mutex_cell_box_set(args: &[Value]) -> RuntimeResult<Value> {
    if let (Some(cell), Some(next)) = (args.first().and_then(box_cell_of), args.get(1)) {
        cell.unheld().value = next.clone();
    }
    Ok(Value::Unit)
}

/// Takes the lock for an update and answers a copy of the value, which the
/// update writes and the unlock stores; a panic drops the copy, leaving the
/// cell's value as it was.
fn builtin_mutex_cell_box_lock(args: &[Value]) -> RuntimeResult<Value> {
    let Some(cell) = args.first().and_then(box_cell_of) else {
        return Ok(Value::Unit);
    };
    let state = cell.acquire();
    Ok(crate::vm::run::map_like_deep_clone(&state.value))
}

/// Takes the lock for a `with`, whose closure only reads the value, beside
/// any other reader.
fn builtin_mutex_cell_box_lock_read(args: &[Value]) -> RuntimeResult<Value> {
    let Some(cell) = args.first().and_then(box_cell_of) else {
        return Ok(Value::Unit);
    };
    let state = cell.acquire_read();
    Ok(state.value.clone())
}

fn builtin_mutex_cell_box_store_unlock(args: &[Value]) -> RuntimeResult<Value> {
    if let Some(cell) = args.first().and_then(box_cell_of) {
        cell.release(args.get(1).cloned());
    }
    Ok(Value::Unit)
}

/// The value an update passes to its closure: the cell's value itself.
fn builtin_mutex_cell_box_lent(args: &[Value]) -> RuntimeResult<Value> {
    Ok(args.first().cloned().unwrap_or(Value::Unit))
}

fn builtin_mutex_cell_box_unlock(args: &[Value]) -> RuntimeResult<Value> {
    if let Some(cell) = args.first().and_then(box_cell_of) {
        cell.release(None);
    }
    Ok(Value::Unit)
}
