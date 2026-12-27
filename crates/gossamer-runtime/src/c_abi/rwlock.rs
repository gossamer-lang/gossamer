#![allow(clippy::missing_safety_doc)]

//! Runtime support for `std::sync::RwLock` - a reader-writer lock
//! guarding a single `i64` value. The handle is the payload of a counted
//! heap node with no counted children: compiled tiers carry the pointer as
//! an `i64`, retain it for each holder (a binding, a closure environment, a
//! field, a goroutine), and release it when the holder ends, so the lock is
//! freed with its last share. The MIR receiver-kind dispatch tags
//! constructor results `sync::RwLock` so method calls route to the helpers
//! below.
//!
//! `with_read` / `with_write` cross the C-ABI through the shared
//! callable convention used by the `iter::*` / `option::*` / `Once`
//! combinators: `env` is a heap blob whose first word is the callable
//! address; the body is invoked as `f(env, value)`. `with_read` reads the
//! guarded value under the shared lock, releases it, and returns the
//! callback's result for that value; `with_write` runs the callback under
//! the exclusive lock, stores its return value back, and returns it.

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
        // sound to call under strict provenance; a bare integer
        // transmute at the call site would carry none.
        Some(std::ptr::with_exposed_provenance::<()>(addr))
    }
}

/// The guarded `i64`, stored as the payload of a counted node.
///
/// The lock is a goroutine-level reader-writer lock: a goroutine that has to
/// wait parks, giving its worker back to the scheduler, so a callback that
/// blocks while holding the lock never stalls the goroutines that would let
/// it finish. A thread that is not a goroutine waits on a condvar.
pub struct GosRwLock {
    state: parking_lot::Mutex<RwState>,
    /// Signalled on release for a waiting thread that is not a goroutine.
    released: parking_lot::Condvar,
    /// Whether the value is a one-element `Vec` the lock keeps alive, rather
    /// than an integer.
    boxed: bool,
}

impl Drop for GosRwLock {
    fn drop(&mut self) {
        if self.boxed {
            let value = self.state.get_mut().value;
            // SAFETY: the lock's last reference is going, and with it the
            // reference to the boxed value the lock kept.
            unsafe { super::map::gos_rt_vec_free(value as *mut super::vec::GosVec) };
        }
    }
}

struct RwState {
    value: i64,
    readers: usize,
    writer: bool,
    /// Goroutines parked waiting for the lock, in arrival order.
    parked: std::collections::VecDeque<crate::sched::Gid>,
}

impl RwState {
    fn can_read(&self) -> bool {
        !self.writer
    }

    fn can_write(&self) -> bool {
        !self.writer && self.readers == 0
    }
}

super::rc::managed_handle!(GosRwLock);

/// The access a holder of the lock has, given back when it is dropped -
/// including when a callback run under the lock panics.
struct Held<'a> {
    lock: &'a GosRwLock,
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
        // Every parked goroutine re-checks the lock, so a writer that cannot
        // proceed yet parks again rather than being skipped for good.
        let waiters: Vec<crate::sched::Gid> = state.parked.drain(..).collect();
        drop(state);
        for gid in waiters {
            crate::sched_global::unpark(gid);
        }
        self.lock.released.notify_all();
    }
}

/// Takes `lock` for shared or exclusive access, waiting until it is free.
fn acquire(lock: &GosRwLock, exclusive: bool) -> Held<'_> {
    let free = |state: &RwState| {
        if exclusive {
            state.can_write()
        } else {
            state.can_read()
        }
    };
    let take = |state: &mut RwState| {
        if exclusive {
            state.writer = true;
        } else {
            state.readers += 1;
        }
    };
    if gossamer_coro::in_goroutine() {
        loop {
            let mut state = lock.state.lock();
            if free(&state) {
                take(&mut state);
                return Held { lock, exclusive };
            }
            let mut guard = Some(state);
            crate::sched_global::park(crate::sched::ParkReason::Sync, |parker| {
                if let Some(state) = guard.as_mut() {
                    state.parked.push_back(parker.gid);
                }
                drop(guard.take());
            });
        }
    }
    let mut state = lock.state.lock();
    if free(&state) {
        take(&mut state);
        return Held { lock, exclusive };
    }
    drop(state);
    // `main` waiting on a lock is waiting on the program's goroutines, so a
    // lock no goroutine left can release is a deadlock rather than a hang.
    let addr = std::ptr::from_ref(lock) as usize;
    crate::sched_global::main_waits_on(
        "RwLock",
        std::sync::Arc::new(move || {
            // SAFETY: the lock outlives this wait, which `main` ends with
            // `end_main_wait` before `acquire` returns.
            let lock = unsafe { &*(addr as *const GosRwLock) };
            let state = lock.state.lock();
            if exclusive {
                !state.can_write()
            } else {
                !state.can_read()
            }
        }),
    );
    let mut state = lock.state.lock();
    while !free(&state) {
        lock.released.wait(&mut state);
    }
    take(&mut state);
    // `main` stops waiting before its own hold can be seen, so a deadlock
    // check never reads the lock `main` now holds as the one it waits for.
    crate::sched_global::end_main_wait();
    drop(state);
    Held { lock, exclusive }
}

/// Runs the callable `env` names on `value`, or answers `value` when there
/// is none.
///
/// # Safety
///
/// `env` is null or a live closure environment of the one-argument
/// value-thunk shape.
unsafe fn call_guard(env: *const u8, value: i64) -> i64 {
    // SAFETY: `env` is this function's argument, as `env_fn_addr` requires.
    match unsafe { env_fn_addr(env) } {
        Some(addr) => {
            // SAFETY: `addr` is the callable the closure lowering stored, and a one-argument
            // closure lowers to the `fn(env, i64) -> i64` value-thunk shape.
            let f: GuardFn = unsafe { std::mem::transmute(addr) };
            // SAFETY: `f` is that callable, whose environment `env` is live for the call.
            unsafe { f(env, value) }
        }
        None => value,
    }
}

/// Allocate a `sync::RwLock` guarding `value`, as a counted node holding one
/// share for the caller.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_rwlock_new(value: i64) -> *mut GosRwLock {
    ffi_entry!({
        super::rc::alloc_managed(GosRwLock {
            state: parking_lot::Mutex::new(RwState {
                value,
                readers: 0,
                writer: false,
                parked: std::collections::VecDeque::new(),
            }),
            released: parking_lot::Condvar::new(),
            boxed: false,
        })
    })
}

/// `lock.get()` - read the guarded value under a shared lock.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_rwlock_get(lock: *mut GosRwLock) -> i64 {
    ffi_entry!({
        if lock.is_null() {
            return 0;
        }
        // SAFETY: `lock` is a handle from compiled code, checked non-null above and live for the whole call.
        let lock = unsafe { &*lock };
        let _held = acquire(lock, false);
        lock.state.lock().value
    })
}

/// `lock.set(value)` - overwrite the guarded value under an
/// exclusive lock.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_rwlock_set(lock: *mut GosRwLock, value: i64) {
    ffi_entry!({
        if lock.is_null() {
            return;
        }
        // SAFETY: `lock` is a handle from compiled code, checked non-null above and live for the whole call.
        let lock = unsafe { &*lock };
        let _held = acquire(lock, true);
        lock.state.lock().value = value;
    });
}

/// `sync::RwLock::with_read(lock, f)` - read the value under the shared lock,
/// then return `f(value)` with the lock released; the guarded value is
/// unchanged.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_rwlock_with_read(
    lock: *mut GosRwLock,
    env: *const u8,
) -> i64 {
    ffi_entry_passthrough!({
        if lock.is_null() {
            return 0;
        }
        // SAFETY: `lock` is a handle from compiled code, checked non-null above and live for the whole call.
        let lock = unsafe { &*lock };
        let value = {
            let _held = acquire(lock, false);
            lock.state.lock().value
        };
        // SAFETY: `env` is this shim's argument, a live closure environment or null (C-ABI
        // contract).
        unsafe { call_guard(env, value) }
    })
}

/// `sync::RwLock::with_write(lock, f)` - run `f(value)` under an
/// exclusive lock, store the returned value back, and return it.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_rwlock_with_write(
    lock: *mut GosRwLock,
    env: *const u8,
) -> i64 {
    ffi_entry_passthrough!({
        if lock.is_null() {
            return 0;
        }
        // SAFETY: `lock` is a handle from compiled code, checked non-null above and live for the whole call.
        let lock = unsafe { &*lock };
        let _held = acquire(lock, true);
        let current = lock.state.lock().value;
        // SAFETY: `env` is this shim's argument, a live closure environment or null (C-ABI
        // contract).
        let next = unsafe { call_guard(env, current) };
        lock.state.lock().value = next;
        next
    })
}

// An `RwLock<T>` whose value is not an integer keeps the value boxed in a
// one-element `Vec<T>`. `with_read` and `with_write` take the lock in one call
// and release it in another, with the program's closure running between, so a
// panic in the closure releases the lock through the unlock a `defer` runs,
// and a write the closure made to a map is undone there.

/// The map a boxed value is, when it is one.
///
/// # Safety
///
/// `boxed` is null or a live one-element vector.
unsafe fn boxed_map(boxed: *mut super::vec::GosVec) -> Option<*const super::map::GosMap> {
    if boxed.is_null() {
        return None;
    }
    // SAFETY: `boxed` is a live vector (this function's contract).
    let vec = unsafe { &*boxed };
    if vec.elem_kind != super::vec::vec_elem_kind::MAP || vec.len < 1 || vec.ptr.is_null() {
        return None;
    }
    // SAFETY: a non-empty map-element vector holds a map handle in its first word.
    let map = unsafe { vec.ptr.cast::<usize>().read() };
    let map = std::ptr::with_exposed_provenance::<super::map::GosMap>(map);
    (!map.is_null()).then_some(map)
}

/// Releases the access an earlier `acquire` took and did not release.
fn release(lock: &GosRwLock, exclusive: bool) {
    drop(Held { lock, exclusive });
}

/// The vector a boxed lock's value is in.
fn boxed_value(lock: &GosRwLock) -> *mut super::vec::GosVec {
    lock.state.lock().value as *mut super::vec::GosVec
}

/// Replaces a boxed lock's value with `boxed`, which the lock keeps, and
/// answers the vector it replaced.
fn replace_boxed(lock: &GosRwLock, boxed: *mut super::vec::GosVec) -> *mut super::vec::GosVec {
    // SAFETY: `boxed` is a live vector (callers' contract); every goroutine
    // that reaches the lock reaches the value, so its counts become atomic.
    unsafe { super::vec::gos_rt_vec_mark_shared(boxed) };
    swap_boxed(lock, boxed)
}

/// Replaces a boxed lock's value with `boxed`, which the lock keeps, and
/// returns the vector it replaced. The caller marks `boxed` shared before
/// the lock is released.
fn swap_boxed(lock: &GosRwLock, boxed: *mut super::vec::GosVec) -> *mut super::vec::GosVec {
    std::mem::replace(&mut lock.state.lock().value, boxed as i64) as *mut super::vec::GosVec
}

/// `RwLock::new(value)` for a value boxed in the one-element vector `boxed`,
/// which the lock keeps.
///
/// # Safety
///
/// `boxed` is a live `Vec` whose reference the caller passes to the lock.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_rwlock_box_new(boxed: *mut super::vec::GosVec) -> *mut GosRwLock {
    ffi_entry!({
        // SAFETY: as this function's contract states.
        unsafe { super::vec::gos_rt_vec_mark_shared(boxed) };
        super::rc::alloc_managed(GosRwLock {
            state: parking_lot::Mutex::new(RwState {
                value: boxed as i64,
                readers: 0,
                writer: false,
                parked: std::collections::VecDeque::new(),
            }),
            released: parking_lot::Condvar::new(),
            boxed: true,
        })
    })
}

/// `lock.read()` for a boxed lock: the vector the value is in, read under the
/// shared lock, as a new reference the caller releases.
///
/// # Safety
///
/// `lock` is null or a handle `gos_rt_rwlock_box_new` returned.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_rwlock_box_get(
    lock: *mut GosRwLock,
) -> *mut super::vec::GosVec {
    ffi_entry_passthrough!({
        if lock.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: `lock` is a live handle (caller).
        let lock = unsafe { &*lock };
        let _held = acquire(lock, false);
        let boxed = boxed_value(lock);
        // SAFETY: the lock keeps `boxed` alive while it is held.
        unsafe { super::vec::gos_rt_vec_retain(boxed) };
        boxed
    })
}

/// `lock.write(value)` for a boxed lock: stores `boxed`, which the lock keeps,
/// under the exclusive lock.
///
/// # Safety
///
/// `lock` is null or a handle `gos_rt_rwlock_box_new` returned, and `boxed` a
/// live `Vec` whose reference the caller passes to the lock.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_rwlock_box_set(
    lock: *mut GosRwLock,
    boxed: *mut super::vec::GosVec,
) {
    ffi_entry_passthrough!({
        if lock.is_null() {
            return;
        }
        // SAFETY: `lock` is a live handle (caller).
        let lock = unsafe { &*lock };
        let held = acquire(lock, true);
        let old = replace_boxed(lock, boxed);
        // SAFETY: `old` was the lock's value; freed before the lock is released
        // so the next holder finds no other map using its table.
        unsafe { super::map::gos_rt_vec_free(old) };
        drop(held);
    });
}

/// Takes the shared lock and returns the vector the value is in, which stays
/// alive until `gos_rt_rwlock_box_read_unlock` releases the lock.
///
/// # Safety
///
/// `lock` is null or a handle `gos_rt_rwlock_box_new` returned.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_rwlock_box_read_lock(
    lock: *mut GosRwLock,
) -> *mut super::vec::GosVec {
    ffi_entry_passthrough!({
        if lock.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: `lock` is a live handle (caller).
        let lock = unsafe { &*lock };
        std::mem::forget(acquire(lock, false));
        boxed_value(lock)
    })
}

/// Releases the shared lock `gos_rt_rwlock_box_read_lock` took.
///
/// # Safety
///
/// `lock` is null or a handle whose shared lock the caller took through
/// `gos_rt_rwlock_box_read_lock`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_rwlock_box_read_unlock(lock: *mut GosRwLock) {
    ffi_entry!({
        if lock.is_null() {
            return;
        }
        // SAFETY: `lock` is a live handle (caller).
        release(unsafe { &*lock }, false);
    });
}

/// Takes the exclusive lock and returns the vector the value is in, which
/// stays alive until `gos_rt_rwlock_box_store_unlock` or
/// `gos_rt_rwlock_box_write_unlock` releases the lock. Writes to a map value
/// are recorded, so the unlock can undo them.
///
/// # Safety
///
/// `lock` is null or a handle `gos_rt_rwlock_box_new` returned.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_rwlock_box_write_lock(
    lock: *mut GosRwLock,
) -> *mut super::vec::GosVec {
    ffi_entry_passthrough!({
        // SAFETY: as this function's contract states.
        unsafe { write_lock(lock, true) }
    })
}

/// [`gos_rt_rwlock_box_write_lock`] for a `with_write` whose only write to a
/// map of plain values is the last thing it does that can panic: no journal
/// is kept, since a panic leaves nothing written to undo.
///
/// # Safety
///
/// As for [`gos_rt_rwlock_box_write_lock`].
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_rwlock_box_write_lock_write_last(
    lock: *mut GosRwLock,
) -> *mut super::vec::GosVec {
    ffi_entry_passthrough!({
        // SAFETY: as this function's contract states.
        unsafe { write_lock(lock, false) }
    })
}

/// Takes `lock` exclusively and answers its box, opening a journal for a map
/// value when `journal`.
///
/// # Safety
///
/// `lock` is null or a handle `gos_rt_rwlock_box_new` returned.
unsafe fn write_lock(lock: *mut GosRwLock, journal: bool) -> *mut super::vec::GosVec {
    if lock.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: `lock` is a live handle (caller).
    let lock = unsafe { &*lock };
    std::mem::forget(acquire(lock, true));
    let boxed = boxed_value(lock);
    // SAFETY: the lock keeps `boxed` alive and is held exclusively.
    if let Some(map) = unsafe { boxed_map(boxed) } {
        // SAFETY: the map is the lock's value, and the lock is held.
        unsafe {
            if journal {
                super::map::journal::begin(map);
            } else {
                super::map::journal::hold(map);
            }
        }
    }
    boxed
}

/// Stores `boxed`, which the lock keeps, and releases the exclusive lock
/// `gos_rt_rwlock_box_write_lock` took.
///
/// # Safety
///
/// `lock` is null or a handle whose exclusive lock the caller took through
/// `gos_rt_rwlock_box_write_lock`, and `boxed` a live `Vec` whose reference
/// the caller passes to the lock.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_rwlock_box_store_unlock(
    lock: *mut GosRwLock,
    boxed: *mut super::vec::GosVec,
) {
    ffi_entry!({
        if lock.is_null() {
            return;
        }
        // SAFETY: `lock` is a live handle (caller).
        let lock = unsafe { &*lock };
        let old = swap_boxed(lock, boxed);
        // SAFETY: `old` is the value the write began with, and the lock is held.
        let journaled = unsafe { boxed_map(old) };
        // SAFETY: as above.
        let marked = journaled.is_some_and(|map| unsafe { super::map::journal::finish(map, true) });
        // The value is marked shared before the lock that publishes it is
        // released. A write that changed the lock's own map in place marked
        // the values it wrote; the rest were marked when they were stored.
        // SAFETY: `boxed` is a live vector (caller).
        let same_map = marked
            && match (journaled, unsafe { boxed_map(boxed) }) {
                (Some(before), Some(after)) => {
                    // SAFETY: both maps are live: the old box is freed below.
                    before == after || unsafe { super::map::journal::same_table(before, after) }
                }
                _ => false,
            };
        // Readers share the box itself, which is new.
        if same_map {
            // SAFETY: as above.
            super::vec::vec_mark_header_shared(unsafe { &*boxed });
        } else {
            // SAFETY: as above.
            unsafe { super::vec::gos_rt_vec_mark_shared(boxed) };
        }
        // SAFETY: `old` was the lock's value; freed before the lock is released
        // so the next holder finds no other map using its table.
        unsafe { super::map::gos_rt_vec_free(old) };
        release(lock, true);
    });
}

/// Keeps what a write made to the lock's own map in place and releases the
/// exclusive lock `gos_rt_rwlock_box_write_lock` took, storing nothing.
/// `_boxed` is the vector that lock call returned, which the lock already
/// keeps; the VM, whose values are copies, stores it instead.
///
/// # Safety
///
/// `lock` is null or a handle whose exclusive lock the caller took through
/// `gos_rt_rwlock_box_write_lock`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_rwlock_box_commit_unlock(
    lock: *mut GosRwLock,
    _boxed: *mut super::vec::GosVec,
) {
    ffi_entry!({
        if lock.is_null() {
            return;
        }
        // SAFETY: `lock` is a live handle (caller).
        let lock = unsafe { &*lock };
        let boxed = boxed_value(lock);
        // SAFETY: the lock keeps `boxed` alive and is held exclusively.
        let marked = unsafe { boxed_map(boxed) }
            .is_some_and(|map| unsafe { super::map::journal::finish(map, true) });
        // The values the write changed are marked shared before the lock is
        // released; a write the journal did not record marks the whole value.
        if !marked {
            // SAFETY: as above.
            unsafe { super::vec::gos_rt_vec_mark_shared(boxed) };
        }
        release(lock, true);
    });
}

/// Releases the exclusive lock `gos_rt_rwlock_box_write_lock` took, storing
/// nothing and undoing any write made to a map value.
///
/// # Safety
///
/// `lock` is null or a handle whose exclusive lock the caller took through
/// `gos_rt_rwlock_box_write_lock`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_rwlock_box_write_unlock(lock: *mut GosRwLock) {
    ffi_entry!({
        if lock.is_null() {
            return;
        }
        // SAFETY: `lock` is a live handle (caller).
        let lock = unsafe { &*lock };
        // SAFETY: the lock keeps its value alive and is held exclusively.
        if let Some(map) = unsafe { boxed_map(boxed_value(lock)) } {
            // SAFETY: as above.
            unsafe { super::map::journal::finish(map, false) };
        }
        release(lock, true);
    });
}
