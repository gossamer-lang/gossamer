#![allow(clippy::missing_safety_doc)]
#![allow(missing_docs)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::wildcard_imports)]

use std::ffi::c_char;

use super::*;
use crate::c_abi::vec::vec_elem_kind;

// ---------------------------------------------------------------
// Deque / Queue / Stack - a `GosVec` of elements plus the index of
// the front one, so a FIFO pop is O(1) amortised. The element store
// is the same one `Vec<T>` uses, so an element of any type - a
// scalar, a `String`, a nested container, an inline struct or tuple -
// is held, owned, and released exactly as a `Vec<T>` element is.
// ---------------------------------------------------------------

/// A deque's element storage and the index its live range starts at.
#[repr(C)]
pub struct GosDeque {
    vec: *mut GosVec,
    head: i64,
    /// Owners beyond the first: a closure environment sharing the deque with
    /// the frame that built it. The deque is freed when the last one lets go.
    extra_holders: std::sync::atomic::AtomicU32,
}

/// A deque's operations for the walks over every container kind.
pub(crate) const DEQUE_OPS: crate::c_abi::kind_ops::KindOps = crate::c_abi::kind_ops::KindOps {
    // SAFETY: the walks pass a live deque handle (`KindOps`).
    clone: |handle| unsafe { gos_rt_deque_clone(handle.cast()).cast() },
    // SAFETY: the walks pass a live deque handle (`KindOps`).
    free: |handle| unsafe { gos_rt_deque_free(handle.cast()) },
    // SAFETY: the walks pass a live deque handle (`KindOps`).
    mark_shared: Some(|handle| unsafe { deque_mark_shared(handle.cast()) }),
};

/// Boxes a deque over `vec` as a runtime handle, or places it in the
/// innermost open region, counted by the leak ledger until
/// [`gos_rt_deque_free`] or the region's pop reclaims it.
fn deque_handle(vec: *mut GosVec) -> *mut GosDeque {
    crate::c_abi::kind_ops::register(crate::c_abi::kind_ops::Kind::Deque, DEQUE_OPS);
    crate::c_abi::ledger::deque_inc();
    crate::c_abi::rc::region_alloc_handle(
        GosDeque {
            vec,
            head: 0,
            extra_holders: std::sync::atomic::AtomicU32::new(0),
        },
        finalize_region_deque,
    )
    .unwrap_or_else(|deque| Box::into_raw(Box::new(deque)))
}

/// Releases the store of a deque its region placed.
///
/// # Safety
///
/// `p` is a deque `deque_handle` placed in a region, finalized once, at its
/// pop.
unsafe fn finalize_region_deque(p: *mut u8) {
    let d = p.cast::<GosDeque>();
    // SAFETY: `d` is the live deque this finalizer was registered for.
    unsafe { deque_compact(d) };
    crate::c_abi::ledger::deque_dec();
    // SAFETY: as above.
    let store = unsafe { (*d).vec };
    if !store.is_null() {
        // SAFETY: the store is the vec the deque owned, released with it.
        unsafe { crate::c_abi::map::gos_rt_vec_free(store) };
    }
}

fn deque_alloc(elem_bytes: i32, elem_kind: u8) -> *mut GosDeque {
    let bytes = if elem_bytes > 0 { elem_bytes } else { 8 };
    let vec = crate::c_abi::vec::gos_rt_vec_new_typed(bytes as u32, elem_kind);
    deque_handle(vec)
}

/// Number of live elements: everything from the front index to the end of
/// the element store.
unsafe fn deque_live_len(d: *const GosDeque) -> i64 {
    if d.is_null() {
        return 0;
    }
    // SAFETY: `d` is non-null (checked above), and this `unsafe fn`'s caller passes a live deque.
    let deque = unsafe { &*d };
    if deque.vec.is_null() {
        return 0;
    }
    // SAFETY: a live deque's non-null store is the live `GosVec` it owns, and `vec` is non-null
    // (checked above).
    (unsafe { &*deque.vec }.len - deque.head).max(0)
}

/// Moves the live range down to index zero. Every operation that reads or
/// writes the element store through the `Vec` ABI runs this first, so that
/// ABI only ever sees a store whose elements start where it expects them.
unsafe fn deque_compact(d: *mut GosDeque) {
    if d.is_null() {
        return;
    }
    // SAFETY: `d` is non-null (checked above), and this `unsafe fn`'s caller passes a live deque
    // not otherwise accessed during the call.
    let deque = unsafe { &mut *d };
    if deque.head <= 0 || deque.vec.is_null() {
        return;
    }
    // SAFETY: a live deque's non-null store is the live `GosVec` it owns, and `vec` is non-null
    // (checked above).
    let vec = unsafe { &mut *deque.vec };
    let live = (vec.len - deque.head).max(0);
    let stride = vec.elem_bytes as usize;
    if live > 0 && !vec.ptr.is_null() && stride > 0 {
        let base = vec.ptr.as_ptr();
        // SAFETY: `head` is below `len`, so the `live` elements from `head` lie inside the
        // buffer, and `ptr::copy` allows the overlap with their destination.
        unsafe {
            std::ptr::copy(
                base.add(deque.head as usize * stride),
                base,
                live as usize * stride,
            );
        }
    }
    vec.len = live;
    deque.head = 0;
}

/// Moves the live range down when the dead prefix has grown to half the
/// store, leaving it in place otherwise.
unsafe fn deque_compact_dead_prefix(d: *mut GosDeque) {
    if d.is_null() {
        return;
    }
    // SAFETY: `d` is non-null (checked above), and this `unsafe fn`'s caller passes a live deque.
    let deque = unsafe { &*d };
    if deque.head <= 0 || deque.vec.is_null() {
        return;
    }
    // SAFETY: a live deque's non-null store is the live `GosVec` it owns, and `vec` is non-null
    // (checked above).
    let len = unsafe { &*deque.vec }.len;
    if deque.head.saturating_mul(2) >= len {
        // SAFETY: this `unsafe fn`'s caller passes `d` live; non-null, checked above.
        unsafe { deque_compact(d) };
    }
}

/// The element store, with its live range starting at index zero: the shape
/// every `Vec` entry point - rendering, ownership metadata, deep-free -
/// reads.
///
/// # Safety
/// `d` is a live `GosDeque` or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_deque_vec(d: *mut GosDeque) -> *mut GosVec {
    ffi_entry!({
        if d.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: `d` is this shim's argument, live for the call (C-ABI contract); non-null,
        // checked above.
        unsafe { deque_compact(d) };
        // SAFETY: `d` is a handle from compiled code, checked non-null above and live for the whole call.
        unsafe { &*d }.vec
    })
}

/// Create a new empty deque whose elements are one word wide.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_deque_new() -> *mut GosDeque {
    ffi_entry!({ deque_alloc(8, vec_elem_kind::PRIMITIVE) })
}

/// Create a new empty deque holding elements of `elem_bytes` bytes, owned
/// per `elem_kind` (the `Vec` element-kind tags).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_deque_new_typed(elem_bytes: i32, elem_kind: u8) -> *mut GosDeque {
    ffi_entry!({ deque_alloc(elem_bytes, elem_kind) })
}

/// Create a deque from a `Vec`, preserving iteration order. The deque takes
/// its own copy, retaining whatever each element owns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_deque_from_vec(v: *const GosVec) -> *mut GosDeque {
    ffi_entry!({
        let vec = if v.is_null() {
            crate::c_abi::vec::gos_rt_vec_new_typed(8u32, vec_elem_kind::PRIMITIVE)
        } else {
            // SAFETY: `v` is this shim's argument, live for the call (C-ABI contract).
            unsafe { crate::c_abi::vec::vec_word_copy(v) }
        };
        deque_handle(vec)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_deque_from_vec_i64(v: *const GosVec) -> *mut GosDeque {
    // SAFETY: `v` is this shim's argument, live for the call (C-ABI contract) or null, which
    // `gos_rt_deque_from_vec` accepts.
    unsafe { gos_rt_deque_from_vec(v) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_queue_new() -> *mut GosDeque {
    gos_rt_deque_new()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_queue_from_vec_i64(v: *const GosVec) -> *mut GosDeque {
    // SAFETY: `v` is this shim's argument, live for the call (C-ABI contract) or null, which
    // `gos_rt_deque_from_vec` accepts.
    unsafe { gos_rt_deque_from_vec(v) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_stack_new() -> *mut GosDeque {
    gos_rt_deque_new()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_stack_from_vec_i64(v: *const GosVec) -> *mut GosDeque {
    // SAFETY: `v` is this shim's argument, live for the call (C-ABI contract) or null, which
    // `gos_rt_deque_from_vec` accepts.
    unsafe { gos_rt_deque_from_vec(v) }
}

/// Appends the one-word element `value` to the back.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_deque_push_back(d: *mut GosDeque, value: i64) {
    ffi_entry!({
        let word = value;
        // SAFETY: `d` is this shim's argument, null or live for the call (C-ABI contract), which
        // `deque_push_back_slot` accepts; a wider element takes `gos_rt_deque_push_back_wide`, so
        // `word` covers the store's width.
        unsafe { deque_push_back_slot(d, std::ptr::addr_of!(word).cast()) };
    });
}

/// Appends a float to the back, stored as its bit pattern: a one-word slot
/// holds the bits, and the read on the way out reinterprets them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_deque_push_back_f64(d: *mut GosDeque, value: f64) {
    ffi_entry!({
        let word = value.to_bits() as i64;
        // SAFETY: `d` is this shim's argument, null or live for the call (C-ABI contract), which
        // `deque_push_back_slot` accepts, and `word` covers a float store's one-word width.
        unsafe { deque_push_back_slot(d, std::ptr::addr_of!(word).cast()) };
    });
}

/// Appends the element whose slots `elem` addresses to the back. The width
/// and ownership of those slots come from the element store's header, so a
/// multi-slot struct, tuple, or array is copied in whole.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_deque_push_back_wide(d: *mut GosDeque, elem: *const u8) {
    // SAFETY: `d`, `elem` are this shim's arguments, live for the call (C-ABI contract) or null,
    // which `deque_push_back_slot` accepts.
    ffi_entry!({ unsafe { deque_push_back_slot(d, elem) } });
}

unsafe fn deque_push_back_slot(d: *mut GosDeque, elem: *const u8) {
    if d.is_null() || elem.is_null() {
        return;
    }
    // The store grows at its end, which is past the live range wherever that
    // range begins, so a dead prefix does not stand in the way of a push. It
    // is reclaimed on the same terms a pop reclaims it, which is what keeps
    // a queue drained and refilled from moving its contents each time.
    // SAFETY: this `unsafe fn`'s caller passes `d` live; non-null, checked above.
    unsafe { deque_compact_dead_prefix(d) };
    // SAFETY: `d` is non-null (checked above), and this `unsafe fn`'s caller passes a live deque
    // not otherwise accessed during the call.
    let deque = unsafe { &mut *d };
    if deque.vec.is_null() {
        deque.vec = crate::c_abi::vec::gos_rt_vec_new_typed(8u32, vec_elem_kind::PRIMITIVE);
    }
    // SAFETY: the store is non-null (made above if absent), and this `unsafe fn`'s caller passes
    // `elem` addressing one element of its width.
    unsafe { crate::c_abi::vec::gos_rt_vec_push(deque.vec, elem) };
}

/// Prepends the one-word element `value` to the front.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_deque_push_front(d: *mut GosDeque, value: i64) {
    ffi_entry!({
        let word = value;
        // SAFETY: `d` is this shim's argument, null or live for the call (C-ABI contract), which
        // `deque_push_front_slot` accepts; a wider element takes `gos_rt_deque_push_front_wide`,
        // so `word` covers the store's width.
        unsafe { deque_push_front_slot(d, std::ptr::addr_of!(word).cast()) };
    });
}

/// Prepends a float to the front, stored as its bit pattern.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_deque_push_front_f64(d: *mut GosDeque, value: f64) {
    ffi_entry!({
        let word = value.to_bits() as i64;
        // SAFETY: `d` is this shim's argument, null or live for the call (C-ABI contract), which
        // `deque_push_front_slot` accepts, and `word` covers a float store's one-word width.
        unsafe { deque_push_front_slot(d, std::ptr::addr_of!(word).cast()) };
    });
}

/// Prepends the element whose slots `elem` addresses to the front.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_deque_push_front_wide(d: *mut GosDeque, elem: *const u8) {
    // SAFETY: `d`, `elem` are this shim's arguments, live for the call (C-ABI contract) or null,
    // which `deque_push_front_slot` accepts.
    ffi_entry!({ unsafe { deque_push_front_slot(d, elem) } });
}

unsafe fn deque_push_front_slot(d: *mut GosDeque, elem: *const u8) {
    if d.is_null() || elem.is_null() {
        return;
    }
    // SAFETY: this `unsafe fn`'s caller passes `d` live; non-null, checked above.
    unsafe { deque_compact(d) };
    // SAFETY: `d` is non-null (checked above), and this `unsafe fn`'s caller passes a live deque
    // not otherwise accessed during the call.
    let deque = unsafe { &mut *d };
    if deque.vec.is_null() {
        deque.vec = crate::c_abi::vec::gos_rt_vec_new_typed(8u32, vec_elem_kind::PRIMITIVE);
    }
    // Push at the back to grow the store by one element's worth of storage
    // (with the ownership the element kind asks for), then rotate that
    // element down to index zero.
    // SAFETY: the store is non-null (made above if absent), and this `unsafe fn`'s caller passes
    // `elem` addressing one element of its width.
    unsafe { crate::c_abi::vec::gos_rt_vec_push(deque.vec, elem) };
    // SAFETY: the store is non-null (made above if absent) and owned by this deque.
    let vec = unsafe { &mut *deque.vec };
    let stride = vec.elem_bytes as usize;
    if vec.len <= 1 || vec.ptr.is_null() || stride == 0 {
        return;
    }
    let base = vec.ptr.as_ptr();
    let mut scratch = vec![0u8; stride];
    // SAFETY: the store holds `len` elements of `stride` bytes, `len` at least two (checked
    // above), so every window lies inside it; `scratch` is this function's own buffer and
    // `ptr::copy` allows the overlap.
    unsafe {
        std::ptr::copy_nonoverlapping(
            base.add((vec.len as usize - 1) * stride),
            scratch.as_mut_ptr(),
            stride,
        );
        std::ptr::copy(base, base.add(stride), (vec.len as usize - 1) * stride);
        std::ptr::copy_nonoverlapping(scratch.as_ptr(), base, stride);
    }
}

/// The element at `idx` of the live range as the `Option` payload word the
/// caller owns: the value itself for a one-word element, a counted copy of the
/// slot block for a wider one, readable however the container is used next. A
/// `shared` read leaves the deque its element.
unsafe fn deque_payload_at(d: *const GosDeque, idx: i64, shared: bool) -> Option<i64> {
    if d.is_null() {
        return None;
    }
    // SAFETY: `d` is non-null (checked above), and this `unsafe fn`'s caller passes a live deque.
    let deque = unsafe { &*d };
    if deque.vec.is_null() {
        return None;
    }
    // SAFETY: a live deque's non-null store is the live `GosVec` it owns, and `vec` is non-null
    // (checked above).
    let vec = unsafe { &*deque.vec };
    let at = deque.head + idx;
    if at < 0 || at >= vec.len {
        return None;
    }
    Some(if shared {
        // SAFETY: `at` is in `[0, len)` (checked above).
        unsafe { crate::c_abi::vec::vec_elem_shared_payload_word(vec, at) }
    } else {
        // SAFETY: `at` is in `[0, len)` (checked above).
        unsafe { crate::c_abi::vec::vec_elem_owned_payload_word(vec, at) }
    })
}

/// Removes and returns the front element as `Option<T>` packed into i128
/// (disc=0 `Some`, disc=1 `None`). The payload of a multi-slot element is
/// the address of its slots, which stay readable until the next mutation.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_deque_pop_front(d: *mut GosDeque) -> i128 {
    ffi_entry!({
        // A wide element's payload is a copy of its slots rather than an
        // address into the store, so the live range may start anywhere and
        // the dead prefix is reclaimed only once it is half the store. Every
        // element then moves at most once per halving, which is what makes a
        // drain cost its own length rather than its length squared.
        // SAFETY: `d` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `deque_compact_dead_prefix` accepts.
        unsafe { deque_compact_dead_prefix(d) };
        // SAFETY: `d` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `deque_payload_at` accepts.
        match unsafe { deque_payload_at(d, 0, false) } {
            Some(word) => {
                // SAFETY: `d` is non-null (`deque_payload_at` answered `Some`) and live for the
                // call (C-ABI contract).
                unsafe { &mut *d }.head += 1;
                gos_rt_result_new(0, word)
            }
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// Removes and returns the back element as `Option<T>` packed into i128.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_deque_pop_back(d: *mut GosDeque) -> i128 {
    ffi_entry!({
        // SAFETY: `d` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `deque_live_len` accepts.
        let len = unsafe { deque_live_len(d) };
        if len <= 0 {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `d` is this shim's argument, null or live for the call (C-ABI contract), which
        // `deque_payload_at` accepts.
        match unsafe { deque_payload_at(d, len - 1, false) } {
            Some(word) => {
                // SAFETY: `d` is non-null with a non-null store (`deque_payload_at` answered
                // `Some`), live for the call (C-ABI contract).
                let vec = unsafe { &mut *(*d).vec };
                vec.len -= 1;
                gos_rt_result_new(0, word)
            }
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// Address of the live element at `idx` from the front, or null when there
/// is none.
unsafe fn deque_elem_ptr(d: *const GosDeque, idx: i64) -> *mut u8 {
    if d.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: `d` is non-null (checked above), and this `unsafe fn`'s caller passes a live deque.
    let deque = unsafe { &*d };
    if deque.vec.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: a live deque's non-null store is the live `GosVec` it owns, and `vec` is non-null
    // (checked above).
    let vec = unsafe { &*deque.vec };
    let at = deque.head + idx;
    if at < 0 || at >= vec.len || vec.ptr.is_null() || vec.elem_bytes == 0 {
        return std::ptr::null_mut();
    }
    // SAFETY: `at` is in `[0, len)` (checked above), so the offset stays inside the buffer.
    unsafe { vec.ptr.add((at as usize) * (vec.elem_bytes as usize)) }
}

/// `pop_front` whose element the caller already owns storage for: the front
/// element's slots move into `out` and the answer is the `Option`
/// discriminant (0 written, 1 empty).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_deque_pop_front_into(d: *mut GosDeque, out: *mut u8) -> i64 {
    ffi_entry!({
        if out.is_null() {
            return 1;
        }
        // SAFETY: `d` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `deque_compact_dead_prefix` accepts.
        unsafe { deque_compact_dead_prefix(d) };
        // SAFETY: `d` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `deque_elem_ptr` accepts.
        let src = unsafe { deque_elem_ptr(d, 0) };
        if src.is_null() {
            return 1;
        }
        // SAFETY: `d` and its store are non-null (`deque_elem_ptr` answered an element) and live
        // for the call (C-ABI contract).
        let stride = unsafe { &*(*d).vec }.elem_bytes as usize;
        // SAFETY: `src` addresses one element of `stride` bytes, and `out` is non-null (checked
        // above) with room for one (C-ABI contract).
        unsafe { crate::c_abi::string::copy_small_bytes(src, out, stride) };
        // SAFETY: `d` is non-null (`deque_elem_ptr` answered an element) and live for the call
        // (C-ABI contract).
        unsafe { &mut *d }.head += 1;
        0
    })
}

/// `pop_back` whose element the caller already owns storage for: the back
/// element's slots move into `out` and the answer is the `Option`
/// discriminant (0 written, 1 empty).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_deque_pop_back_into(d: *mut GosDeque, out: *mut u8) -> i64 {
    ffi_entry!({
        if out.is_null() {
            return 1;
        }
        // SAFETY: `d` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `deque_live_len` accepts.
        let len = unsafe { deque_live_len(d) };
        // SAFETY: `d` is this shim's argument, null or live for the call (C-ABI contract), which
        // `deque_elem_ptr` accepts.
        let src = unsafe { deque_elem_ptr(d, len - 1) };
        if src.is_null() {
            return 1;
        }
        // SAFETY: `d` and its store are non-null (`deque_elem_ptr` answered an element) and live
        // for the call (C-ABI contract).
        let vec = unsafe { &mut *(*d).vec };
        // SAFETY: `src` addresses the last element of the store's width, and `out` is non-null
        // (checked above) with room for one (C-ABI contract).
        unsafe { crate::c_abi::string::copy_small_bytes(src, out, vec.elem_bytes as usize) };
        vec.len -= 1;
        0
    })
}

/// Returns the front element as `Option<T>` without removing it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_deque_peek_front(d: *const GosDeque) -> i128 {
    ffi_entry!({
        // SAFETY: `d` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `deque_payload_at` accepts.
        match unsafe { deque_payload_at(d, 0, true) } {
            Some(word) => gos_rt_result_new(0, word),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// Returns the back element as `Option<T>` without removing it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_deque_peek_back(d: *const GosDeque) -> i128 {
    ffi_entry!({
        // SAFETY: `d` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `deque_live_len` accepts.
        let len = unsafe { deque_live_len(d) };
        if len <= 0 {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `d` is this shim's argument, null or live for the call (C-ABI contract), which
        // `deque_payload_at` accepts.
        match unsafe { deque_payload_at(d, len - 1, true) } {
            Some(word) => gos_rt_result_new(0, word),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// Return the number of elements in the deque.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_deque_len(d: *const GosDeque) -> i64 {
    // SAFETY: `d` is this shim's argument, live for the call (C-ABI contract) or null, which
    // `deque_live_len` accepts.
    ffi_entry!({ unsafe { deque_live_len(d) } })
}

/// Return 1 if the deque is empty, 0 otherwise.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_deque_is_empty(d: *const GosDeque) -> i32 {
    // SAFETY: `d` is this shim's argument, live for the call (C-ABI contract) or null, which
    // `deque_live_len` accepts.
    ffi_entry!({ i32::from(unsafe { deque_live_len(d) } <= 0) })
}

/// Remove all elements from the deque, releasing whatever they own.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_deque_clear(d: *mut GosDeque) {
    ffi_entry!({
        if d.is_null() {
            return;
        }
        // SAFETY: `d` is this shim's argument, live for the call (C-ABI contract); non-null,
        // checked above.
        unsafe { deque_compact(d) };
        // SAFETY: `d` is a handle from compiled code, checked non-null above and live for the whole call.
        let deque = unsafe { &mut *d };
        if !deque.vec.is_null() {
            // SAFETY: a live deque's non-null store is the live `GosVec` it owns, and it is
            // non-null (checked above).
            unsafe { crate::c_abi::vec::gos_rt_vec_truncate(deque.vec, 0) };
        }
    });
}

/// Renders `owner [a, b, c]` over the front-to-back order, reading each
/// element through `tags` - the one text form every tier prints for these
/// containers.
unsafe fn deque_format_with(d: *mut GosDeque, owner: &str, tags: *const u8) -> *mut c_char {
    let text = if tags.is_null() {
        // SAFETY: this `unsafe fn`'s caller passes `d` null or live, which `deque_format_words`
        // accepts.
        unsafe { deque_format_words(d, owner) }
    } else {
        // SAFETY: `tags` is non-null (checked above) and, per this `unsafe fn`'s caller, the
        // deque's element descriptor.
        let stream = unsafe { crate::c_abi::desc_format::DescStream::new(tags) };
        // SAFETY: this `unsafe fn`'s caller passes `d` null or live and `tags` its element
        // descriptor, which `deque_format_at` reads from index zero.
        unsafe { deque_format_at(d, owner, stream, 0) }
    };
    crate::c_abi::string::alloc_cstring(text.as_bytes())
}

/// `owner [1, 2]` over one-word integer elements.
unsafe fn deque_format_words(d: *mut GosDeque, owner: &str) -> String {
    let mut out = String::from(owner);
    out.push_str(" [");
    // SAFETY: this `unsafe fn`'s caller passes `d` live or null, which `gos_rt_deque_vec`
    // accepts.
    let vec = unsafe { gos_rt_deque_vec(d) };
    if !vec.is_null() {
        // SAFETY: `vec` is the deque's non-null store (checked above), live while the deque is.
        let store = unsafe { &*vec };
        for i in 0..store.len.max(0) {
            if i > 0 {
                out.push_str(", ");
            }
            // SAFETY: `i` counts below the store's length.
            out.push_str(&crate::builtins::format_int(unsafe {
                crate::c_abi::vec::vec_elem_load_i64(store, i)
            }));
        }
    }
    out.push(']');
    out
}

/// `owner [a, b]` reading each element at `elem_desc` in `tags`, so a
/// container nested in another shape renders through the same stream the
/// shape around it is being read from.
///
/// # Safety
/// `d` is a live deque handle and `elem_desc` indexes `tags`.
pub(crate) unsafe fn deque_format_at(
    d: *mut GosDeque,
    owner: &str,
    tags: crate::c_abi::desc_format::DescStream,
    elem_desc: usize,
) -> String {
    let mut out = String::from(owner);
    out.push_str(" [");
    // SAFETY: this `unsafe fn`'s caller passes `d` live or null, which `gos_rt_deque_vec`
    // accepts.
    let vec = unsafe { gos_rt_deque_vec(d) };
    if !vec.is_null() {
        // SAFETY: `vec` is the deque's non-null store (checked above), live while the deque is.
        let store = unsafe { &*vec };
        let stride = store.elem_bytes as usize;
        for i in 0..store.len.max(0) {
            if i > 0 {
                out.push_str(", ");
            }
            // SAFETY: `i` counts below the store's length, so the offset stays inside the buffer.
            let slot = unsafe { store.ptr.add((i as usize) * stride) };
            let mut cursor = elem_desc;
            // SAFETY: `slot` addresses an element laid out as the descriptor at `elem_desc` names
            // (this `unsafe fn`'s contract).
            unsafe {
                crate::c_abi::desc_format::render_desc_value(&mut out, slot, tags, &mut cursor);
            };
        }
    }
    out.push(']');
    out
}

/// Format a `Deque` of one-word integer elements for `{}` / `{:?}`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_deque_format(d: *mut GosDeque) -> *mut c_char {
    ffi_entry_passthrough!({
        // SAFETY: `d` is this shim's argument, null or live for the call (C-ABI contract), and
        // the null descriptor selects the word rendering.
        unsafe { deque_format_with(d, "Deque", std::ptr::null()) }
    })
}

/// Format a `Queue` of one-word integer elements for `{}` / `{:?}`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_queue_format(d: *mut GosDeque) -> *mut c_char {
    ffi_entry_passthrough!({
        // SAFETY: `d` is this shim's argument, null or live for the call (C-ABI contract), and
        // the null descriptor selects the word rendering.
        unsafe { deque_format_with(d, "Queue", std::ptr::null()) }
    })
}

/// Format a `Stack` of one-word integer elements for `{}` / `{:?}`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_stack_format(d: *mut GosDeque) -> *mut c_char {
    ffi_entry_passthrough!({
        // SAFETY: `d` is this shim's argument, null or live for the call (C-ABI contract), and
        // the null descriptor selects the word rendering.
        unsafe { deque_format_with(d, "Stack", std::ptr::null()) }
    })
}

/// Format a `Deque` whose elements are described by `tags`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_deque_format_desc(
    d: *mut GosDeque,
    tags: *const u8,
) -> *mut c_char {
    ffi_entry_passthrough!({
        // SAFETY: `d` is this shim's argument, null or live for the call, and `tags` null or its
        // element descriptor (C-ABI contract).
        unsafe { deque_format_with(d, "Deque", tags) }
    })
}

/// Format a `Queue` whose elements are described by `tags`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_queue_format_desc(
    d: *mut GosDeque,
    tags: *const u8,
) -> *mut c_char {
    ffi_entry_passthrough!({
        // SAFETY: `d` is this shim's argument, null or live for the call, and `tags` null or its
        // element descriptor (C-ABI contract).
        unsafe { deque_format_with(d, "Queue", tags) }
    })
}

/// Format a `Stack` whose elements are described by `tags`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_stack_format_desc(
    d: *mut GosDeque,
    tags: *const u8,
) -> *mut c_char {
    ffi_entry_passthrough!({
        // SAFETY: `d` is this shim's argument, null or live for the call, and `tags` null or its
        // element descriptor (C-ABI contract).
        unsafe { deque_format_with(d, "Stack", tags) }
    })
}

/// Release the deque and whatever its live elements own.
/// A deque with its own element store, so a binding taken from another
/// leaves that one untouched. `Queue` and `Stack` are the same header and
/// clone through here.
///
/// # Safety
/// `d` is a live `GosDeque` or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_deque_clone(d: *mut GosDeque) -> *mut GosDeque {
    ffi_entry!({
        if d.is_null() {
            return gos_rt_deque_new();
        }
        // Compacting first puts the live range at index zero, which is the
        // shape `gos_rt_vec_clone` copies and the element metadata reads.
        // SAFETY: `d` is this shim's argument, live for the call (C-ABI contract); non-null,
        // checked above.
        unsafe { deque_compact(d) };
        // SAFETY: `d` is a handle from compiled code, checked non-null above and live for the whole call.
        let source = unsafe { &*d }.vec;
        let vec = if source.is_null() {
            crate::c_abi::vec::gos_rt_vec_new_typed(8u32, vec_elem_kind::PRIMITIVE)
        } else {
            // SAFETY: `source` is the deque's non-null store (checked above), live while the
            // deque is.
            unsafe { crate::c_abi::string::gos_rt_vec_clone(source) }
        };
        deque_handle(vec)
    })
}

/// `*dst = src` through a `&mut Deque` (or a queue or stack, which share
/// the header): the header every holder of the reference names keeps its
/// identity and takes a copy of `src`'s live range, releasing its own.
///
/// # Safety
/// `dst` and `src` are live `GosDeque`s or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_deque_assign(dst: *mut GosDeque, src: *mut GosDeque) {
    ffi_entry!({
        if dst.is_null() || src.is_null() || std::ptr::addr_eq(dst, src) {
            return;
        }
        // SAFETY: `src` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `deque_compact` accepts.
        unsafe { deque_compact(src) };
        // SAFETY: `src` is a handle from compiled code, checked non-null above and live for the whole call.
        let source = unsafe { &*src }.vec;
        let vec = if source.is_null() {
            crate::c_abi::vec::gos_rt_vec_new_typed(8u32, vec_elem_kind::PRIMITIVE)
        } else {
            // SAFETY: `source` is the source deque's non-null store (checked above), live while
            // the deque is.
            unsafe { crate::c_abi::string::gos_rt_vec_clone(source) }
        };
        // Compacting first leaves the old store holding exactly its live
        // range, so its deep-free releases nothing that was popped out.
        // SAFETY: `dst` is this shim's argument, live for the call (C-ABI contract); non-null,
        // checked above.
        unsafe { deque_compact(dst) };
        // SAFETY: `dst` is a handle from compiled code, checked non-null above and live for the whole call.
        let target = unsafe { &mut *dst };
        let old = std::mem::replace(&mut target.vec, vec);
        target.head = 0;
        if !old.is_null() {
            // SAFETY: `old` is the store `dst` owned, which the replacement no longer names.
            unsafe { crate::c_abi::map::gos_rt_vec_free(old) };
        }
    });
}

/// Replaces the deque a by-value aggregate field holds with its own clone.
///
/// `slot` is the field's storage address. A `GosDeque` has no reference count,
/// so a copied field takes an element store of its own the way a deque binding
/// does. `Queue` and `Stack` are the same header and route through here.
/// Null-safe.
///
/// # Safety
/// `slot` addresses a `*mut GosDeque` field, or is null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_deque_field_clone(slot: *mut *mut GosDeque) {
    ffi_entry!({
        if slot.is_null() {
            return;
        }
        // SAFETY: `slot` is non-null (checked above) and addresses a deque field (this shim's
        // contract).
        let d = unsafe { slot.read_unaligned() };
        if d.is_null() {
            return;
        }
        // SAFETY: `d` is the field's non-null deque, live while the field holds it.
        let cloned = unsafe { gos_rt_deque_clone(d) };
        // SAFETY: `slot` is non-null (checked above) and addresses a deque field (this shim's
        // contract).
        unsafe { slot.write_unaligned(cloned) };
    });
}

/// Frees the deque a by-value aggregate field owns and nulls the slot.
///
/// Nulling makes the release idempotent, so the drop pass may book it at more
/// than one exit edge of the same field without the second booking touching a
/// freed store. Null-safe.
///
/// # Safety
/// `slot` addresses a `*mut GosDeque` field, or is null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_deque_field_release(slot: *mut *mut GosDeque) {
    ffi_entry!({
        // A field of an aggregate in region storage is reclaimed by its
        // region's pop, which may already have run.
        if slot.is_null() || crate::c_abi::rc::in_region_arena(slot.cast()) {
            return;
        }
        // SAFETY: `slot` is non-null (checked above) and addresses a deque field (this shim's
        // contract).
        let d = unsafe { slot.read_unaligned() };
        if d.is_null() {
            return;
        }
        // SAFETY: `slot` is non-null (checked above) and addresses a deque field (this shim's
        // contract).
        unsafe { slot.write_unaligned(std::ptr::null_mut()) };
        // SAFETY: `d` is the deque the field owned, which the nulled slot no longer names.
        unsafe { gos_rt_deque_free(d) };
    });
}

/// Marks the element store of `d` shared, so goroutines on other threads
/// that reach the deque through a shared owner count its elements atomically.
///
/// # Safety
/// `d` is a live `GosDeque` or null.
pub(crate) unsafe fn deque_mark_shared(d: *mut GosDeque) {
    if d.is_null() {
        return;
    }
    // SAFETY: `d` is non-null (checked above), and this `unsafe fn`'s caller passes a live deque.
    let vec = unsafe { &*d }.vec;
    if !vec.is_null() {
        // SAFETY: `vec` is the deque's non-null store (checked above), live while the deque is.
        unsafe { crate::c_abi::vec::gos_rt_vec_mark_shared(vec) };
    }
}

/// Whether a holder other than the caller shares the deque `d`.
///
/// # Safety
/// `d` is a live `GosDeque`.
pub(crate) unsafe fn deque_has_other_holders(d: *const GosDeque) -> bool {
    // SAFETY: `d` is live (this function's contract).
    unsafe {
        (*d).extra_holders
            .load(std::sync::atomic::Ordering::Acquire)
            > 0
    }
}

/// The vector a deque keeps its elements in.
///
/// # Safety
/// `d` is a live `GosDeque`.
pub(crate) unsafe fn store_of(d: *mut GosDeque) -> *mut GosVec {
    // SAFETY: `d` is live (this `unsafe fn`'s contract).
    unsafe { (*d).vec }
}

/// `Queue::clone` - the same header a deque has.
///
/// # Safety
/// `d` is a live `GosDeque` or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_queue_clone(d: *mut GosDeque) -> *mut GosDeque {
    // SAFETY: `d` is this shim's argument, live for the call (C-ABI contract) or null, which
    // `gos_rt_deque_clone` accepts.
    unsafe { gos_rt_deque_clone(d) }
}

/// `Stack::clone` - the same header a deque has.
///
/// # Safety
/// `d` is a live `GosDeque` or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_stack_clone(d: *mut GosDeque) -> *mut GosDeque {
    // SAFETY: `d` is this shim's argument, live for the call (C-ABI contract) or null, which
    // `gos_rt_deque_clone` accepts.
    unsafe { gos_rt_deque_clone(d) }
}

/// [`crate::c_abi::map::gos_rt_map_retain`] for a deque, given back by
/// [`gos_rt_deque_free`].
///
/// # Safety
/// `d` is null or a live deque.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_deque_retain(d: *mut GosDeque) {
    if d.is_null() || crate::c_abi::rc::in_region_arena(d.cast()) {
        return;
    }
    // SAFETY: `d` is non-null (checked above) and live (this shim's contract).
    unsafe {
        (*d).extra_holders
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
    };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_deque_free(d: *mut GosDeque) {
    ffi_entry!({
        // A deque in region storage is finalized by its region's pop.
        if d.is_null() || crate::c_abi::rc::in_region_arena(d.cast()) {
            return;
        }
        // SAFETY: `d` is non-null (checked above) and live (C-ABI contract).
        if crate::c_abi::map::release_extra_holder(unsafe { &(*d).extra_holders }) {
            return;
        }
        // Compacting first leaves the store holding exactly the live range,
        // so its own deep-free releases each element that is still here and
        // nothing that was popped out.
        // SAFETY: `d` is this shim's argument, live for the call (C-ABI contract); non-null,
        // checked above.
        unsafe { deque_compact(d) };
        crate::c_abi::ledger::deque_dec();
        // SAFETY: `d` is non-null (checked above), a handle `deque_handle` boxed, which this call
        // consumes (C-ABI contract).
        let deque = unsafe { Box::from_raw(d) };
        if !deque.vec.is_null() {
            // SAFETY: `deque.vec` is the non-null store the deque owned, freed with it.
            unsafe { crate::c_abi::map::gos_rt_vec_free(deque.vec) };
        }
    });
}
