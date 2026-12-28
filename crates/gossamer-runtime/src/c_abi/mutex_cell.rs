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
//! `Vec`, `Map`, or `Set` is carried by. Every write is made under the
//! cell's gate taken alone, so two goroutines never observe a half-written
//! update, and `update` holds it across the callback so a read-modify-write
//! cannot interleave with another one. `with`, whose callback cannot write,
//! shares the gate with other readers.
//!
//! `with` / `update` cross the C-ABI through the callable convention the
//! `iter::*` and `RwLock` combinators use: `env` is a heap blob whose
//! first word is the callable address, invoked as `f(env, value)`.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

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
    /// Whether the compiler found that no value of the guarded type can need
    /// cleanup when released, so freeing the cell only frees memory.
    frees_only_memory: AtomicBool,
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
struct CellHold<'a> {
    cell: &'a GosMutexCell,
    access: super::mutex::Access,
}

impl Drop for CellHold<'_> {
    fn drop(&mut self) {
        match self.access {
            super::mutex::Access::Exclusive => self.cell.gate.release(),
            super::mutex::Access::Shared => self.cell.gate.release_shared(),
        }
    }
}

impl GosMutexCell {
    /// Takes the gate alone for `what`, which a deadlock report names.
    fn hold(&self, what: &'static str) -> CellHold<'_> {
        self.hold_as(super::mutex::Access::Exclusive, what)
    }

    /// Takes the gate for `access`.
    fn hold_as(&self, access: super::mutex::Access, what: &'static str) -> CellHold<'_> {
        if self.gate.acquire_as(access, what).is_err() {
            crate::c_abi::panic::panic_text(&super::mutex::deadlock_message(what));
        }
        CellHold { cell: self, access }
    }

    /// The guarded word, read by a holder of the gate.
    ///
    /// # Safety
    ///
    /// The caller holds the gate, shared or alone. Every store to the word
    /// is made under the exclusive hold, so none runs while the caller reads.
    unsafe fn held_value(&self) -> i64 {
        // SAFETY: as above; the gate's acquire ordered the last store before
        // this read.
        unsafe { *self.inner.data_ptr() }
    }

    // The race detector's edges are kept only while it runs: the store a
    // release makes would otherwise be a write every holder contends for.
    fn record_acquire(&self) {
        if !crate::race::is_enabled() {
            return;
        }
        let from = self.last_release_gid.load(Ordering::Acquire);
        if from >= 0 {
            crate::race::record_sync(u32::try_from(from).unwrap_or(0), crate::race::current_gid());
        }
    }

    fn record_release(&self) {
        if !crate::race::is_enabled() {
            return;
        }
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
            frees_only_memory: AtomicBool::new(false),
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
        // not a state another goroutine is midway through. The callback
        // cannot write the value, so readers share it.
        let _hold = shared.hold_as(super::mutex::Access::Shared, "MutexCell::with");
        // SAFETY: the gate is held.
        let value = unsafe { shared.held_value() };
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
        // SAFETY: the gate is held.
        let current = unsafe { shared.held_value() };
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
/// `boxed` is a live `Vec` handle whose reference the caller hands over, which the
/// cell keeps.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_mutex_cell_box_new(
    boxed: *mut super::vec::GosVec,
) -> *mut GosMutexCell {
    ffi_entry!({
        // Every goroutine that reaches the cell reaches the value, so its
        // counts are atomic from the moment it is published.
        // SAFETY: as above.
        unsafe {
            super::vec::gos_rt_vec_mark_shared(boxed);
            guard_boxed_map(boxed);
        }
        super::rc::alloc_managed(GosMutexCell {
            inner: parking_lot::Mutex::new(boxed as i64),
            gate: super::mutex::LockGate::default(),
            last_release_gid: AtomicI64::new(-1),
            boxed: true,
            frees_only_memory: AtomicBool::new(false),
        })
    })
}

/// Marks a new boxed `MutexCell` whose guarded type, the compiler found, holds
/// nothing that needs cleanup when released: a type built only from numbers,
/// text, collections, and structs and enums of those. An empty map of such
/// values then keeps a pinned holder pinnable, as a map of strings does.
///
/// # Safety
///
/// `shared` is null or a handle `gos_rt_mutex_cell_box_new` answered.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_mutex_cell_frees_only_memory(shared: *mut GosMutexCell) {
    ffi_entry!({
        // SAFETY: `shared` is null or a live cell (this function's contract).
        if let Some(cell) = unsafe { shared.as_ref() } {
            cell.frees_only_memory.store(true, Ordering::Relaxed);
        }
    });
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
        // An update writes the cell's map without the map's own lock, so a
        // map is copied for the caller while the gate keeps updates out.
        {
            let _hold = shared.hold_as(super::mutex::Access::Shared, "MutexCell::get");
            // SAFETY: the gate is held.
            let boxed = unsafe { shared.held_value() } as *mut super::vec::GosVec;
            // SAFETY: the slot holds a live vector.
            if let Some(map) = unsafe { boxed_map(boxed) } {
                // SAFETY: `boxed` is live, and `map` its live first element.
                let copy = unsafe { copy_map_box(boxed, map) };
                shared.record_acquire();
                return copy;
            }
        }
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
/// `boxed` a live `Vec` whose reference the caller hands over.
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
        // SAFETY: `boxed` is a live vector (caller); the slot keeps the reference
        // the caller hands over, and every goroutine that reaches the cell
        // reaches the value.
        unsafe {
            super::vec::gos_rt_vec_mark_shared(boxed);
            guard_boxed_map(boxed);
        }
        let hold = shared.hold("MutexCell::set");
        let old = std::mem::replace(&mut *shared.inner.lock(), boxed as i64);
        shared.record_release();
        // SAFETY: `old` is the reference the slot held, released here, before the
        // lock, as in `gos_rt_mutex_cell_box_store_unlock`.
        unsafe { super::map::gos_rt_vec_free(old as *mut super::vec::GosVec) };
        drop(hold);
    });
}

/// A one-element box like `boxed` holding a copy of `map`, its element.
///
/// # Safety
///
/// `boxed` is a live map-element vector whose first element is `map`.
unsafe fn copy_map_box(
    boxed: *mut super::vec::GosVec,
    map: *const super::map::GosMap,
) -> *mut super::vec::GosVec {
    // SAFETY: `boxed` is live (this function's contract).
    let vec = unsafe { &*boxed };
    // SAFETY: `map` is a live map (this function's contract).
    let copy = unsafe { super::map::gos_rt_map_clone(map) };
    let out = super::vec::alloc_vec_with_capacity(vec.elem_bytes, vec.elem_kind, 1);
    if out.is_null() {
        return out;
    }
    // SAFETY: `out` is the vector just made, with room for one element.
    unsafe {
        super::vec::slot_write_word((*out).ptr.as_ptr(), copy.cast());
        (*out).len = 1;
    }
    out
}

/// Whether the cell at `payload` guards a value that can hold nothing with a
/// cleanup, whatever it is updated to: a plain value or a string, a map of
/// such values, or a vector of them. Releasing the cell then frees memory
/// alone, which a holder kept for the life of the program may skip.
///
/// # Safety
///
/// `payload` is a live counted node.
pub(crate) unsafe fn guards_no_cleanup(payload: *mut u8) -> bool {
    use super::vec::vec_elem_kind;
    // SAFETY: as this function's contract states.
    if !unsafe { super::rc::is_managed::<GosMutexCell>(payload) } {
        return false;
    }
    // SAFETY: a node `alloc_managed` built for a `GosMutexCell` holds one.
    let cell = unsafe { &*payload.cast::<GosMutexCell>() };
    if !cell.boxed || cell.frees_only_memory.load(Ordering::Relaxed) {
        return true;
    }
    let boxed = *cell.inner.lock() as *mut super::vec::GosVec;
    // SAFETY: the cell's slot holds a live one-element vector.
    if let Some(map) = unsafe { boxed_map(boxed) } {
        // SAFETY: the box keeps its map alive.
        return super::map::holds_no_cleanup(unsafe { &*map });
    }
    if boxed.is_null() {
        return true;
    }
    // SAFETY: the cell's slot holds a live vector.
    let held = unsafe { &*boxed };
    match held.elem_kind {
        vec_elem_kind::PRIMITIVE | vec_elem_kind::STRING => true,
        vec_elem_kind::VEC if held.len > 0 && !held.ptr.is_null() => {
            // SAFETY: a non-empty vector-element box holds a vector handle first.
            let inner = unsafe { held.ptr.cast::<usize>().read() };
            let inner = std::ptr::with_exposed_provenance::<super::vec::GosVec>(inner);
            // SAFETY: the box keeps the vector alive.
            !inner.is_null()
                && matches!(
                    unsafe { &*inner }.elem_kind,
                    vec_elem_kind::PRIMITIVE | vec_elem_kind::STRING
                )
        }
        _ => false,
    }
}

/// Marks the map `boxed` holds, if it holds one, as reached only through the
/// cell it is stored in.
///
/// # Safety
///
/// `boxed` is null or a live one-element vector the cell now keeps.
unsafe fn guard_boxed_map(boxed: *mut super::vec::GosVec) {
    // SAFETY: as this function's contract states.
    if let Some(map) = unsafe { boxed_map(boxed) } {
        // SAFETY: the cell keeps the box, whose map it hands out only as
        // copies.
        unsafe { super::map::mark_cell_guarded(map) };
    }
}

/// The map a boxed `MutexCell` guards, when its value is one.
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

/// Takes the lock of a `MutexCell` and passes the boxed value it guards, which
/// stays live until the unlock. The lock stays held until `gos_rt_mutex_cell_box_store_unlock` or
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
        // SAFETY: as this function's contract states.
        unsafe { lock_for_update(shared, true) }
    })
}

/// [`gos_rt_mutex_cell_box_lock`] for an update whose only write to a map of
/// plain values is the last thing it does that can panic: no journal is
/// kept, since a panic leaves nothing written to undo.
///
/// # Safety
///
/// As for [`gos_rt_mutex_cell_box_lock`].
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_mutex_cell_box_lock_write_last(
    shared: *mut GosMutexCell,
) -> *mut super::vec::GosVec {
    ffi_entry_passthrough!({
        // SAFETY: as this function's contract states.
        unsafe { lock_for_update(shared, false) }
    })
}

/// Takes `shared`'s lock for an update and answers its box, opening a
/// journal for a map value when `journal`.
///
/// # Safety
///
/// `shared` is null or a handle `gos_rt_mutex_cell_box_new` answered.
unsafe fn lock_for_update(shared: *mut GosMutexCell, journal: bool) -> *mut super::vec::GosVec {
    if shared.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: `shared` is a live handle (caller).
    let shared = unsafe { &*shared };
    // The hold outlives this call; one of the two releases below ends it.
    std::mem::forget(shared.hold("MutexCell::update"));
    // SAFETY: the gate is held.
    let boxed = unsafe { shared.held_value() } as *mut super::vec::GosVec;
    shared.record_acquire();
    // An update writes a guarded map in place, with a journal that puts it
    // back if the closure panics.
    // SAFETY: the slot holds a live vector.
    if let Some(map) = unsafe { boxed_map(boxed) } {
        // SAFETY: the map is the live value the cell guards, and the hold is
        // taken.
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

/// [`gos_rt_mutex_cell_box_lock`] for `with`, whose closure cannot write the
/// value: the lock is shared with other readers and no journal is kept;
/// `gos_rt_mutex_cell_box_unlock` gives the lock back.
///
/// # Safety
///
/// `shared` is null or a handle `gos_rt_mutex_cell_box_new` answered.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_mutex_cell_box_lock_read(
    shared: *mut GosMutexCell,
) -> *mut super::vec::GosVec {
    ffi_entry_passthrough!({
        if shared.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: `shared` is a live handle (caller).
        let shared = unsafe { &*shared };
        // The hold outlives this call; the unlock ends it. The closure cannot
        // write the value, so readers share it.
        std::mem::forget(shared.hold_as(super::mutex::Access::Shared, "MutexCell::with"));
        shared.record_acquire();
        // SAFETY: the gate is held.
        unsafe { shared.held_value() as *mut super::vec::GosVec }
    })
}

/// Stores `boxed` as the value a `MutexCell` guards and gives back the lock
/// `gos_rt_mutex_cell_box_lock` took.
///
/// # Safety
///
/// `shared` is null or a handle whose lock the caller holds through
/// `gos_rt_mutex_cell_box_lock`, and `boxed` a live `Vec` whose reference the
/// caller hands over.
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
        // The gate keeps every other writer out, so the slot still holds the
        // box the update began with.
        let old = *shared.inner.lock();
        // SAFETY: `old` is the live vector the update began with, and the hold
        // is still taken.
        let journaled = unsafe { boxed_map(old as *mut super::vec::GosVec) };
        // SAFETY: as above.
        let marked = journaled.is_some_and(|map| unsafe { super::map::journal::finish(map, true) });
        // The map stored may be a copy of the journaled one that shares its
        // table, as a closure answering the map it was given makes.
        let same_map = marked
            // SAFETY: `boxed` is the live vector the caller hands over.
            && match (journaled, unsafe { boxed_map(boxed) }) {
                (Some(before), Some(after)) => {
                    // SAFETY: both maps are live: the old box is freed below.
                    before == after || unsafe { super::map::journal::same_table(before, after) }
                }
                _ => false,
            };
        // `box_get` shares the box under the slot's lock alone, without the
        // gate, so the value is marked shared before the swap publishes it.
        // An update that wrote the cell's own map in place marked the values
        // it wrote; the rest were marked when the cell was made, and the box
        // itself is new.
        if same_map {
            // SAFETY: `boxed` is a live vector (caller).
            super::vec::vec_mark_header_shared(unsafe { &*boxed });
        } else {
            // SAFETY: `boxed` is a live vector (caller).
            unsafe { super::vec::gos_rt_vec_mark_shared(boxed) };
        }
        // SAFETY: `boxed` is the live vector the caller hands over.
        unsafe { guard_boxed_map(boxed) };
        // The slot's own lock is taken for the swap alone, so the old box is
        // never freed between a `box_get`'s read and its share.
        *shared.inner.lock() = boxed as i64;
        shared.record_release();
        // The old value is freed before the lock is released, so the next
        // update finds the new map's table unshared and doesn't copy it.
        // SAFETY: `old` is the reference the slot held, released here.
        unsafe { super::map::gos_rt_vec_free(old as *mut super::vec::GosVec) };
        // The caller's hold is the one `gos_rt_mutex_cell_box_lock` took.
        shared.gate.release();
    });
}

/// Keeps what an update wrote into the cell's own map in place and gives back
/// the lock `gos_rt_mutex_cell_box_lock` took. `_boxed` is the box the update
/// wrote, which here is the cell's own, so nothing is stored.
///
/// # Safety
///
/// `shared` is null or a handle whose lock the caller holds through
/// `gos_rt_mutex_cell_box_lock`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_mutex_cell_box_commit_unlock(
    shared: *mut GosMutexCell,
    _boxed: *mut super::vec::GosVec,
) {
    ffi_entry!({
        if shared.is_null() {
            return;
        }
        // SAFETY: `shared` is a live handle (caller).
        let shared = unsafe { &*shared };
        // SAFETY: the gate is held.
        let boxed = unsafe { shared.held_value() } as *mut super::vec::GosVec;
        // SAFETY: the slot holds a live vector, and the hold is still taken.
        let marked = unsafe { boxed_map(boxed) }
            .is_some_and(|map| unsafe { super::map::journal::finish(map, true) });
        // The values the update wrote are shared before the lock is given
        // back; an update the journal did not record marks the whole value.
        if !marked {
            // SAFETY: as above.
            unsafe { super::vec::gos_rt_vec_mark_shared(boxed) };
        }
        shared.record_release();
        // The caller's hold is the one `gos_rt_mutex_cell_box_lock` took.
        shared.gate.release();
    });
}

/// Gives back the lock `gos_rt_mutex_cell_box_lock` or
/// `gos_rt_mutex_cell_box_lock_read` took, storing nothing.
///
/// # Safety
///
/// `shared` is null or a handle whose lock the caller holds through one of
/// those two.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_mutex_cell_box_unlock(shared: *mut GosMutexCell) {
    ffi_entry!({
        if shared.is_null() {
            return;
        }
        // SAFETY: `shared` is a live handle (caller).
        let shared = unsafe { &*shared };
        // A shared hold excludes an exclusive one, so the gate's state tells
        // a `with` reader's hold from an update's.
        if !shared.gate.is_exclusive() {
            shared.gate.release_shared();
            return;
        }
        // SAFETY: the gate is held.
        let boxed = unsafe { shared.held_value() } as *mut super::vec::GosVec;
        // Nothing is stored: what the update wrote into the guarded map is
        // put back.
        // SAFETY: the slot holds a live vector, and the hold is still taken.
        if let Some(map) = unsafe { boxed_map(boxed) } {
            // SAFETY: as above.
            unsafe { super::map::journal::finish(map, false) };
        }
        // The caller's hold is the one `gos_rt_mutex_cell_box_lock` took.
        shared.gate.release();
    });
}
