#![allow(
    unused_imports,
    dead_code,
    unreachable_pub,
    missing_docs,
    clippy::wildcard_imports,
    clippy::too_many_lines,
    clippy::too_many_arguments,
    clippy::similar_names,
    clippy::many_single_char_names,
    clippy::items_after_statements,
    clippy::cast_lossless,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::doc_markdown,
    clippy::option_if_let_else,
    clippy::match_same_arms,
    clippy::if_not_else,
    clippy::single_match_else,
    clippy::needless_pass_by_value,
    clippy::manual_let_else,
    clippy::redundant_else,
    clippy::collapsible_if,
    clippy::collapsible_else_if,
    clippy::map_unwrap_or,
    clippy::struct_excessive_bools,
    clippy::module_name_repetitions,
    clippy::unnecessary_wraps,
    clippy::large_enum_variant,
    clippy::if_same_then_else,
    clippy::single_match,
    clippy::useless_conversion,
    clippy::needless_borrows_for_generic_args,
    clippy::let_and_return,
    unsafe_op_in_unsafe_fn,
    unsafe_code,
    clippy::missing_safety_doc,
    clippy::undocumented_unsafe_blocks,
    clippy::needless_collect,
    clippy::elidable_lifetime_names,
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::must_use_candidate,
    clippy::missing_const_for_fn,
    clippy::needless_range_loop,
    clippy::cognitive_complexity,
    clippy::unused_io_amount,
    clippy::ptr_arg,
    clippy::ptr_as_ptr,
    clippy::redundant_closure,
    clippy::redundant_closure_for_method_calls,
    clippy::semicolon_if_nothing_returned,
    clippy::single_call_fn,
    clippy::unused_self,
    clippy::range_plus_one,
    clippy::not_unsafe_ptr_arg_deref,
    clippy::cast_ptr_alignment,
    clippy::manual_assert,
    clippy::manual_string_new,
    clippy::match_bool,
    clippy::nonminimal_bool,
    clippy::redundant_pattern_matching,
    clippy::useless_let_if_seq
)]
//! Wires up Gossamer-callable builtins for stdlib modules whose
//! Rust-side implementation already exists but had no user-facing
//! exposure. Each `install_*` helper is invoked from
//! `builtins::install` so user code that writes
//! `strings::join`, `strconv::parse_i64`, `net::TcpStream::connect`,
//! `time::Instant::now`, etc. resolves to a real callable.
//!
//! All builtins return a `Result`-shaped variant (`Ok` / `Err`) on
//! fallible operations so callers can chain `?` without wrapping.

use std::cell::RefCell;
use std::collections::HashMap as StdHashMap;
use std::io::Read as IoRead;
use std::sync::Arc;

use gossamer_ast::Ident;
use std::sync::atomic::{AtomicBool as StdAtomicBool, AtomicI64 as StdAtomicI64, Ordering};

use crate::value::SmolStr;

use gossamer_std::bufio as bufio_std;
use gossamer_std::math as math_std;
#[cfg(not(target_arch = "wasm32"))]
use gossamer_std::net as net_std;
use gossamer_std::os as os_std;
use gossamer_std::path as path_std;
use gossamer_std::strconv as strconv_std;
use gossamer_std::strings as strings_std;
use gossamer_std::unicode as unicode_std;
use gossamer_std::utf8 as utf8_std;

use gossamer_std::iter as iter_std;
use gossamer_std::utf16 as utf16_std;

use crate::builtins::{
    BuiltinFnPub, as_str, err_variant, install_module_pub, none_variant, ok_variant, some_variant,
    value_to_int,
};
use crate::value::{MapKey, NativeCall, NativeDispatch, RuntimeResult, Value};

/// Entry point invoked from `builtins::install`.
use super::*;

pub(crate) fn install_sync_extras(globals: &mut Vec<(&'static str, Value)>) {
    let entries: &[(&str, BuiltinFnPub)] = &[
        ("AtomicI64::new", builtin_atomic_i64_new),
        ("AtomicI64::load", builtin_atomic_i64_load),
        ("AtomicI64::store", builtin_atomic_i64_store),
        ("AtomicI64::fetch_add", builtin_atomic_i64_fetch_add),
        ("AtomicI64::fetch_sub", builtin_atomic_i64_fetch_sub),
        ("AtomicI64::compare_exchange", builtin_atomic_i64_cas),
        ("AtomicI32::new", builtin_atomic_i32_new),
        ("AtomicI32::load", builtin_atomic_i32_load),
        ("AtomicI32::store", builtin_atomic_i32_store),
        ("AtomicI32::fetch_add", builtin_atomic_i32_fetch_add),
        ("AtomicI32::fetch_sub", builtin_atomic_i32_fetch_sub),
        ("AtomicI32::compare_exchange", builtin_atomic_i32_cas),
        ("AtomicBool::new", builtin_atomic_bool_new),
        ("AtomicBool::load", builtin_atomic_bool_load),
        ("AtomicBool::store", builtin_atomic_bool_store),
        ("AtomicBool::compare_exchange", builtin_atomic_bool_cas),
        ("Mutex::new", builtin_mutex_new),
        ("Mutex::lock", builtin_mutex_lock),
        ("Mutex::unlock", builtin_mutex_unlock),
        ("Mutex::__acquire", builtin_mutex_acquire),
        ("Mutex::__release", builtin_mutex_release),
        ("Once::new", builtin_once_new),
        ("Map::new", builtin_sync_map_new),
        ("Map::insert", builtin_sync_map_set),
        ("Map::get", builtin_sync_map_get),
        ("Map::remove", builtin_sync_map_delete),
        ("Map::len", builtin_sync_map_len),
        ("Map::contains_key", builtin_sync_map_contains),
        ("Map::keys", builtin_sync_map_keys),
    ];
    for (name, call) in entries {
        let qualified: &'static str = Box::leak(format!("sync::{name}").into_boxed_str());
        globals.push((qualified, crate::builtins::builtin_pub(qualified, *call)));
        // The bare `Map::*` spellings name the collections map, so the
        // concurrent map is reachable only through `sync::Map::*`.
        if !name.starts_with("Map::") {
            globals.push((*name, crate::builtins::builtin_pub(name, *call)));
        }
    }

    // `Once::call(o, || ...)` runs a closure, so it must be a `native`
    // builtin with access to the interpreter dispatcher (a plain
    // `BuiltinFnPub` cannot invoke the callback). Register both the
    // bare and `sync::`-qualified spellings.
    let once_call_entries: &[&str] = &["sync::Once::call", "Once::call"];
    for name in once_call_entries {
        globals.push((*name, Value::native(name, native_once_call)));
    }
}

type SyncMapState = parking_lot::RwLock<StdHashMap<String, String>>;

fn sync_map_of(value: &Value) -> Option<Arc<SyncMapState>> {
    crate::value::handle_state(value, "sync::Map", "__map")
}

pub(crate) fn builtin_sync_map_new(_args: &[Value]) -> RuntimeResult<Value> {
    Ok(crate::value::state_handle(
        "sync::Map",
        "__map",
        Arc::new(SyncMapState::new(StdHashMap::new())),
    ))
}

pub(crate) fn builtin_sync_map_set(args: &[Value]) -> RuntimeResult<Value> {
    let Some(m) = args.first().and_then(sync_map_of) else {
        return Ok(Value::Unit);
    };
    let key = args.get(1).and_then(as_str).unwrap_or("").to_string();
    let val = args.get(2).and_then(as_str).unwrap_or("").to_string();
    m.write().insert(key, val);
    Ok(Value::Unit)
}

pub(crate) fn builtin_sync_map_get(args: &[Value]) -> RuntimeResult<Value> {
    let Some(m) = args.first().and_then(sync_map_of) else {
        return Ok(none_variant());
    };
    let key = args.get(1).and_then(as_str).unwrap_or("");
    Ok(match m.read().get(key) {
        Some(v) => some_variant(Value::String(v.clone().into())),
        None => none_variant(),
    })
}

pub(crate) fn builtin_sync_map_delete(args: &[Value]) -> RuntimeResult<Value> {
    let Some(m) = args.first().and_then(sync_map_of) else {
        return Ok(Value::Unit);
    };
    let key = args.get(1).and_then(as_str).unwrap_or("");
    m.write().remove(key);
    Ok(Value::Unit)
}

pub(crate) fn builtin_sync_map_len(args: &[Value]) -> RuntimeResult<Value> {
    let Some(m) = args.first().and_then(sync_map_of) else {
        return Ok(Value::Int(0));
    };
    Ok(Value::Int(m.read().len() as i64))
}

pub(crate) fn builtin_sync_map_contains(args: &[Value]) -> RuntimeResult<Value> {
    let Some(m) = args.first().and_then(sync_map_of) else {
        return Ok(Value::Bool(false));
    };
    let key = args.get(1).and_then(as_str).unwrap_or("");
    Ok(Value::Bool(m.read().contains_key(key)))
}

pub(crate) fn builtin_sync_map_keys(args: &[Value]) -> RuntimeResult<Value> {
    let Some(m) = args.first().and_then(sync_map_of) else {
        return Ok(Value::Array(Arc::new(Vec::new())));
    };
    Ok(Value::Array(Arc::new(
        m.read()
            .keys()
            .map(|k| Value::String(k.clone().into()))
            .collect(),
    )))
}

/// An atomic cell the bytecode VM shares with compiled code: one share of
/// the runtime's `GosAtomicI64`, the handle a JIT-compiled body holds for the
/// same value. Every atomic type keeps its value in this 64-bit cell.
pub(crate) struct RtAtomic {
    handle: std::ptr::NonNull<gossamer_runtime::c_abi::atomic::GosAtomicI64>,
}

// SAFETY: the handle names a runtime atomic cell, which any thread may read
// and update; the share this value holds is released once, on drop.
unsafe impl Send for RtAtomic {}
// SAFETY: as above; shared access goes through the cell's atomic operations.
unsafe impl Sync for RtAtomic {}

impl RtAtomic {
    /// A fresh cell holding `initial`.
    pub(crate) fn new(initial: i64) -> Option<RtAtomic> {
        let raw = gossamer_runtime::c_abi::atomic::gos_rt_atomic_i64_new(initial);
        std::ptr::NonNull::new(raw).map(|handle| RtAtomic { handle })
    }

    /// Takes a share of the cell compiled code answered as `word`.
    pub(crate) fn adopt(word: i64) -> Option<RtAtomic> {
        let handle = std::ptr::NonNull::new(
            word as usize as *mut gossamer_runtime::c_abi::atomic::GosAtomicI64,
        )?;
        // SAFETY: `word` is a live runtime atomic handle a native body holds.
        unsafe { gossamer_runtime::c_abi::gos_rt_rc_retain(handle.as_ptr().cast()) };
        Some(RtAtomic { handle })
    }

    /// The handle word compiled code receives for this cell.
    pub(crate) fn word(&self) -> i64 {
        self.handle.as_ptr() as usize as i64
    }
}

impl std::ops::Deref for RtAtomic {
    type Target = StdAtomicI64;

    fn deref(&self) -> &StdAtomicI64 {
        // SAFETY: the share this value holds keeps the cell alive.
        gossamer_runtime::c_abi::atomic::atomic_i64_cell(unsafe { self.handle.as_ref() })
    }
}

impl Drop for RtAtomic {
    fn drop(&mut self) {
        // SAFETY: releases the one share `new` or `adopt` took.
        unsafe { gossamer_runtime::c_abi::gos_rt_rc_release(self.handle.as_ptr().cast()) };
    }
}

/// A VM handle named `name` over a fresh runtime cell holding `initial`.
pub(crate) fn runtime_atomic(name: &'static str, initial: i64) -> RuntimeResult<Value> {
    RtAtomic::new(initial)
        .map(|cell| atomic_handle(name, cell))
        .ok_or_else(|| crate::value::RuntimeError::Panic(format!("{name}::new: out of memory")))
}

pub(crate) fn builtin_atomic_i64_new(args: &[Value]) -> RuntimeResult<Value> {
    let init = args.first().and_then(value_to_int).unwrap_or(0);
    runtime_atomic("sync::AtomicI64", init)
}

pub(crate) fn with_atomic_i64<R>(value: &Value, f: impl FnOnce(&Arc<RtAtomic>) -> R) -> Option<R> {
    atomic_cell(value, "sync::AtomicI64").map(|cell| f(&cell))
}

pub(crate) fn builtin_atomic_i64_load(args: &[Value]) -> RuntimeResult<Value> {
    let n = args
        .first()
        .and_then(|v| with_atomic_i64(v, |a| a.load(Ordering::SeqCst)))
        .unwrap_or(0);
    Ok(Value::Int(n))
}

pub(crate) fn builtin_atomic_i64_store(args: &[Value]) -> RuntimeResult<Value> {
    let val = args.get(1).and_then(value_to_int).unwrap_or(0);
    if let Some(handle) = args.first() {
        let _ = with_atomic_i64(handle, |a| a.store(val, Ordering::SeqCst));
    }
    Ok(Value::Unit)
}

pub(crate) fn builtin_atomic_i64_fetch_add(args: &[Value]) -> RuntimeResult<Value> {
    let delta = args.get(1).and_then(value_to_int).unwrap_or(0);
    let prev = args
        .first()
        .and_then(|v| with_atomic_i64(v, |a| a.fetch_add(delta, Ordering::SeqCst)))
        .unwrap_or(0);
    Ok(Value::Int(prev))
}

pub(crate) fn builtin_atomic_i64_fetch_sub(args: &[Value]) -> RuntimeResult<Value> {
    let delta = args.get(1).and_then(value_to_int).unwrap_or(0);
    let prev = args
        .first()
        .and_then(|v| with_atomic_i64(v, |a| a.fetch_sub(delta, Ordering::SeqCst)))
        .unwrap_or(0);
    Ok(Value::Int(prev))
}

pub(crate) fn builtin_atomic_i64_cas(args: &[Value]) -> RuntimeResult<Value> {
    let current = args.get(1).and_then(value_to_int).unwrap_or(0);
    let new = args.get(2).and_then(value_to_int).unwrap_or(0);
    let ok = args
        .first()
        .and_then(|v| {
            with_atomic_i64(v, |a| {
                a.compare_exchange(current, new, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            })
        })
        .unwrap_or(false);
    Ok(Value::Bool(ok))
}

/// `AtomicI32::new(v)`: an i64 cell holding an i32, under a handle name of
/// its own so its arithmetic wraps at 32 bits.
pub(crate) fn builtin_atomic_i32_new(args: &[Value]) -> RuntimeResult<Value> {
    let init = args.first().and_then(value_to_int).unwrap_or(0);
    runtime_atomic("sync::AtomicI32", init)
}

fn with_atomic_i32<R>(value: &Value, f: impl FnOnce(&Arc<RtAtomic>) -> R) -> Option<R> {
    atomic_cell(value, "sync::AtomicI32").map(|cell| f(&cell))
}

pub(crate) fn builtin_atomic_i32_load(args: &[Value]) -> RuntimeResult<Value> {
    let n = args
        .first()
        .and_then(|v| with_atomic_i32(v, |a| a.load(Ordering::SeqCst)))
        .unwrap_or(0);
    Ok(Value::Int(n))
}

pub(crate) fn builtin_atomic_i32_store(args: &[Value]) -> RuntimeResult<Value> {
    let val = args.get(1).and_then(value_to_int).unwrap_or(0);
    if let Some(handle) = args.first() {
        let _ = with_atomic_i32(handle, |a| a.store(val, Ordering::SeqCst));
    }
    Ok(Value::Unit)
}

/// Applies `step` to the i32 the handle's cell holds, answering the prior
/// value.
fn atomic_i32_update(args: &[Value], step: impl Fn(i32, i32) -> i32) -> RuntimeResult<Value> {
    let delta = args.get(1).and_then(value_to_int).unwrap_or(0) as i32;
    let prev = args
        .first()
        .and_then(|v| {
            with_atomic_i32(v, |a| {
                a.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |cur| {
                    Some(i64::from(step(cur as i32, delta)))
                })
                .unwrap_or_else(|cur| cur)
            })
        })
        .unwrap_or(0);
    Ok(Value::Int(i64::from(prev as i32)))
}

pub(crate) fn builtin_atomic_i32_fetch_add(args: &[Value]) -> RuntimeResult<Value> {
    atomic_i32_update(args, i32::wrapping_add)
}

pub(crate) fn builtin_atomic_i32_fetch_sub(args: &[Value]) -> RuntimeResult<Value> {
    atomic_i32_update(args, i32::wrapping_sub)
}

pub(crate) fn builtin_atomic_i32_cas(args: &[Value]) -> RuntimeResult<Value> {
    let current = args.get(1).and_then(value_to_int).unwrap_or(0);
    let new = args.get(2).and_then(value_to_int).unwrap_or(0);
    let ok = args
        .first()
        .and_then(|v| {
            with_atomic_i32(v, |a| {
                a.compare_exchange(current, new, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            })
        })
        .unwrap_or(false);
    Ok(Value::Bool(ok))
}

pub(crate) fn builtin_atomic_bool_new(args: &[Value]) -> RuntimeResult<Value> {
    let init = matches!(args.first(), Some(Value::Bool(true)));
    runtime_atomic("sync::AtomicBool", i64::from(init))
}

pub(crate) fn with_atomic_bool<R>(value: &Value, f: impl FnOnce(&Arc<RtAtomic>) -> R) -> Option<R> {
    atomic_cell(value, "sync::AtomicBool").map(|cell| f(&cell))
}

pub(crate) fn builtin_atomic_bool_load(args: &[Value]) -> RuntimeResult<Value> {
    let v = args
        .first()
        .and_then(|v| with_atomic_bool(v, |a| a.load(Ordering::SeqCst) != 0))
        .unwrap_or(false);
    Ok(Value::Bool(v))
}

pub(crate) fn builtin_atomic_bool_store(args: &[Value]) -> RuntimeResult<Value> {
    let val = matches!(args.get(1), Some(Value::Bool(true)));
    if let Some(handle) = args.first() {
        let _ = with_atomic_bool(handle, |a| a.store(i64::from(val), Ordering::SeqCst));
    }
    Ok(Value::Unit)
}

pub(crate) fn builtin_atomic_bool_cas(args: &[Value]) -> RuntimeResult<Value> {
    let current = matches!(args.get(1), Some(Value::Bool(true)));
    let new = matches!(args.get(2), Some(Value::Bool(true)));
    let ok = args
        .first()
        .and_then(|v| {
            with_atomic_bool(v, |a| {
                a.compare_exchange(
                    i64::from(current),
                    i64::from(new),
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_ok()
            })
        })
        .unwrap_or(false);
    Ok(Value::Bool(ok))
}

/// The runtime's lock, which the VM and compiled bodies share: the VM value
/// holds one share of it.
pub(crate) struct RtMutex {
    handle: std::ptr::NonNull<gossamer_runtime::c_abi::mutex::GosMutex>,
}

// SAFETY: the handle names a runtime lock, built for use from every thread;
// the share this value holds is released once, on drop.
unsafe impl Send for RtMutex {}
// SAFETY: as above; shared access goes through the lock's own synchronisation.
unsafe impl Sync for RtMutex {}

impl RtMutex {
    fn new() -> Option<RtMutex> {
        let raw = gossamer_runtime::c_abi::mutex::gos_rt_mutex_new();
        std::ptr::NonNull::new(raw).map(|handle| RtMutex { handle })
    }

    /// Takes a share of the lock compiled code answered as `word`.
    pub(crate) fn adopt(word: i64) -> Option<RtMutex> {
        let handle =
            std::ptr::NonNull::new(word as usize as *mut gossamer_runtime::c_abi::mutex::GosMutex)?;
        // SAFETY: `word` is a live runtime lock a native body holds.
        unsafe { gossamer_runtime::c_abi::gos_rt_rc_retain(handle.as_ptr().cast()) };
        Some(RtMutex { handle })
    }

    /// The handle word compiled code receives for this lock.
    pub(crate) fn word(&self) -> i64 {
        self.handle.as_ptr() as usize as i64
    }

    fn lock(&self) -> &gossamer_runtime::c_abi::mutex::GosMutex {
        // SAFETY: the share this value holds keeps the lock alive.
        unsafe { self.handle.as_ref() }
    }
}

impl Drop for RtMutex {
    fn drop(&mut self) {
        // SAFETY: releases the one share `new` or `adopt` took.
        unsafe { gossamer_runtime::c_abi::gos_rt_rc_release(self.handle.as_ptr().cast()) };
    }
}

/// The VM value of a `sync::Mutex` over `lock`.
pub(crate) fn mutex_handle(lock: RtMutex) -> Value {
    crate::value::state_handle("sync::Mutex", "__mutex", Arc::new(lock))
}

pub(crate) fn builtin_mutex_new(_args: &[Value]) -> RuntimeResult<Value> {
    RtMutex::new()
        .map(mutex_handle)
        .ok_or_else(|| crate::value::RuntimeError::Panic("Mutex::new: out of memory".to_string()))
}

pub(crate) fn mutex_of(value: &Value) -> Option<Arc<RtMutex>> {
    crate::value::handle_state(value, "sync::Mutex", "__mutex")
}

/// Takes the mutex for the calling goroutine and answers the acquisition's
/// generation. A poisoned mutex is released again and the call panics.
fn take_mutex(cell: &RtMutex) -> RuntimeResult<i64> {
    use gossamer_runtime::c_abi::mutex;
    // A held mutex stays held on the browser build: the goroutine that
    // would unlock it has already run to completion.
    if !gossamer_runtime::platform::CAN_BLOCK && mutex::would_block(cell.lock()) {
        return Err(crate::value::RuntimeError::WouldNeverWake("Mutex::lock"));
    }
    match mutex::lock(cell.lock()) {
        Ok(generation) => Ok(generation),
        Err(mutex::LockFailure::Deadlock) => Err(crate::value::deadlock_error("Mutex::lock")),
        Err(mutex::LockFailure::Poisoned(cause)) => Err(crate::value::RuntimeError::Panic(
            mutex::poisoned_message(&cause),
        )),
    }
}

pub(crate) fn builtin_mutex_lock(args: &[Value]) -> RuntimeResult<Value> {
    if let Some(cell) = args.first().and_then(mutex_of) {
        take_mutex(&cell)?;
    }
    Ok(Value::Unit)
}

pub(crate) fn builtin_mutex_acquire(args: &[Value]) -> RuntimeResult<Value> {
    let Some(cell) = args.first().and_then(mutex_of) else {
        return Ok(Value::Int(0));
    };
    Ok(Value::Int(take_mutex(&cell)?))
}

pub(crate) fn builtin_mutex_unlock(args: &[Value]) -> RuntimeResult<Value> {
    if let Some(cell) = args.first().and_then(mutex_of)
        && !gossamer_runtime::c_abi::mutex::unlock(cell.lock())
    {
        return Err(crate::value::RuntimeError::Panic(
            gossamer_runtime::c_abi::mutex::NOT_HELD_MESSAGE.to_string(),
        ));
    }
    Ok(Value::Unit)
}

pub(crate) fn builtin_mutex_release(args: &[Value]) -> RuntimeResult<Value> {
    if let (Some(cell), Some(generation)) = (
        args.first().and_then(mutex_of),
        args.get(1).and_then(value_to_int),
    ) {
        gossamer_runtime::c_abi::mutex::release_generation(cell.lock(), generation);
    }
    Ok(Value::Unit)
}

thread_local! {
    /// This thread's lock waits, outermost first.
    static LOCK_WAITS: std::cell::RefCell<Vec<crate::vm::goroutine::ChannelWait>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// This thread's id in the runtime's lock records.
    static LOCK_THREAD_ID: u64 = {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    };
}

/// Registers this tier's threads with the runtime's lock: a thread a VM runs
/// on (the program's main thread, or a goroutine's) is a goroutine of its
/// own, and its waits count toward the VM's deadlock check. Any other thread
/// keeps the runtime's own handling.
pub(crate) fn register_lock_host() {
    use gossamer_runtime::c_abi::mutex::{ForeignLockHost, set_foreign_lock_host};
    set_foreign_lock_host(ForeignLockHost {
        thread_id: || crate::vm::vm_active_here().then(|| LOCK_THREAD_ID.with(|id| *id)),
        enter_wait: || {
            let wait = crate::vm::goroutine::ChannelWait::enter_ignoring_cancellation(
                "Mutex::lock",
                || {
                    crate::stdlib_builtins::context::deadline_pending()
                        || crate::stdlib_builtins::cohort::deadline_pending()
                },
            );
            wait.map(|wait| LOCK_WAITS.with(|waits| waits.borrow_mut().push(wait)))
                .is_some()
        },
        leave_wait: || {
            LOCK_WAITS.with(|waits| waits.borrow_mut().pop());
        },
        handoff: crate::vm::goroutine::adjust_pending_handoffs,
        unwinding_panic: crate::vm::run::unwinding_panic,
    });
}

pub(crate) fn builtin_once_new(_args: &[Value]) -> RuntimeResult<Value> {
    Ok(crate::value::state_handle(
        "sync::Once",
        "__once",
        Arc::new(parking_lot::Once::new()),
    ))
}

/// `Once::call(o, f)` - run `f` exactly once across all callers of the
/// handle. Native so the closure can be invoked through the interpreter
/// dispatcher; returns `true` on the call that executed the body, mirror
/// of the compiled `gos_rt_once_call`.
pub(crate) fn native_once_call(
    dispatch: &mut dyn NativeDispatch,
    args: &[Value],
) -> RuntimeResult<Value> {
    let Some(once) = args
        .first()
        .and_then(|v| crate::value::handle_state::<parking_lot::Once>(v, "sync::Once", "__once"))
    else {
        return Ok(Value::Bool(false));
    };
    let Some(f) = args.get(1).cloned() else {
        return Ok(Value::Bool(false));
    };
    let mut ran = false;
    let mut call_result: RuntimeResult<Value> = Ok(Value::Unit);
    once.call_once(|| {
        ran = true;
        call_result = dispatch.call_value(&f, Vec::new());
    });
    call_result?;
    Ok(Value::Bool(ran))
}

// ----------------------------------------------------------------------
// math
