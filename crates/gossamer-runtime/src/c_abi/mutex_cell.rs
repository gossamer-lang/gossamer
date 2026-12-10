#![allow(clippy::missing_safety_doc)]

//! Runtime support for `std::sync::MutexCell` - a value one goroutine
//! publishes and any number reach under a lock.
//!
//! The handle is a counted managed node; compiled tiers carry the pointer as
//! an `i64`, and the MIR receiver-kind dispatch tags a constructor result
//! `sync::MutexCell` so method calls route here. When its last reference
//! goes, it gives back its share of a boxed value.
//!
//! The guarded payload is one word: a scalar, or the handle a `String`,
//! `Vec`, `Map`, or `Set` is carried by. Every read and every write goes
//! through the same `parking_lot::Mutex`, so two goroutines never observe
//! a half-written update, and `update` holds the lock across the callback
//! so a read-modify-write cannot interleave with another one.
//!
//! `with` / `update` cross the C-ABI through the callable convention the
//! `iter::*` and `RwLock` combinators use: `env` is a heap blob whose
//! first word is the callable address, invoked as `f(env, value)`.

use std::sync::atomic::{AtomicI64, Ordering};

/// `fn(env, value) -> result` - the one-argument value-thunk shape
/// shared with the `MapFn` callbacks in `combinator.rs`.
type GuardFn = unsafe extern "C-unwind" fn(env: *const u8, value: i64) -> i64;

/// Callable address stored at `env[0]`, or `None` for a null/zero env.
///
/// # Safety
///
/// `env` is null or a live closure environment, whose first word is the
/// closure's entry address.
unsafe fn env_fn_addr(env: *const u8) -> Option<*const ()> {
    if env.is_null() {
        return None;
    }
    // SAFETY: `env` is a live closure blob whose first word is the
    // callable address (codegen invariant shared with the combinator
    // and `iter::*` families).
    let addr = unsafe { (env.cast::<usize>()).read() };
    if addr == 0 {
        None
    } else {
        // Recover the address's exposed provenance so the pointer is
        // sound to call under strict provenance.
        Some(std::ptr::with_exposed_provenance::<()>(addr))
    }
}

/// Opaque heap handle wrapping the guarded payload word.
pub struct GosMutexCell {
    /// The guarded word. Its lock is held only for a read or a store, never
    /// while the program's code runs.
    inner: parking_lot::Mutex<i64>,
    /// The hold a write, an update, or a `with` keeps across the program's
    /// closure. It parks a waiting goroutine instead of blocking its thread,
    /// so a holder that parks on I/O, a channel, or a timer lets the others
    /// on its worker run.
    gate: super::mutex::LockGate,
    /// Goroutine that most recently published an update, so the race
    /// detector records a happens-before edge into the next reader.
    last_release_gid: AtomicI64,
    /// Whether the guarded word is a boxed value (a `Vec` holding it) the
    /// cell holds a share of, rather than a scalar.
    boxed: bool,
}

impl Drop for GosMutexCell {
    fn drop(&mut self) {
        if self.boxed {
            let value = *self.inner.get_mut();
            // SAFETY: the cell's last reference is going, and the share of
            // the boxed value it held goes with it.
            unsafe { super::map::gos_rt_vec_free(value as *mut super::vec::GosVec) };
        }
    }
}

super::rc::managed_handle!(GosMutexCell);

/// A taken [`GosMutexCell`] gate, given back when it goes, a panic unwinding
/// through the holder included.
struct CellHold<'a>(&'a GosMutexCell);

impl Drop for CellHold<'_> {
    fn drop(&mut self) {
        self.0.gate.release();
    }
}

impl GosMutexCell {
    /// Takes the gate for `what`, which a deadlock report names.
    fn hold(&self, what: &'static str) -> CellHold<'_> {
        if self.gate.acquire(what).is_err() {
            crate::c_abi::panic::panic_text(&super::mutex::deadlock_message(what));
        }
        CellHold(self)
    }

    fn record_acquire(&self) {
        let from = self.last_release_gid.load(Ordering::Acquire);
        if from >= 0 {
            crate::race::record_sync(u32::try_from(from).unwrap_or(0), crate::race::current_gid());
        }
    }

    fn record_release(&self) {
        self.last_release_gid
            .store(i64::from(crate::race::current_gid()), Ordering::Release);
    }
}

/// Allocate a `sync::MutexCell` holding `value`.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_mutex_cell_new(value: i64) -> *mut GosMutexCell {
    ffi_entry!({
        super::rc::alloc_managed(GosMutexCell {
            inner: parking_lot::Mutex::new(value),
            gate: super::mutex::LockGate::default(),
            last_release_gid: AtomicI64::new(-1),
            boxed: false,
        })
    })
}

/// `shared.get()` - the guarded value, read under the lock.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_mutex_cell_get(shared: *mut GosMutexCell) -> i64 {
    ffi_entry!({
        if shared.is_null() {
            return 0;
        }
        // SAFETY: `shared` is a handle from compiled code, checked non-null above and live for the whole call.
        let shared = unsafe { &*shared };
        let value = *shared.inner.lock();
        shared.record_acquire();
        value
    })
}

/// `shared.set(value)` - replace the guarded value under the lock.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_mutex_cell_set(shared: *mut GosMutexCell, value: i64) {
    ffi_entry_passthrough!({
        if shared.is_null() {
            return;
        }
        // SAFETY: `shared` is a handle from compiled code, checked non-null above and live for the whole call.
        let shared = unsafe { &*shared };
        let _hold = shared.hold("MutexCell::set");
        *shared.inner.lock() = value;
        shared.record_release();
    });
}

/// `shared.with(f)` - run `f(value)` under the lock and answer its
/// result. The guarded value is unchanged.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_mutex_cell_with(
    shared: *mut GosMutexCell,
    env: *const u8,
) -> i64 {
    ffi_entry_passthrough!({
        if shared.is_null() {
            return 0;
        }
        // SAFETY: `shared` is a handle from compiled code, checked non-null above and live for the whole call.
        let shared = unsafe { &*shared };
        // The hold spans the callback: a reader must see one whole value,
        // not a state another goroutine is midway through.
        let _hold = shared.hold("MutexCell::with");
        let value = *shared.inner.lock();
        shared.record_acquire();
        // SAFETY: `env` is this shim's argument, as `env_fn_addr` requires (C-ABI contract).
        match unsafe { env_fn_addr(env) } {
            Some(addr) => {
                // SAFETY: `addr` is the callable the closure lowering stored, and a one-argument
                // closure lowers to the `fn(env, i64) -> i64` value-thunk shape.
                let f: GuardFn = unsafe { std::mem::transmute(addr) };
                // SAFETY: `f` is that callable, whose environment `env` is live for the call (C-ABI
                // contract).
                unsafe { f(env, value) }
            }
            None => value,
        }
    })
}

/// `shared.update(f)` - run `f(value)` under the lock, store what it
/// answers, and return that. The lock spans the read and the write, so
/// two goroutines updating at once cannot lose one another's work.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_mutex_cell_update(
    shared: *mut GosMutexCell,
    env: *const u8,
) -> i64 {
    ffi_entry_passthrough!({
        if shared.is_null() {
            return 0;
        }
        // SAFETY: `shared` is a handle from compiled code, checked non-null above and live for the whole call.
        let shared = unsafe { &*shared };
        let hold = shared.hold("MutexCell::update");
        let current = *shared.inner.lock();
        shared.record_acquire();
        // SAFETY: `env` is this shim's argument, as `env_fn_addr` requires (C-ABI contract).
        let next = match unsafe { env_fn_addr(env) } {
            Some(addr) => {
                // SAFETY: `addr` is the callable the closure lowering stored, and a one-argument
                // closure lowers to the `fn(env, i64) -> i64` value-thunk shape.
                let f: GuardFn = unsafe { std::mem::transmute(addr) };
                // SAFETY: `f` is that callable, whose environment `env` is live for the call (C-ABI
                // contract).
                unsafe { f(env, current) }
            }
            None => current,
        };
        *shared.inner.lock() = next;
        shared.record_release();
        drop(hold);
        next
    })
}

// A `MutexCell<T>` whose value is wider than a word guards the one-element
// `Vec<T>` the value is boxed in, holding a share of it: a read answers a
// share of its own, and a write releases the share of the vector it
// replaces. An update takes the lock in one call and gives it back in
// another, with the program's own code between, so a panic there leaves the
// guarded vector as it was and the release that runs while it unwinds frees
// the lock without storing anything.

/// `MutexCell::new(value)` for a value boxed in the one-element vector `boxed`.
///
/// # Safety
///
/// `boxed` is a live `Vec` handle the caller keeps its own share of.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_mutex_cell_box_new(
    boxed: *mut super::vec::GosVec,
) -> *mut GosMutexCell {
    ffi_entry!({
        // SAFETY: `boxed` is a live vector (caller); the slot takes a share.
        unsafe { super::vec::gos_rt_vec_retain(boxed) };
        // Every goroutine that reaches the cell reaches the value, so its
        // counts are atomic from the moment it is published.
        // SAFETY: as above.
        unsafe { super::vec::gos_rt_vec_mark_shared(boxed) };
        super::rc::alloc_managed(GosMutexCell {
            inner: parking_lot::Mutex::new(boxed as i64),
            gate: super::mutex::LockGate::default(),
            last_release_gid: AtomicI64::new(-1),
            boxed: true,
        })
    })
}

/// The boxed value a `MutexCell` guards, as a share of its own.
///
/// # Safety
///
/// `shared` is null or a handle `gos_rt_mutex_cell_box_new` answered.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_mutex_cell_box_get(
    shared: *mut GosMutexCell,
) -> *mut super::vec::GosVec {
    ffi_entry!({
        if shared.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: `shared` is a live handle (caller).
        let shared = unsafe { &*shared };
        let guard = shared.inner.lock();
        let boxed = *guard as *mut super::vec::GosVec;
        // SAFETY: the slot holds a live vector, shared with the caller here.
        unsafe { super::vec::gos_rt_vec_retain(boxed) };
        drop(guard);
        shared.record_acquire();
        boxed
    })
}

/// Replaces the boxed value a `MutexCell` guards with `boxed`.
///
/// # Safety
///
/// `shared` is null or a handle `gos_rt_mutex_cell_box_new` answered, and
/// `boxed` a live `Vec` the caller keeps its own share of.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_mutex_cell_box_set(
    shared: *mut GosMutexCell,
    boxed: *mut super::vec::GosVec,
) {
    ffi_entry_passthrough!({
        if shared.is_null() {
            return;
        }
        // SAFETY: `shared` is a live handle (caller).
        let shared = unsafe { &*shared };
        // SAFETY: `boxed` is a live vector (caller); the slot takes a share,
        // and every goroutine that reaches the cell reaches the value.
        unsafe {
            super::vec::gos_rt_vec_retain(boxed);
            super::vec::gos_rt_vec_mark_shared(boxed);
        }
        let hold = shared.hold("MutexCell::set");
        let old = std::mem::replace(&mut *shared.inner.lock(), boxed as i64);
        drop(hold);
        shared.record_release();
        // SAFETY: `old` is the share the slot held, given up here.
        unsafe { super::map::gos_rt_vec_free(old as *mut super::vec::GosVec) };
    });
}

/// Takes the lock of a `MutexCell` and answers a share of the boxed value it
/// guards. The lock stays held until `gos_rt_mutex_cell_box_store_unlock` or
/// `gos_rt_mutex_cell_box_unlock`.
///
/// # Safety
///
/// `shared` is null or a handle `gos_rt_mutex_cell_box_new` answered.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_mutex_cell_box_lock(
    shared: *mut GosMutexCell,
) -> *mut super::vec::GosVec {
    ffi_entry_passthrough!({
        if shared.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: `shared` is a live handle (caller).
        let shared = unsafe { &*shared };
        // The hold outlives this call; one of the two releases below ends it.
        std::mem::forget(shared.hold("MutexCell::update"));
        let boxed = *shared.inner.lock() as *mut super::vec::GosVec;
        // SAFETY: the slot holds a live vector, shared with the caller here.
        unsafe { super::vec::gos_rt_vec_retain(boxed) };
        shared.record_acquire();
        boxed
    })
}

/// Stores `boxed` as the value a `MutexCell` guards and gives back the lock
/// `gos_rt_mutex_cell_box_lock` took.
///
/// # Safety
///
/// `shared` is null or a handle whose lock the caller holds through
/// `gos_rt_mutex_cell_box_lock`, and `boxed` a live `Vec` the caller keeps its
/// own share of.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_mutex_cell_box_store_unlock(
    shared: *mut GosMutexCell,
    boxed: *mut super::vec::GosVec,
) {
    ffi_entry!({
        if shared.is_null() {
            return;
        }
        // SAFETY: `shared` is a live handle (caller).
        let shared = unsafe { &*shared };
        // SAFETY: `boxed` is a live vector (caller); the slot takes a share,
        // and the value is marked shared before the lock that publishes it is
        // given back, so the old value's release below and another
        // goroutine's next update count the children both reach atomically.
        unsafe {
            super::vec::gos_rt_vec_retain(boxed);
            super::vec::gos_rt_vec_mark_shared(boxed);
        }
        let old = std::mem::replace(&mut *shared.inner.lock(), boxed as i64);
        shared.record_release();
        // The caller's hold is the one `gos_rt_mutex_cell_box_lock` took.
        shared.gate.release();
        // SAFETY: `old` is the share the slot held, given up here.
        unsafe { super::map::gos_rt_vec_free(old as *mut super::vec::GosVec) };
    });
}

/// Gives back the lock `gos_rt_mutex_cell_box_lock` took, storing nothing.
///
/// # Safety
///
/// `shared` is null or a handle whose lock the caller holds through
/// `gos_rt_mutex_cell_box_lock`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_mutex_cell_box_unlock(shared: *mut GosMutexCell) {
    ffi_entry!({
        if shared.is_null() {
            return;
        }
        // SAFETY: `shared` is a live handle (caller).
        let shared = unsafe { &*shared };
        // The caller's hold is the one `gos_rt_mutex_cell_box_lock` took.
        shared.gate.release();
    });
}
