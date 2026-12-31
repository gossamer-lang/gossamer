//! `std::iter` combinators for the native tiers: counting, folding, and
//! the lazy iterator handles adapters chain.

#![allow(clippy::missing_safety_doc)]
#![allow(missing_docs)]
#![allow(clippy::too_many_lines)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::similar_names)]
#![allow(clippy::many_single_char_names)]
#![allow(clippy::items_after_statements)]
#![allow(clippy::same_length_and_capacity)]
#![allow(clippy::cast_lossless)]
#![allow(clippy::doc_markdown)]
#![allow(clippy::cast_ptr_alignment)]
#![allow(clippy::ptr_as_ptr)]
#![allow(static_mut_refs)]
#![allow(clippy::wildcard_imports)]

use std::cell::RefCell;
use std::os::raw::c_char;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::kind_ops::{self, Kind};
use super::*;

pub mod streams;
pub use streams::*;

// ======================================================================
// std::iter combinators - AOT runtime helpers.
//
// The interp wires these as native fns in stdlib_builtins.rs; this block
// is the cranelift + LLVM counterpart. SPEC §10.4: data-last argument
// order; combinators specialize on i64 element width where it matters
// (the dominant case for benchmark-shaped code), with `_ptr` variants
// for word-sized pointer elements (strings and aggregates).
//
// Closure-taking helpers follow the env-ptr + fn_addr@env[0] ABI
// established by `gos_rt_arr_sort_by_i64` (above). Each helper
// transmutes env[0] to a typed `fn(env, args...) -> ret` pointer and
// calls back through it once per element.

/// Return the element count of `v` as i64 (`iter::count(xs)`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_iter_count(v: *const GosVec) -> i64 {
    ffi_entry!({
        if v.is_null() {
            return 0;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        unsafe { (*v).len }
    })
}

/// The integer elements of `vec`, each read at the width the vec stores it:
/// a packed byte vec holds one byte per element, every other a word.
///
/// # Safety
/// `vec` must be a live header whose `ptr` addresses `len` elements.
unsafe fn vec_words(vec: &GosVec) -> impl Iterator<Item = i64> + '_ {
    // SAFETY: every index is in `[0, len)` of the caller's live vec.
    (0..vec.len).map(move |index| unsafe { crate::c_abi::vec::vec_elem_load_i64(vec, index) })
}

/// Sum all i64 elements of `v`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_iter_sum_i64(v: *const GosVec) -> i64 {
    ffi_entry!({
        if v.is_null() {
            return 0;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        if vec.ptr.is_null() || vec.len <= 0 {
            return 0;
        }
        // SAFETY: `vec` is non-null with a non-null buffer of `len` words (checked above).
        unsafe { vec_words(vec) }.fold(0i64, i64::wrapping_add)
    })
}

/// Sum all i64 elements of `v`, raising the language's integer overflow panic
/// where the sum leaves `i64`. The checked build profiles call this one, so
/// `sum` overflows exactly where `+` would.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_sum_i64_checked(v: *const GosVec) -> i64 {
    ffi_entry_passthrough!({
        if v.is_null() {
            return 0;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        if vec.ptr.is_null() || vec.len <= 0 {
            return 0;
        }
        // SAFETY: `vec` is non-null with a non-null buffer of `len` words (checked above).
        checked_sum_i64(unsafe { vec_words(vec) })
    })
}

/// Product of all i64 elements of `v`, raising the language's integer overflow
/// panic where the product leaves `i64`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_product_i64_checked(v: *const GosVec) -> i64 {
    ffi_entry_passthrough!({
        if v.is_null() {
            return 1;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        if vec.ptr.is_null() || vec.len <= 0 {
            return 1;
        }
        // SAFETY: `vec` is non-null with a non-null buffer of `len` words (checked above).
        checked_product_i64(unsafe { vec_words(vec) })
    })
}

/// The sum of `values`, raising the language's addition overflow panic at the
/// first element that leaves `i64`.
fn checked_sum_i64(values: impl Iterator<Item = i64>) -> i64 {
    let mut total = 0i64;
    for value in values {
        let Some(next) = total.checked_add(value) else {
            crate::c_abi::panic::panic_text("attempt to add with overflow");
        };
        total = next;
    }
    total
}

/// The product of `values`, raising the language's multiplication overflow
/// panic at the first element that leaves `i64`.
fn checked_product_i64(values: impl Iterator<Item = i64>) -> i64 {
    let mut total = 1i64;
    for value in values {
        let Some(next) = total.checked_mul(value) else {
            crate::c_abi::panic::panic_text("attempt to multiply with overflow");
        };
        total = next;
    }
    total
}

/// Sum all f64 elements of `v`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_iter_sum_f64(v: *const GosVec) -> f64 {
    ffi_entry!({
        if v.is_null() {
            return 0.0;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        if vec.ptr.is_null() || vec.len <= 0 {
            return 0.0;
        }
        // SAFETY: `vec` holds `len` initialised floats at a non-null `ptr` (checked above).
        let slice = unsafe { crate::c_abi::vec::vec_f64_elems(vec) };
        // A float sum starts from +0.0, the value a written `acc += x` loop
        // starts from, so negative zeros sum to +0.0 on every tier.
        slice.iter().fold(0.0, |total, value| total + value)
    })
}

/// Product of all i64 elements of `v`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_iter_product_i64(v: *const GosVec) -> i64 {
    ffi_entry!({
        if v.is_null() {
            return 1;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        if vec.ptr.is_null() || vec.len <= 0 {
            return 1;
        }
        // SAFETY: `vec` is non-null with a non-null buffer of `len` words (checked above).
        unsafe { vec_words(vec) }.fold(1i64, i64::wrapping_mul)
    })
}

/// Product of all f64 elements of `v`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_iter_product_f64(v: *const GosVec) -> f64 {
    ffi_entry!({
        if v.is_null() {
            return 1.0;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        if vec.ptr.is_null() || vec.len <= 0 {
            return 1.0;
        }
        // SAFETY: `vec` holds `len` initialised floats at a non-null `ptr` (checked above).
        let slice = unsafe { crate::c_abi::vec::vec_f64_elems(vec) };
        slice.iter().copied().product()
    })
}

/// `iter::min(xs) -> Option<i64>` as an i128-packed Option:
/// `None` (= 1) for empty input, `Some(m)` otherwise. Matches the
/// 16-byte Option ABI the typechecker pins for `iter::min`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_iter_min_i64(v: *const GosVec) -> i128 {
    ffi_entry!({
        if v.is_null() {
            return 1i128;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        if vec.ptr.is_null() || vec.len <= 0 {
            return 1i128;
        }
        // SAFETY: `vec` is non-null with a non-null buffer of `len` words (checked above).
        match unsafe { vec_words(vec) }.min() {
            Some(m) => gos_rt_result_new(0, m),
            None => 1i128,
        }
    })
}

/// `iter::max(xs) -> Option<i64>` as an i128-packed Option:
/// `None` (= 1) for empty input, `Some(m)` otherwise.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_iter_max_i64(v: *const GosVec) -> i128 {
    ffi_entry!({
        if v.is_null() {
            return 1i128;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        if vec.ptr.is_null() || vec.len <= 0 {
            return 1i128;
        }
        // SAFETY: `vec` is non-null with a non-null buffer of `len` words (checked above).
        match unsafe { vec_words(vec) }.max() {
            Some(m) => gos_rt_result_new(0, m),
            None => 1i128,
        }
    })
}

/// The first smallest (or, with `greatest`, the last largest) `String` in
/// `v`, by text rather than by the address its slot holds.
unsafe fn string_extreme(v: *const GosVec, greatest: bool) -> i128 {
    if v.is_null() {
        return 1i128;
    }
    // SAFETY: `v` is non-null (checked above), and this `unsafe fn`'s caller passes a live `Vec`.
    let vec = unsafe { &*v };
    if vec.ptr.is_null() || vec.len <= 0 {
        return 1i128;
    }
    let text = |word: i64| -> *const c_char { std::ptr::with_exposed_provenance(word as usize) };
    let mut best: Option<i64> = None;
    // SAFETY: `vec` is non-null with a non-null buffer of `len` words (checked above).
    for word in unsafe { vec_words(vec) } {
        let Some(current) = best else {
            best = Some(word);
            continue;
        };
        // SAFETY: the words of a `String` vec are null or live string bodies, which the
        // comparison accepts.
        let order = unsafe { crate::c_abi::string::gos_rt_str_compare(text(word), text(current)) };
        if (greatest && order >= 0) || (!greatest && order < 0) {
            best = Some(word);
        }
    }
    // The answer is the caller's to give back, so it takes a share of the
    // element it names while the vector keeps its own.
    best.map_or(1i128, |word| {
        // SAFETY: the words of a `String` vec are null or live string bodies.
        unsafe { crate::c_abi::string::gos_rt_str_retain_typed(text(word)) };
        gos_rt_result_new(0, word)
    })
}

/// `xs.min() -> Option<String>` over a `Vec<String>`, ordered by text.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_iter_min_str(v: *const GosVec) -> i128 {
    // SAFETY: `v` is this shim's argument, live for the call (C-ABI contract) or null, which
    // `string_extreme` accepts.
    ffi_entry!({ unsafe { string_extreme(v, false) } })
}

/// `xs.max() -> Option<String>` over a `Vec<String>`, ordered by text.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_iter_max_str(v: *const GosVec) -> i128 {
    // SAFETY: `v` is this shim's argument, live for the call (C-ABI contract) or null, which
    // `string_extreme` accepts.
    ffi_entry!({ unsafe { string_extreme(v, true) } })
}

/// `iter::min(xs) -> Option<f64>` as an i128-packed Option carrying the
/// payload's f64 bits: `None` (= 1) for empty input, `Some(m)` otherwise.
///
/// Ordering is `f64::total_cmp`, so a NaN never silently wins the comparison
/// the way a partial ordering would leave it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_iter_min_f64(v: *const GosVec) -> i128 {
    ffi_entry!({
        if v.is_null() {
            return 1i128;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        if vec.ptr.is_null() || vec.len <= 0 {
            return 1i128;
        }
        // SAFETY: `vec` holds `len` initialised floats at a non-null `ptr` (checked above).
        let slice = unsafe { crate::c_abi::vec::vec_f64_elems(vec) };
        match slice
            .iter()
            .copied()
            .min_by(|a, b| crate::c_abi::sort::float_order(*a, *b))
        {
            Some(m) => gos_rt_result_new(0, m.to_bits() as i64),
            None => 1i128,
        }
    })
}

/// `iter::max(xs) -> Option<f64>` as an i128-packed Option carrying the
/// payload's f64 bits: `None` (= 1) for empty input, `Some(m)` otherwise.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_iter_max_f64(v: *const GosVec) -> i128 {
    ffi_entry!({
        if v.is_null() {
            return 1i128;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        if vec.ptr.is_null() || vec.len <= 0 {
            return 1i128;
        }
        // SAFETY: `vec` holds `len` initialised floats at a non-null `ptr` (checked above).
        let slice = unsafe { crate::c_abi::vec::vec_f64_elems(vec) };
        match slice
            .iter()
            .copied()
            .max_by(|a, b| crate::c_abi::sort::float_order(*a, *b))
        {
            Some(m) => gos_rt_result_new(0, m.to_bits() as i64),
            None => 1i128,
        }
    })
}

/// Build a `Vec<i64>` of `[start, end)`. Empty if `end <= start`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_iter_range(start: i64, end: i64) -> *mut GosVec {
    ffi_entry!({
        let out = gos_rt_vec_new(8);
        if end > start {
            for n in start..end {
                // SAFETY: `out` is the live vec made above.
                unsafe { gos_rt_vec_push_i64(out, n) };
            }
        }
        out
    })
}

/// Build a `Vec<i64>` of `[start, end]`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_iter_range_inclusive(start: i64, end: i64) -> *mut GosVec {
    ffi_entry!({
        let out = gos_rt_vec_new(8);
        if end >= start {
            for n in start..=end {
                // SAFETY: `out` is the live vec made above.
                unsafe { gos_rt_vec_push_i64(out, n) };
            }
        }
        out
    })
}

/// Build `Vec<i64>` of length `n` filled with `value`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_repeat_i64(value: i64, n: i64) -> *mut GosVec {
    ffi_entry_passthrough!({
        let out = gos_rt_vec_new(8);
        if n < 0 {
            crate::c_abi::panic::panic_text("iter::repeat: count must be non-negative");
        }
        if n > 0 {
            for _ in 0..n {
                // SAFETY: `out` is the live vec made above.
                unsafe { gos_rt_vec_push_i64(out, value) };
            }
        }
        out
    })
}

/// ABI class of the element a lazy iterator state carries in its 8-byte slot.
///
/// The slot itself is untyped, so the class decides which register file the
/// element travels in when a helper hands it to a Gossamer closure and how the
/// arithmetic terminals interpret its bits. Every handle records the class its
/// producer chose; a consumer that expects a different one is reading the slot
/// through the wrong ABI.
pub mod lazy_elem_class {
    /// Integer register: `i64`, `bool`, `char`, and managed pointer words.
    pub const WORD: u8 = 0;
    /// SSE register: the element's 64 float bits.
    pub const FLOAT: u8 = 1;
    /// Integer register holding the address of an element whose storage is
    /// wider than one slot. The element stays in the source buffer the state
    /// keeps alive, so a consumer reads it through the address rather than
    /// from the slot.
    pub const AGGR: u8 = 2;
    /// Integer register holding a managed `String`. Every element a consumer
    /// pulls is a share of its own, so whatever discards one releases it.
    pub const STRING: u8 = 3;
    /// Integer register holding the address of a counted copy blob that holds
    /// one element wider than a slot. Every element a consumer pulls is a
    /// share of its own, so whatever discards one releases it.
    pub const AGGR_COUNTED: u8 = 4;
    // Integer registers holding other counted handles.
    pub use gossamer_abi::lazy_class::{DEQUE, HEAP, JSON, MAP, NODE, SET, VEC, WEAK};

    /// Whether each pulled element of `class` is a share the puller owns.
    pub const fn counted(class: u8) -> bool {
        class >= STRING
    }

    /// The class compiled code named in `word`.
    pub fn held(word: i64) -> u8 {
        match u8::try_from(word) {
            Ok(class @ VEC..=JSON) => class,
            _ => crate::c_abi::panic::panic_text("lazy iterator: unknown element class"),
        }
    }
}

/// What a lazy handle's slots mean: their ABI class, plus - for the aggregate
/// class - the width and ownership kind of the element each address points at,
/// so a terminal can rebuild storage of the same shape.
#[derive(Clone, Copy)]
pub struct LazyElemTag {
    class: u8,
    elem_bytes: u32,
    elem_kind: u8,
    /// The vec the addresses point into, for the aggregate class, as an
    /// exposed address. A terminal that rebuilds storage reads the element
    /// layout from it, so a copied slot's pointer-bearing fields get the new
    /// container's share. Zero when no single source backs the stream.
    source: usize,
}

impl LazyElemTag {
    const fn scalar(class: u8) -> Self {
        Self {
            class,
            elem_bytes: 0,
            elem_kind: 0,
            source: 0,
        }
    }
}

/// Which state a lazy iterator handle boxes. Both handle types lead with it,
/// so a release or a share that reaches a handle through the other type's
/// entry point still reads and frees the state it really holds.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum LazyStateKind {
    Word,
    Pair,
}

/// Opaque lazy `Iterator<i64>` state used by 2027 native iterator lowering.
///
/// `class` is the [`lazy_elem_class`] tag the producing helper stamped on the
/// handle; adapters carry it forward unchanged.
#[repr(C)]
pub struct GosLazyIterI64 {
    kind: LazyStateKind,
    inner: Box<dyn Iterator<Item = i64>>,
    tag: LazyElemTag,
    /// Lets a consumer skip the counted copy normally made for each element.
    direct: Option<DirectElements>,
    /// Holders of this handle. A frame owns the one it builds; an aggregate
    /// field copied from storage that keeps its own adds one.
    shares: AtomicUsize,
    /// Where the stream reads the layout of the counted copies it makes, for a
    /// stream that makes them. Compiled code names the layout once it holds the
    /// handle.
    layout: Option<StreamLayout>,
}

/// How to read a stream's elements without a counted copy. The consumer sets
/// the flag before its first pull.
enum DirectElements {
    /// Elements of a vector. With the flag set, each pull returns the element's
    /// address in the vector's buffer. The consumer must not release it.
    Source(std::sync::Arc<std::sync::atomic::AtomicBool>),
    /// Blocks returned by a callback, with their size in bytes. With the flag set,
    /// each pull returns the block itself. The consumer takes its contents and
    /// frees it.
    Block(std::sync::Arc<std::sync::atomic::AtomicBool>, u64),
}

/// Opaque lazy `Iterator<(i64, i64)>` state used by enumerate and zip.
///
/// `classes` names the [`lazy_elem_class`] of each half, so a consumer that
/// discards a pair gives back the shares a counted half carries.
#[repr(C)]
pub struct GosLazyIterPairI64 {
    kind: LazyStateKind,
    inner: PairSource,
    classes: [u8; 2],
    /// Holders of this handle, as for [`GosLazyIterI64::shares`].
    shares: AtomicUsize,
}

/// Where a pair state reads from.
enum PairSource {
    Pairs(Box<dyn Iterator<Item = (i64, i64)>>),
    /// A stream of the pairs' addresses, which a consumer that reads elements
    /// by address takes back as it was.
    Elements(
        Box<dyn Iterator<Item = i64>>,
        LazyElemTag,
        Option<DirectElements>,
    ),
}

impl PairSource {
    fn boxed(self) -> Box<dyn Iterator<Item = (i64, i64)>> {
        match self {
            Self::Pairs(pairs) => pairs,
            elements @ Self::Elements(..) => Box::new(elements),
        }
    }

    /// The next pair as a counted two-word blob the puller owns.
    fn next_blob(&mut self) -> Option<i64> {
        if let Self::Elements(elems, tag, _) = self
            && tag.class == lazy_elem_class::AGGR_COUNTED
        {
            return elems.next();
        }
        let (first, second) = self.next()?;
        let words = [first, second];
        // SAFETY: `words` is the 16 bytes of the pair, which owns nothing.
        Some(unsafe { StreamLayout::default().copy_moving(words.as_ptr().cast(), 16) })
    }
}

impl Iterator for PairSource {
    type Item = (i64, i64);

    fn next(&mut self) -> Option<(i64, i64)> {
        let (elems, class) = match self {
            Self::Pairs(pairs) => return pairs.next(),
            Self::Elements(elems, tag, _) => (elems, tag.class),
        };
        let slot = elems.next()?;
        let addr: *const i64 = std::ptr::with_exposed_provenance(slot as usize);
        // SAFETY: every address names a live two-word element.
        let pair = unsafe { (addr.read_unaligned(), addr.add(1).read_unaligned()) };
        // SAFETY: a counted element is a blob this pull owns, given back after
        // its words are read.
        unsafe { release_pulled(class, slot) };
        Some(pair)
    }
}

/// One cursor that several handles advance: every holder of a shared handle
/// reads the same sequence, so an adapter built over one reads it too.
struct SharedCursor<T>(Rc<RefCell<Box<dyn Iterator<Item = T>>>>);

impl<T> Iterator for SharedCursor<T> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        self.0.borrow_mut().next()
    }
}

/// Moves `inner` behind a cursor both the remaining holders and the caller
/// advance, and answers the caller's end of it.
fn share_cursor<T: 'static>(
    inner: &mut Box<dyn Iterator<Item = T>>,
) -> Box<dyn Iterator<Item = T>> {
    let taken = std::mem::replace(inner, Box::new(std::iter::empty()));
    let cursor = Rc::new(RefCell::new(taken));
    *inner = Box::new(SharedCursor(Rc::clone(&cursor)));
    Box::new(SharedCursor(cursor))
}

/// Gives up one holder's share of `shares`; `true` when it was the last.
fn release_share(shares: &AtomicUsize) -> bool {
    shares.fetch_sub(1, Ordering::AcqRel) == 1
}

/// The layout of the counted copies a stream makes of its elements, as the
/// exposed address of a static blob, shared between the handle and its state.
/// Zero names elements that own nothing.
#[derive(Clone, Default)]
struct StreamLayout(std::sync::Arc<AtomicUsize>);

impl StreamLayout {
    /// Moves the `bytes` at `words`, with the shares they carry, into a counted
    /// copy, and answers its address.
    ///
    /// # Safety
    /// `words` holds `bytes` readable bytes this layout describes.
    unsafe fn copy_moving(&self, words: *const u8, bytes: u64) -> i64 {
        let meta = match self.0.load(Ordering::Relaxed) {
            0 => crate::c_abi::rc::LEAF_BLOB_META.as_ptr(),
            addr => std::ptr::with_exposed_provenance(addr),
        };
        // SAFETY: forwarded from the caller.
        let blob = unsafe { crate::c_abi::rc::gos_rt_rc_alloc_move(bytes, meta, words) };
        if blob.is_null() {
            crate::c_abi::panic::panic_text("lazy iterator: out of memory for an element");
        }
        blob.expose_provenance() as i64
    }
}

/// [`lazy_tagged`] for a stream whose elements are the counted copies `layout`
/// makes.
fn lazy_with_layout<I>(tag: LazyElemTag, layout: StreamLayout, iter: I) -> *mut GosLazyIterI64
where
    I: Iterator<Item = i64> + 'static,
{
    let handle = lazy_tagged(tag, iter);
    // SAFETY: the handle was just made and nothing else reaches it.
    unsafe { (*handle).layout = Some(layout) };
    handle
}

/// Takes a share of a lazy handle for a copy of the aggregate holding it.
///
/// # Safety
/// `iter` must be null or a live handle from a lazy iterator helper.
pub(crate) unsafe fn lazy_iter_retain(iter: *mut GosLazyIterI64) {
    // A handle in region storage counts no holders; its pop drops it.
    if iter.is_null() || crate::c_abi::rc::in_region_arena(iter.cast()) {
        return;
    }
    // SAFETY: `iter` is non-null and a live lazy handle (this `unsafe fn`'s caller), whose
    // leading kind names the state it boxes.
    match unsafe { lazy_state_kind(iter.cast()) } {
        LazyStateKind::Word => {
            // SAFETY: the handle boxes word state.
            unsafe { &*iter }.shares.fetch_add(1, Ordering::Relaxed);
        }
        LazyStateKind::Pair => {
            // SAFETY: the handle boxes pair state.
            unsafe { &*iter.cast::<GosLazyIterPairI64>() }
                .shares
                .fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// The state a lazy handle boxes.
///
/// # Safety
/// `iter` is a non-null live handle of either lazy type.
unsafe fn lazy_state_kind(iter: *const u8) -> LazyStateKind {
    // SAFETY: both handle types are `repr(C)` and lead with their kind.
    unsafe { *iter.cast::<LazyStateKind>() }
}

/// Gives back a share of a lazy handle of either type, dropping the state and
/// its adapter chain with the last one.
///
/// # Safety
/// `iter` is null or a live handle of either lazy type whose share the caller
/// gives up.
unsafe fn lazy_iter_release(iter: *mut u8) {
    // A handle in region storage is dropped by its region's pop.
    if iter.is_null() || crate::c_abi::rc::in_region_arena(iter) {
        return;
    }
    // SAFETY: `iter` is non-null and a live lazy handle (this `unsafe fn`'s caller).
    match unsafe { lazy_state_kind(iter) } {
        LazyStateKind::Word => {
            let iter = iter.cast::<GosLazyIterI64>();
            // SAFETY: the handle boxes word state.
            if release_share(&unsafe { &*iter }.shares) {
                // SAFETY: the last share frees the box `Box::into_raw` made.
                drop(unsafe { Box::from_raw(iter) });
            }
        }
        LazyStateKind::Pair => {
            let iter = iter.cast::<GosLazyIterPairI64>();
            // SAFETY: the handle boxes pair state.
            if release_share(&unsafe { &*iter }.shares) {
                // SAFETY: the last share frees the box `Box::into_raw` made.
                drop(unsafe { Box::from_raw(iter) });
            }
        }
    }
}

/// Takes a share of a lazy pair handle for a copy of the aggregate holding it.
///
/// # Safety
/// `iter` must be null or a live handle from a lazy pair helper.
pub(crate) unsafe fn lazy_iter_pair_retain(iter: *mut GosLazyIterPairI64) {
    // SAFETY: as for `lazy_iter_retain`, which reads the state the handle boxes.
    unsafe { lazy_iter_retain(iter.cast()) }
}

struct BorrowedGosVecI64 {
    source: *mut GosVec,
    generation: u64,
    mutation_generation: u64,
    len: i64,
    index: i64,
}

impl Iterator for BorrowedGosVecI64 {
    type Item = i64;

    fn next(&mut self) -> Option<Self::Item> {
        if self.source.is_null() || self.index >= self.len {
            return None;
        }
        // SAFETY: construction retains the source header until this state is
        // dropped. Element replacement keeps the header shape unchanged and
        // is intentionally observed by loading the slot on each pull.
        let source = unsafe { &*self.source };
        if crate::c_abi::vec::vec_mutation_stamp(source)
            != (self.generation, self.mutation_generation)
            || source.len != self.len
        {
            crate::c_abi::panic::panic_text(
                "borrowed Vec source was structurally mutated during iteration",
            );
        }
        // SAFETY: `index` is below the source's length (checked above), and the adapter holds a
        // share of `source`.
        let value = unsafe { gos_rt_vec_get_i64(self.source, self.index) };
        self.index += 1;
        Some(value)
    }
}

impl Drop for BorrowedGosVecI64 {
    fn drop(&mut self) {
        // SAFETY: construction retained exactly one source share.
        unsafe { crate::c_abi::map::gos_rt_vec_free(self.source) };
    }
}

/// Wrap an element source as a lazy handle carrying `tag`.
fn lazy_tagged<I>(tag: LazyElemTag, iter: I) -> *mut GosLazyIterI64
where
    I: Iterator<Item = i64> + 'static,
{
    lazy_tagged_direct(tag, None, iter)
}

/// [`lazy_tagged`] for a stream that supports [`DirectElements`].
fn lazy_tagged_direct<I>(
    tag: LazyElemTag,
    direct: Option<DirectElements>,
    iter: I,
) -> *mut GosLazyIterI64
where
    I: Iterator<Item = i64> + 'static,
{
    let state = GosLazyIterI64 {
        kind: LazyStateKind::Word,
        inner: Box::new(iter),
        tag,
        direct,
        layout: None,
        shares: AtomicUsize::new(1),
    };
    crate::c_abi::rc::region_alloc_handle(state, finalize_region_iter::<GosLazyIterI64>)
        .unwrap_or_else(|state| Box::into_raw(Box::new(state)))
}

/// Drops a lazy iterator handle its region placed, and its adapter chain.
///
/// # Safety
///
/// `p` is a `T` handle placed in a region, finalized once, at its pop.
unsafe fn finalize_region_iter<T>(p: *mut u8) {
    // SAFETY: the handle is dropped once, in place; its region reclaims the storage.
    unsafe { std::ptr::drop_in_place(p.cast::<T>()) };
}

/// Wrap an element source as a lazy handle tagged with its ABI class.
fn lazy_classed<I>(class: u8, iter: I) -> *mut GosLazyIterI64
where
    I: Iterator<Item = i64> + 'static,
{
    lazy_tagged(LazyElemTag::scalar(class), iter)
}

fn lazy_i64<I>(iter: I) -> *mut GosLazyIterI64
where
    I: Iterator<Item = i64> + 'static,
{
    lazy_classed(lazy_elem_class::WORD, iter)
}

/// Wrap a float source, storing each element as its 64-bit pattern.
fn lazy_f64<I>(iter: I) -> *mut GosLazyIterI64
where
    I: Iterator<Item = f64> + 'static,
{
    lazy_classed(
        lazy_elem_class::FLOAT,
        iter.map(|value| value.to_bits() as i64),
    )
}

struct GosRangeFromI64 {
    current: i64,
    /// Whether stepping past `i64::MAX` raises the overflow panic, as `+`
    /// does in the checked build profiles, or wraps, as it does in release.
    checked: bool,
}

/// The value an open range yields next and the one after it. A checked range
/// has no value after `i64::MAX`; an unchecked one wraps to `i64::MIN`.
fn advance_range_from_i64(current: i64, checked: bool) -> Option<(i64, i64)> {
    if checked && current == i64::MAX {
        None
    } else {
        Some((current, current.wrapping_add(1)))
    }
}

impl Iterator for GosRangeFromI64 {
    type Item = i64;

    fn next(&mut self) -> Option<Self::Item> {
        let Some((out, next)) = advance_range_from_i64(self.current, self.checked) else {
            crate::c_abi::panic::panic_text("attempt to add with overflow in open integer range");
        };
        self.current = next;
        Some(out)
    }
}

fn lazy_pair_i64<I>(classes: [u8; 2], iter: I) -> *mut GosLazyIterPairI64
where
    I: Iterator<Item = (i64, i64)> + 'static,
{
    lazy_pair_source(classes, PairSource::Pairs(Box::new(iter)))
}

/// Wrap a pair source as a lazy handle.
fn lazy_pair_source(classes: [u8; 2], inner: PairSource) -> *mut GosLazyIterPairI64 {
    let state = GosLazyIterPairI64 {
        kind: LazyStateKind::Pair,
        inner,
        classes,
        shares: AtomicUsize::new(1),
    };
    crate::c_abi::rc::region_alloc_handle(state, finalize_region_iter::<GosLazyIterPairI64>)
        .unwrap_or_else(|state| Box::into_raw(Box::new(state)))
}

/// A pulled element while a callback reads it. The element is released when
/// this drops, so a panic in the callback releases it too.
struct Pulled {
    class: u8,
    value: i64,
}

impl Pulled {
    /// # Safety
    /// `value` is a pulled element of `class` that nothing else releases.
    unsafe fn new(class: u8, value: i64) -> Self {
        Self { class, value }
    }

    /// Leaves the element to the consumer.
    fn keep(self) {
        std::mem::forget(self);
    }
}

impl Drop for Pulled {
    fn drop(&mut self) {
        // SAFETY: `Pulled::new`'s caller passed an element nothing else releases.
        unsafe { release_pulled(self.class, self.value) };
    }
}

/// Gives back the share a pulled element carries when its consumer does not
/// keep it. An element of an uncounted class owns nothing beyond its slot.
unsafe fn release_pulled(class: u8, x: i64) {
    match class {
        lazy_elem_class::STRING => {
            let text: *mut c_char = std::ptr::with_exposed_provenance_mut(x as usize);
            // SAFETY: a STRING slot holds a compiler-typed string the puller
            // owns one share of.
            unsafe { crate::c_abi::string::gos_rt_str_free_typed(text) };
        }
        lazy_elem_class::AGGR_COUNTED => {
            let blob: *mut u8 = std::ptr::with_exposed_provenance_mut(x as usize);
            // SAFETY: an AGGR_COUNTED slot holds a copy blob the puller owns
            // one share of.
            unsafe { crate::c_abi::rc::gos_rt_rc_release(blob) };
        }
        class if lazy_elem_class::counted(class) && x != 0 => {
            let handle: *mut u8 = std::ptr::with_exposed_provenance_mut(x as usize);
            // SAFETY: the slot holds a live handle of the kind `class` names,
            // which the puller owns.
            unsafe {
                match class {
                    lazy_elem_class::VEC | lazy_elem_class::HEAP => {
                        crate::c_abi::map::gos_rt_vec_free(handle.cast());
                    }
                    lazy_elem_class::MAP => kind_ops::free(Kind::Map, handle),
                    lazy_elem_class::SET => kind_ops::free(Kind::Set, handle),
                    lazy_elem_class::DEQUE => kind_ops::free(Kind::Deque, handle),
                    lazy_elem_class::JSON => kind_ops::free(Kind::Json, handle),
                    lazy_elem_class::WEAK => crate::c_abi::rc::gos_rt_rc_weak_release(handle),
                    _ => crate::c_abi::rc::gos_rt_rc_release(handle),
                }
            }
        }
        _ => {}
    }
}

/// Mints the share a puller owns of an element read out of storage that keeps
/// its own.
unsafe fn share_pulled(class: u8, x: i64) -> i64 {
    match class {
        lazy_elem_class::STRING => {
            let text: *const c_char = std::ptr::with_exposed_provenance(x as usize);
            // SAFETY: the storage the element was read from holds a live share.
            unsafe { crate::c_abi::string::gos_rt_str_retain_typed(text) };
        }
        lazy_elem_class::AGGR_COUNTED => {
            let blob: *mut u8 = std::ptr::with_exposed_provenance_mut(x as usize);
            // SAFETY: the storage the element was read from holds a live share.
            unsafe { crate::c_abi::rc::gos_rt_rc_retain(blob) };
        }
        class if lazy_elem_class::counted(class) && x != 0 => {
            let handle: *mut u8 = std::ptr::with_exposed_provenance_mut(x as usize);
            // A container is a value of its own to whoever pulls it, so it is
            // copied; a node is shared.
            // SAFETY: the storage the element was read from holds a live handle
            // of the kind `class` names.
            let copy: *mut u8 = unsafe {
                match class {
                    lazy_elem_class::VEC | lazy_elem_class::HEAP => {
                        crate::c_abi::string::gos_rt_vec_clone(handle.cast()).cast()
                    }
                    lazy_elem_class::MAP => kind_ops::clone(Kind::Map, handle),
                    lazy_elem_class::SET => kind_ops::clone(Kind::Set, handle),
                    lazy_elem_class::DEQUE => kind_ops::clone(Kind::Deque, handle),
                    lazy_elem_class::JSON => kind_ops::clone(Kind::Json, handle),
                    lazy_elem_class::WEAK => {
                        crate::c_abi::rc::gos_rt_rc_weak_retain(handle);
                        handle
                    }
                    _ => {
                        crate::c_abi::rc::gos_rt_rc_retain(handle);
                        handle
                    }
                }
            };
            return copy.expose_provenance() as i64;
        }
        _ => {}
    }
    x
}

/// `skip(n)` over a counted stream: each skipped element is released.
struct SkipReleasing {
    upstream: Box<dyn Iterator<Item = i64>>,
    remaining: usize,
    class: u8,
}

impl Iterator for SkipReleasing {
    type Item = i64;

    fn next(&mut self) -> Option<i64> {
        while self.remaining > 0 {
            self.remaining -= 1;
            let skipped = self.upstream.next()?;
            // SAFETY: each skipped element carries a share of the class `self.class` names, given
            // back here.
            unsafe { release_pulled(self.class, skipped) };
        }
        self.upstream.next()
    }
}

/// `step_by(step)` over a counted stream: each element stepped over is
/// released.
struct StepByReleasing {
    upstream: Box<dyn Iterator<Item = i64>>,
    step: usize,
    started: bool,
    class: u8,
}

impl Iterator for StepByReleasing {
    type Item = i64;

    fn next(&mut self) -> Option<i64> {
        if self.started {
            for _ in 1..self.step {
                let skipped = self.upstream.next()?;
                // SAFETY: each skipped element carries a share of the class `self.class` names,
                // given back here.
                unsafe { release_pulled(self.class, skipped) };
            }
        } else {
            self.started = true;
        }
        self.upstream.next()
    }
}

/// `zip` whose left half is released when the right side ends first.
struct ZipReleasing {
    left: Box<dyn Iterator<Item = i64>>,
    right: Box<dyn Iterator<Item = i64>>,
    left_class: u8,
}

impl Iterator for ZipReleasing {
    type Item = (i64, i64);

    fn next(&mut self) -> Option<(i64, i64)> {
        let a = self.left.next()?;
        if let Some(b) = self.right.next() {
            Some((a, b))
        } else {
            // SAFETY: `a` carries a share of the class `self.left_class` names, given back when
            // its partner is missing.
            unsafe { release_pulled(self.left_class, a) };
            None
        }
    }
}

/// Yields `remaining` shares of one counted element, holding a share of its own
/// for as long as the state lives.
struct RepeatHeld {
    class: u8,
    value: i64,
    remaining: usize,
}

impl Iterator for RepeatHeld {
    type Item = i64;

    fn next(&mut self) -> Option<i64> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        // SAFETY: `self.value` is a live value of `self.class` this repeat holds a share of.
        Some(unsafe { share_pulled(self.class, self.value) })
    }
}

impl Drop for RepeatHeld {
    fn drop(&mut self) {
        // SAFETY: `self.value` is the value this repeat holds a share of, given back when it
        // drops.
        unsafe { release_pulled(self.class, self.value) };
    }
}

/// Consume a lazy handle, yielding its element source and ABI-class tag.
/// Adapters that neither read nor produce element values use this so the
/// class survives the chain unchanged.
unsafe fn take_lazy_tagged(
    iter: *mut GosLazyIterI64,
) -> (Box<dyn Iterator<Item = i64>>, LazyElemTag) {
    // SAFETY: forwarded from the caller.
    let (inner, tag, _) = unsafe { take_lazy_direct(iter) };
    (inner, tag)
}

/// [`take_lazy_tagged`] that also returns the stream's [`DirectElements`], or
/// `None` if something else is still using the stream.
///
/// # Safety
///
/// As [`take_lazy_tagged`].
unsafe fn take_lazy_direct(
    iter: *mut GosLazyIterI64,
) -> (
    Box<dyn Iterator<Item = i64>>,
    LazyElemTag,
    Option<DirectElements>,
) {
    if iter.is_null() {
        return (
            Box::new(std::iter::empty()),
            LazyElemTag::scalar(lazy_elem_class::WORD),
            None,
        );
    }
    // SAFETY: the caller hands over its share of a live handle.
    let held = unsafe { &mut *iter };
    // A handle in region storage counts no holders and is dropped by its
    // pop, so its consumer reads through a cursor shared with it.
    if crate::c_abi::rc::in_region_arena(iter.cast()) || !release_share(&held.shares) {
        // Another holder keeps the handle, so both read one cursor.
        return (share_cursor(&mut held.inner), held.tag, None);
    }
    // SAFETY: that share was the last, so the state is this function's.
    let state = unsafe { Box::from_raw(iter) };
    (state.inner, state.tag, state.direct)
}

/// [`take_lazy_word`] for a consumer that only reads each element briefly.
/// Elements of a vector arrive as addresses into it, with class
/// [`lazy_elem_class::AGGR`], and need no release.
///
/// # Safety
///
/// As [`take_lazy_tagged`].
unsafe fn take_lazy_read(
    iter: *mut GosLazyIterI64,
) -> (Box<dyn Iterator<Item = i64>>, LazyElemTag) {
    // SAFETY: forwarded from the caller.
    let direct = unsafe { iter.as_ref() }.is_some_and(|state| state.direct.is_some());
    if !direct {
        // SAFETY: forwarded from the caller.
        return unsafe { take_lazy_word(iter) };
    }
    // SAFETY: forwarded from the caller.
    let (inner, mut tag, direct) = unsafe { take_lazy_direct(iter) };
    if let Some(DirectElements::Source(asked)) = direct {
        asked.store(true, std::sync::atomic::Ordering::Relaxed);
        tag.class = lazy_elem_class::AGGR;
    }
    (inner, tag)
}

/// Consume a handle whose slots are integer-register words: an element value
/// or - for the aggregate class - an element's address. Both reach a callback
/// the same way; only a float slot would be read in the wrong register file,
/// so that is what this rejects.
unsafe fn take_lazy_word(
    iter: *mut GosLazyIterI64,
) -> (Box<dyn Iterator<Item = i64>>, LazyElemTag) {
    // SAFETY: same linear-ownership contract as `take_lazy_tagged`.
    let (inner, tag) = unsafe { take_lazy_tagged(iter) };
    if tag.class == lazy_elem_class::FLOAT {
        class_mismatch(tag.class, lazy_elem_class::WORD);
    }
    (inner, tag)
}

/// Consume a lazy handle whose elements this helper reads as `want`.
///
/// A handle produced for one class and consumed as another reinterprets every
/// slot, so the tags are checked here: this is the one place a producer and a
/// consumer meet.
unsafe fn take_lazy_as(iter: *mut GosLazyIterI64, want: u8) -> Box<dyn Iterator<Item = i64>> {
    // SAFETY: same linear-ownership contract as `take_lazy_tagged`.
    let (inner, tag) = unsafe { take_lazy_tagged(iter) };
    if tag.class != want {
        class_mismatch(tag.class, want);
    }
    inner
}

/// Ends the process when the two ends of a lazy pipeline disagree about what
/// its slots hold.
///
/// The producer and the consumer of a handle have to read the same bits out of
/// the same register file; a disagreement is a codegen fault, and there is no
/// value to answer with. Raising it as a panic would let the FFI catch turn it
/// into a sentinel - an empty sequence or a zero - which is how this class of
/// fault reached programs as a wrong number instead of a stopped process.
#[cold]
#[inline(never)]
fn class_mismatch(carried: u8, want: u8) -> ! {
    eprintln!(
        "gossamer runtime: lazy iterator element class mismatch - \
         the handle carries class {carried} and the consumer reads class {want}. \
         This is a code generation fault; the program cannot continue."
    );
    gos_rt_flush_stdout();
    std::process::abort();
}

unsafe fn take_lazy_i64(iter: *mut GosLazyIterI64) -> Box<dyn Iterator<Item = i64>> {
    // SAFETY: same linear-ownership contract as `take_lazy_tagged`.
    unsafe { take_lazy_as(iter, lazy_elem_class::WORD) }
}

/// Consume a float-carrying lazy handle as `f64` values.
unsafe fn take_lazy_f64(iter: *mut GosLazyIterI64) -> impl Iterator<Item = f64> {
    // SAFETY: same linear-ownership contract as `take_lazy_tagged`.
    unsafe { take_lazy_as(iter, lazy_elem_class::FLOAT) }.map(|bits| f64::from_bits(bits as u64))
}

/// Declared width of a mapped element, clamped to the widths the Vec storage
/// addresses. A zero or negative argument means the call site had no width to
/// declare, which reads back as the word-slot default.
///
/// A width past one word is a flat slot block - a tuple or struct result - and
/// the output vec strides by the whole block, because every reader addresses
/// such an element inline rather than through a handle.
fn mapped_stride(out_bytes: i64) -> u32 {
    match out_bytes {
        1 | 2 | 4 => out_bytes as u32,
        n if n > 8 => u32::try_from(n).unwrap_or(8),
        _ => 8,
    }
}

/// An empty vec for results `out_bytes` wide, which the callback returns as
/// slot blocks when `by_block`.
pub(crate) fn mapped_vec(out_bytes: i64, by_block: bool) -> *mut GosVec {
    let stride = mapped_stride(out_bytes);
    let kind = if by_block {
        crate::c_abi::vec::flat_aggregate_kind(stride)
    } else {
        vec_elem_kind::PRIMITIVE
    };
    crate::c_abi::vec::gos_rt_vec_new_typed(stride, kind)
}

/// Appends one mapped result to `out`.
///
/// A word-wide element is the value itself. A wider one is a flat slot block
/// the callback returns the address of, so the block's bytes are copied into
/// the element's own storage.
unsafe fn push_mapped(out: *mut GosVec, y: i64, out_bytes: i64, by_block: bool) {
    if by_block || out_bytes > 8 {
        let block = std::ptr::with_exposed_provenance_mut::<u8>(y as usize);
        if !block.is_null() {
            // SAFETY: `block` is non-null (checked above), an element-sized block the callback
            // answered, and `out` a live vec (this `unsafe fn`'s caller).
            unsafe { crate::c_abi::vec::gos_rt_vec_push(out, block) };
            // The callback answered a heap copy of its result, whose words -
            // and the shares they carry - now live in the vec's element.
            let bytes = u64::try_from(out_bytes.max(1)).unwrap_or(8).div_ceil(8) * 8;
            // SAFETY: `block` is the heap copy the callback answered, `bytes` long, which nothing
            // else frees.
            unsafe { crate::c_abi::gc::gos_rt_aggr_free(block, bytes) };
        }
    } else {
        // SAFETY: this `unsafe fn`'s caller passes `out` a live vec.
        unsafe { gos_rt_vec_push_i64(out, y) };
    }
}

/// A fresh output vec carrying the same element width and ownership kind as
/// `src`.
///
/// An element-preserving combinator writes the source's own elements back out,
/// so the result must declare the same stride: a byte-strided `bool` or `u8`
/// sequence copied into a word-strided header would be read at the wrong
/// offsets by every indexed access.
unsafe fn vec_like_source(src: *const GosVec, capacity: i64) -> *mut GosVec {
    if src.is_null() {
        return gos_rt_vec_new(8);
    }
    // SAFETY: the caller supplies a live GosVec header.
    let source = unsafe { &*src };
    crate::c_abi::vec::gos_rt_vec_with_capacity_typed(
        source.elem_bytes,
        capacity.max(0),
        source.elem_kind,
    )
}

/// A Gossamer closure body reached through its env blob.
///
/// The env's first word is the body address; a null env or a zero address is a
/// closure the lowering could not materialise, and every caller answers with
/// its identity result rather than calling through a wild pointer.
unsafe fn lazy_callback<F: Copy>(env: *const u8) -> Option<F> {
    debug_assert_eq!(size_of::<F>(), size_of::<usize>());
    if env.is_null() {
        return None;
    }
    // SAFETY: the closure ABI places the body address at env[0].
    let raw = unsafe { (env as *const usize).read() };
    if raw == 0 {
        return None;
    }
    // SAFETY: `raw` addresses a closure body the lowering compiled to the
    // signature this combinator selected from its element classes.
    Some(unsafe { std::mem::transmute_copy::<*const (), F>(&crate::c_abi::code_address(raw)) })
}

type CallF64F64 = unsafe extern "C-unwind" fn(env: *const u8, x: f64) -> f64;
type CallF64Word = unsafe extern "C-unwind" fn(env: *const u8, x: f64) -> i64;
type CallWordF64 = unsafe extern "C-unwind" fn(env: *const u8, x: i64) -> f64;
type PredF64 = unsafe extern "C-unwind" fn(env: *const u8, x: f64) -> bool;
type FoldF64F64 = unsafe extern "C-unwind" fn(env: *const u8, acc: f64, x: f64) -> f64;
type FoldF64Word = unsafe extern "C-unwind" fn(env: *const u8, acc: f64, x: i64) -> f64;
type FoldWordF64 = unsafe extern "C-unwind" fn(env: *const u8, acc: i64, x: f64) -> i64;
type FoldWordPtr = unsafe extern "C-unwind" fn(env: *const u8, acc: i64, x: *const u8) -> i64;
type FoldF64Ptr = unsafe extern "C-unwind" fn(env: *const u8, acc: f64, x: *const u8) -> f64;
type CallPtrF64 = unsafe extern "C-unwind" fn(env: *const u8, x: *const u8) -> f64;
type CallPtrWord = unsafe extern "C-unwind" fn(env: *const u8, x: *const u8) -> i64;
type PredPtr = unsafe extern "C-unwind" fn(env: *const u8, x: *const u8) -> bool;

unsafe fn take_lazy_pair_i64(
    iter: *mut GosLazyIterPairI64,
) -> (Box<dyn Iterator<Item = (i64, i64)>>, [u8; 2]) {
    // SAFETY: forwarded from the caller.
    let (source, classes) = unsafe { take_lazy_pair_source(iter) };
    (source.boxed(), classes)
}

/// Consume a lazy pair handle, yielding its source and the class of each half.
///
/// # Safety
///
/// `iter` is null or a live handle whose share the caller gives up.
unsafe fn take_lazy_pair_source(iter: *mut GosLazyIterPairI64) -> (PairSource, [u8; 2]) {
    if iter.is_null() {
        return (
            PairSource::Pairs(Box::new(std::iter::empty())),
            [lazy_elem_class::WORD, lazy_elem_class::WORD],
        );
    }
    // SAFETY: the caller hands over its share of a live handle.
    let held = unsafe { &mut *iter };
    // A handle in region storage counts no holders and is dropped by its
    // pop, so its consumer reads through a cursor shared with it.
    if crate::c_abi::rc::in_region_arena(iter.cast()) || !release_share(&held.shares) {
        // Another holder keeps the handle, so both read one cursor.
        let empty = PairSource::Pairs(Box::new(std::iter::empty()));
        let mut pairs = std::mem::replace(&mut held.inner, empty).boxed();
        let shared = share_cursor(&mut pairs);
        held.inner = PairSource::Pairs(pairs);
        return (PairSource::Pairs(shared), held.classes);
    }
    // SAFETY: that share was the last, so the state is this function's.
    let state = unsafe { Box::from_raw(iter) };
    (state.inner, state.classes)
}

/// Takes a share of a lazy iterator handle for an aggregate copy that holds
/// it as a field. Null-safe.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_retain_i64(iter: *mut GosLazyIterI64) {
    // SAFETY: `iter` is this shim's argument, null or a live lazy iterator (C-ABI contract).
    ffi_entry_passthrough!({ unsafe { lazy_iter_retain(iter) } });
}

/// Takes a share of a lazy pair iterator handle for an aggregate copy that
/// holds it as a field. Null-safe.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_retain_pair_i64(iter: *mut GosLazyIterPairI64) {
    // SAFETY: `iter` is this shim's argument, null or a live pair iterator (C-ABI contract).
    ffi_entry_passthrough!({ unsafe { lazy_iter_pair_retain(iter) } });
}

/// Release an unconsumed lazy i64 iterator and its complete adapter chain.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_drop_i64(iter: *mut GosLazyIterI64) {
    // SAFETY: the caller gives up its share of a live handle or passes null; the last share
    // drops the box and with it every upstream adapter.
    ffi_entry_passthrough!({ unsafe { lazy_iter_release(iter.cast()) } });
}

/// Release an unconsumed lazy pair iterator and its complete adapter chain.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_drop_pair_i64(iter: *mut GosLazyIterPairI64) {
    // SAFETY: as for `gos_rt_lazy_iter_drop_i64`.
    ffi_entry_passthrough!({ unsafe { lazy_iter_release(iter.cast()) } });
}

/// Advance a lazy i64 iterator without consuming the iterator handle.
///
/// Returns `Option<i64>` in the runtime's packed i128 carrier: discriminant 0
/// for `Some(value)`, discriminant 1 for `None`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_next_i64(iter: *mut GosLazyIterI64) -> i128 {
    ffi_entry_passthrough!({
        if iter.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: the handle remains owned by the caller. This helper only
        // advances the state in place, so repeated calls after exhaustion keep
        // returning None through the underlying iterator contract.
        match unsafe { &mut *iter }.inner.next() {
            Some(value) => gos_rt_result_new(0, value),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// Advance a lazy pair iterator without consuming the iterator handle.
///
/// Returns `Option<(i64, i64)>` in the packed i128 carrier: discriminant 0
/// with the address of a two-slot block holding the pair, or discriminant 1
/// for `None`. The block is the same collector-owned copy an `Option` over a
/// wide sequence element carries, so the pair stays readable after the next
/// pull.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_next_pair_i64(
    iter: *mut GosLazyIterPairI64,
) -> i128 {
    ffi_entry_passthrough!({
        if iter.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: the handle remains owned by the caller; this only advances
        // the state in place.
        match unsafe { &mut *iter }.inner.next_blob() {
            // The pair is a counted leaf blob the `Some` payload owns, so whatever
            // releases that option slot gives the pair's storage back.
            Some(blob) => gos_rt_result_new(0, blob),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// Hands a lazy pair iterator on as a stream of pair addresses.
///
/// A word adapter reads an element wider than one slot through its address, so
/// each pair becomes the counted two-word blob [`gos_rt_lazy_iter_next_pair_i64`]
/// answers, a share the puller owns and gives back when it discards the pair.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_pair_blobs(
    iter: *mut GosLazyIterPairI64,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        // SAFETY: `iter` is this shim's pair iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (mut source, _classes) = unsafe { take_lazy_pair_source(iter) };
        if let PairSource::Elements(elems, tag, direct) = source {
            return lazy_tagged_direct(tag, direct, elems);
        }
        let tag = LazyElemTag {
            class: lazy_elem_class::AGGR_COUNTED,
            elem_bytes: 16,
            elem_kind: super::vec::vec_elem_kind::PRIMITIVE,
            source: 0,
        };
        lazy_tagged(tag, std::iter::from_fn(move || source.next_blob()))
    })
}

/// Reads a stream of `(i64, i64)` element addresses as the pair state, the one
/// form an `Iterator<(i64, i64)>` value takes.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_aggr_pairs(
    iter: *mut GosLazyIterI64,
) -> *mut GosLazyIterPairI64 {
    ffi_entry_passthrough!({
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (elems, tag, direct) = unsafe { take_lazy_direct(iter) };
        lazy_pair_source(
            [lazy_elem_class::WORD, lazy_elem_class::WORD],
            PairSource::Elements(elems, tag, direct),
        )
    })
}

/// Lazy `[start, end)` i64 range.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn gos_rt_lazy_iter_range_i64(start: i64, end: i64) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({ lazy_i64(start..end) })
}

/// Lazy `start..` i64 range for the release profile: it yields `i64::MAX`,
/// wraps, and continues, as `+` does there.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn gos_rt_lazy_iter_range_from_i64(start: i64) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        lazy_i64(GosRangeFromI64 {
            current: start,
            checked: false,
        })
    })
}

/// Lazy `start..` i64 range for the checked build profiles: stepping past
/// `i64::MAX` raises the overflow panic `+` raises there.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn gos_rt_lazy_iter_range_from_i64_checked(
    start: i64,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        lazy_i64(GosRangeFromI64 {
            current: start,
            checked: true,
        })
    })
}

/// Lazy `[start, end]` i64 range.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn gos_rt_lazy_iter_range_inclusive_i64(
    start: i64,
    end: i64,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({ lazy_i64(start..=end) })
}

/// Borrow `source` as a lazy element stream tagged with `class`.
///
/// The lazy state yields one 8-byte slot per element, so a source whose slots
/// are wider holds elements this shape cannot address. That is a lowering
/// error rather than a recoverable input, and reading it as slots would walk
/// off the element boundary, so it stops here with a diagnosable panic.
unsafe fn lazy_from_vec_classed(source: *mut GosVec, class: u8) -> *mut GosLazyIterI64 {
    if source.is_null() {
        return lazy_classed(class, std::iter::empty());
    }
    // SAFETY: the caller supplies a live GosVec header.
    crate::c_abi::vec::track_vec_mutations(unsafe { &mut *source });
    // SAFETY: as above.
    let header = unsafe { &*source };
    if header.elem_bytes > 8 {
        crate::c_abi::panic::panic_text(
            "lazy iterator source holds multi-slot elements; use the eager sequence surface",
        );
    }
    // SAFETY: retaining the header gives the iterator state its own share
    // until `BorrowedGosVecI64::drop`.
    unsafe { gos_rt_vec_retain(source) };
    let (generation, mutation_generation) = crate::c_abi::vec::vec_mutation_stamp(header);
    let borrowed = BorrowedGosVecI64 {
        source,
        generation,
        mutation_generation,
        len: header.len,
        index: 0,
    };
    if lazy_elem_class::counted(class) {
        // The vec keeps its own share of each element, so a pull mints the
        // puller's.
        return lazy_classed(
            class,
            // SAFETY: each element is a live value of the kind `class` names, which the vec
            // keeps.
            borrowed.map(move |x| unsafe { share_pulled(class, x) }),
        );
    }
    lazy_classed(class, borrowed)
}

/// Lazy borrowed source over a `Vec<i64>`. The source header is retained so
/// unpulled elements stay live. Element replacement is visible, while a
/// length, capacity, or allocation-identity change fails on the next pull.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_lazy_iter_from_vec_i64(source: *mut GosVec) -> *mut GosLazyIterI64 {
    ffi_entry!({
        // SAFETY: `source` is this shim's `Vec` argument, null or live (C-ABI contract).
        unsafe { lazy_from_vec_classed(source, lazy_elem_class::WORD) }
    })
}

/// Lazy borrowed source over a `Vec<String>`. Each pull hands the puller a
/// share of the element, so the stream's consumers own what they pull.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_lazy_iter_from_vec_str(source: *mut GosVec) -> *mut GosLazyIterI64 {
    ffi_entry!({
        // SAFETY: `source` is this shim's `Vec` argument, null or live (C-ABI contract).
        unsafe { lazy_from_vec_classed(source, lazy_elem_class::STRING) }
    })
}

/// Lazy borrowed source over a vector of handles of `class`, one of
/// [`gossamer_abi::lazy_class`]. Each pull hands the puller an element of its
/// own.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_lazy_iter_from_vec_held(
    source: *mut GosVec,
    class: i64,
) -> *mut GosLazyIterI64 {
    ffi_entry!({
        // SAFETY: `source` is this shim's `Vec` argument, null or live (C-ABI contract).
        unsafe { lazy_from_vec_classed(source, lazy_elem_class::held(class)) }
    })
}

/// Lazy borrowed source over a `Vec<T>` whose element is wider than one slot.
/// Each pull yields the address of a counted copy of the element when
/// `counted`, and otherwise the address of the element's storage inside the
/// retained source; either is the shape a callback over an eager multi-slot
/// sequence receives.
struct BorrowedGosVecAggr {
    source: *mut GosVec,
    /// A copy-on-write copy of the source, made when elements are read in place.
    /// Writes to the source cannot change or free it.
    lent: *mut GosVec,
    /// The flag of [`DirectElements::Source`].
    asked: std::sync::Arc<std::sync::atomic::AtomicBool>,
    counted: bool,
    generation: u64,
    mutation_generation: u64,
    len: i64,
    index: i64,
}

impl Iterator for BorrowedGosVecAggr {
    type Item = i64;

    fn next(&mut self) -> Option<Self::Item> {
        if self.source.is_null() || self.index >= self.len {
            return None;
        }
        // SAFETY: construction retains the source header until this state is
        // dropped, so the buffer the addresses point into stays live.
        let source = unsafe { &*self.source };
        if crate::c_abi::vec::vec_mutation_stamp(source)
            != (self.generation, self.mutation_generation)
            || source.len != self.len
        {
            crate::c_abi::panic::panic_text(
                "borrowed Vec source was structurally mutated during iteration",
            );
        }
        let slot = if self.counted && self.asked.load(std::sync::atomic::Ordering::Relaxed) {
            // SAFETY: `source` is live (above).
            unsafe { self.lend() }
        } else if self.counted {
            // SAFETY: `index` is in `[0, len)` against this same live header.
            unsafe { crate::c_abi::vec::vec_elem_shared_payload_word(source, self.index) }
        } else {
            // SAFETY: `index` is in `[0, len)` against this same live header.
            unsafe { crate::c_abi::signal::gos_rt_vec_get_ptr(self.source, self.index) as i64 }
        };
        self.index += 1;
        Some(slot)
    }
}

impl BorrowedGosVecAggr {
    /// The address of the current element in `lent`.
    ///
    /// # Safety
    ///
    /// The source is live and `index` is below its length.
    unsafe fn lend(&mut self) -> i64 {
        if self.lent.is_null() {
            // SAFETY: the source is live (caller).
            self.lent = unsafe { crate::c_abi::string::gos_rt_vec_clone(self.source) };
        }
        // SAFETY: `lent` holds the source's elements, as many as it has.
        unsafe { crate::c_abi::signal::gos_rt_vec_get_ptr(self.lent, self.index) as i64 }
    }
}

impl Drop for BorrowedGosVecAggr {
    fn drop(&mut self) {
        // SAFETY: `lent` is null or the copy this state made, which it alone holds.
        unsafe { crate::c_abi::map::gos_rt_vec_free(self.lent) };
        // SAFETY: construction retained exactly one source share.
        unsafe { crate::c_abi::map::gos_rt_vec_free(self.source) };
    }
}

/// Borrow `source` as a lazy stream of element addresses.
///
/// This is the multi-slot counterpart of [`gos_rt_lazy_iter_from_vec_i64`]:
/// an element of any width reaches a callback through the address the slot
/// carries. An element held inline in the buffer is handed out as a counted
/// copy, the payload every `Option` of it holds wherever it comes from (an
/// index read, `first`, a mapped stream), so whatever discards a pulled
/// element gives that copy back and never reads the storage around an
/// element it does not own.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_from_vec_aggr(
    source: *mut GosVec,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        if source.is_null() {
            return lazy_classed(lazy_elem_class::AGGR, std::iter::empty());
        }
        // SAFETY: the caller supplies a live GosVec header.
        crate::c_abi::vec::track_vec_mutations(unsafe { &mut *source });
        // SAFETY: as above.
        let header = unsafe { &*source };
        let stamp = crate::c_abi::vec::vec_mutation_stamp(header);
        let counted = crate::c_abi::vec::vec_elem_is_inline_aggregate(header)
            && !crate::c_abi::vec::vec_elem_is_handle(header);
        let tag = LazyElemTag {
            class: if counted {
                lazy_elem_class::AGGR_COUNTED
            } else {
                lazy_elem_class::AGGR
            },
            elem_bytes: header.elem_bytes,
            elem_kind: header.elem_kind,
            source: source.expose_provenance(),
        };
        // SAFETY: retaining the header gives the iterator state its own share
        // until `BorrowedGosVecAggr::drop`.
        unsafe { gos_rt_vec_retain(source) };
        let asked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        // Not worth it for a short vector, or one whose buffer cannot be shared.
        let direct = (counted && crate::c_abi::vec::vec_lends_cheaply(header))
            .then(|| DirectElements::Source(std::sync::Arc::clone(&asked)));
        lazy_tagged_direct(
            tag,
            direct,
            BorrowedGosVecAggr {
                source,
                lent: std::ptr::null_mut(),
                asked,
                counted,
                generation: stamp.0,
                mutation_generation: stamp.1,
                len: header.len,
                index: 0,
            },
        )
    })
}

/// Consume a lazy stream of element addresses into a `GosVec` of the same
/// element shape, copying each element out whole and minting the container's
/// share of any pointer-bearing field.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_collect_aggr(
    iter: *mut GosLazyIterI64,
) -> *mut GosVec {
    ffi_entry_passthrough!({
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (upstream, tag, direct) = unsafe { take_lazy_direct(iter) };
        // Blocks returned by a callback are moved straight into the vec.
        let block_bytes = match direct {
            Some(DirectElements::Block(asked, bytes)) => {
                asked.store(true, std::sync::atomic::Ordering::Relaxed);
                Some(bytes)
            }
            _ => None,
        };
        debug_assert!(
            matches!(
                tag.class,
                lazy_elem_class::AGGR | lazy_elem_class::AGGR_COUNTED
            ),
            "lazy aggregate collect reads a handle of class {}",
            tag.class
        );
        let out =
            { crate::c_abi::vec::gos_rt_vec_with_capacity_typed(tag.elem_bytes, 0, tag.elem_kind) };
        let mut upstream = upstream;
        crate::c_abi::recorded_panic::record_panic(|| {
            for slot in upstream.by_ref() {
                let addr: *const u8 = std::ptr::with_exposed_provenance(slot as usize);
                if addr.is_null() {
                    continue;
                }
                // SAFETY: every yielded address points at one element of a live
                // source whose width is the one the output vec was built with.
                unsafe { gos_rt_vec_push(out, addr) };
                if let Some(bytes) = block_bytes {
                    // SAFETY: `addr` is the block the callback answered, `bytes` long, whose words
                    // the vec now holds and nothing else frees.
                    unsafe { crate::c_abi::gc::gos_rt_aggr_free(addr.cast_mut(), bytes) };
                } else if tag.class == lazy_elem_class::AGGR_COUNTED {
                    // The element's words, and the child shares they carry, now
                    // live in the vec, so the blob goes back without its children.
                    // SAFETY: `addr` is a counted blob whose words the vec now holds.
                    unsafe { crate::c_abi::rc::release_blob_moved(addr.cast_mut()) };
                }
            }
        });
        // The copied slots are raw copies of the source's, so any
        // pointer-bearing field needs the output's own share. Done while the
        // upstream state - and with it the source's retained share - is still
        // alive, so the layout it describes is still there to read.
        if tag.source != 0 {
            let source: *const GosVec = std::ptr::with_exposed_provenance(tag.source);
            // SAFETY: the source header is retained by the upstream state,
            // which is dropped only after this call.
            unsafe {
                if tag.class == lazy_elem_class::AGGR_COUNTED {
                    // Counted copies already hold their own references.
                    crate::c_abi::vec::vec_own_moved_elements(source, out);
                } else {
                    crate::c_abi::vec::vec_share_owned_elements(source, out);
                }
            }
        }
        drop(upstream);
        out
    })
}

/// Lazy borrowed source over a `Vec<f64>`, tagged so the float terminals read
/// each slot as a double. Same borrow contract as the word-slot form.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_lazy_iter_from_vec_f64(source: *mut GosVec) -> *mut GosLazyIterI64 {
    ffi_entry!({
        // SAFETY: `source` is this shim's `Vec` argument, null or live (C-ABI contract).
        unsafe { lazy_from_vec_classed(source, lazy_elem_class::FLOAT) }
    })
}

/// Lazy repeat of an i64 value.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn gos_rt_lazy_iter_repeat_i64(value: i64, n: i64) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        if n < 0 {
            crate::c_abi::panic::panic_text("iter::repeat: count must be non-negative");
        }
        let n = usize::try_from(n).unwrap_or(0);
        lazy_i64(std::iter::repeat_n(value, n))
    })
}

/// Walks a String's Unicode scalars from an owned copy of its text. The
/// cursor keeps the text and a byte position rather than one slot per scalar,
/// so the walk costs the text once instead of eight bytes per character.
struct StrScalars {
    text: String,
    byte_index: usize,
}

impl Iterator for StrScalars {
    type Item = i64;

    fn next(&mut self) -> Option<i64> {
        let c = self.text[self.byte_index..].chars().next()?;
        self.byte_index += c.len_utf8();
        Some(i64::from(u32::from(c)))
    }
}

/// Walks a String's UTF-8 bytes from an owned copy of its text.
struct StrBytes {
    text: String,
    index: usize,
}

impl Iterator for StrBytes {
    type Item = i64;

    fn next(&mut self) -> Option<i64> {
        let byte = *self.text.as_bytes().get(self.index)?;
        self.index += 1;
        Some(i64::from(byte))
    }
}

/// Lazy cursor over a String's Unicode scalars, each yielded as its code
/// point.
///
/// # Safety
/// `s` is a live NUL-terminated string pointer or null.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_str_chars(
    s: *const c_char,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
        let text = unsafe { crate::c_abi::gos_str_arg_string(s) };
        lazy_i64(StrScalars {
            text,
            byte_index: 0,
        })
    })
}

/// Lazy cursor over a String's UTF-8 bytes.
///
/// # Safety
/// `s` is a live NUL-terminated string pointer or null.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_str_bytes(
    s: *const c_char,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
        let text = unsafe { crate::c_abi::gos_str_arg_string(s) };
        lazy_i64(StrBytes { text, index: 0 })
    })
}

/// Lazy single-item i64 iterator.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn gos_rt_lazy_iter_once_i64(value: i64) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({ lazy_i64(std::iter::once(value)) })
}

/// A stream of `n` shares of `value`. The state takes a share of its own, since
/// the caller's binding may end before the stream is drained.
///
/// # Safety
/// `value` is zero or a live value of the kind `class` names.
unsafe fn lazy_repeat_held(value: i64, n: i64, class: u8) -> *mut GosLazyIterI64 {
    if n < 0 {
        crate::c_abi::panic::panic_text("iter::repeat: count must be non-negative");
    }
    let remaining = usize::try_from(n).unwrap_or(0);
    // SAFETY: `value` is live (caller).
    let value = unsafe { share_pulled(class, value) };
    lazy_classed(
        class,
        RepeatHeld {
            class,
            value,
            remaining,
        },
    )
}

/// Lazy repeat of a `String` `n` times.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_repeat_str(
    value: i64,
    n: i64,
) -> *mut GosLazyIterI64 {
    // SAFETY: a non-zero `value` is a live string body (C-ABI contract).
    ffi_entry_passthrough!({ unsafe { lazy_repeat_held(value, n, lazy_elem_class::STRING) } })
}

/// Lazy single-item `String` iterator.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_once_str(value: i64) -> *mut GosLazyIterI64 {
    // SAFETY: a non-zero `value` is a live string body (C-ABI contract).
    ffi_entry_passthrough!({ unsafe { lazy_repeat_held(value, 1, lazy_elem_class::STRING) } })
}

/// Lazy repeat of a handle of `class` `n` times.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_repeat_held(
    value: i64,
    n: i64,
    class: i64,
) -> *mut GosLazyIterI64 {
    // SAFETY: a non-zero `value` is a live handle of `class` (C-ABI contract).
    ffi_entry_passthrough!({ unsafe { lazy_repeat_held(value, n, lazy_elem_class::held(class)) } })
}

/// Lazy single-item iterator over a handle of `class`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_once_held(
    value: i64,
    class: i64,
) -> *mut GosLazyIterI64 {
    // SAFETY: a non-zero `value` is a live handle of `class` (C-ABI contract).
    ffi_entry_passthrough!({ unsafe { lazy_repeat_held(value, 1, lazy_elem_class::held(class)) } })
}

/// Lazy `take(n)`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_take_i64(
    n: i64,
    iter: *mut GosLazyIterI64,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        if n < 0 {
            crate::c_abi::panic::panic_text("iter::take: count must be non-negative");
        }
        let n = usize::try_from(n).unwrap_or(0);
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (upstream, tag, direct) = unsafe { take_lazy_direct(iter) };
        lazy_tagged_direct(tag, direct, upstream.take(n))
    })
}

/// Lazy `step_by(step)`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_step_by_i64(
    step: i64,
    iter: *mut GosLazyIterI64,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        if step <= 0 {
            crate::c_abi::panic::panic_text("iter::step_by: step must be positive");
        }
        let step = usize::try_from(step).unwrap_or(1);
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (upstream, tag) = unsafe { take_lazy_tagged(iter) };
        if lazy_elem_class::counted(tag.class) {
            return lazy_tagged(
                tag,
                StepByReleasing {
                    upstream,
                    step,
                    started: false,
                    class: tag.class,
                },
            );
        }
        lazy_tagged(tag, upstream.step_by(step))
    })
}

/// Lazy `skip(n)`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_skip_i64(
    n: i64,
    iter: *mut GosLazyIterI64,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        if n < 0 {
            crate::c_abi::panic::panic_text("iter::skip: count must be non-negative");
        }
        let n = usize::try_from(n).unwrap_or(0);
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (upstream, tag) = unsafe { take_lazy_tagged(iter) };
        if lazy_elem_class::counted(tag.class) {
            return lazy_tagged(
                tag,
                SkipReleasing {
                    upstream,
                    remaining: n,
                    class: tag.class,
                },
            );
        }
        lazy_tagged(tag, upstream.skip(n))
    })
}

/// Lazy `chain(other)`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_chain_i64(
    first: *mut GosLazyIterI64,
    second: *mut GosLazyIterI64,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        // SAFETY: `first` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (first, first_tag) = unsafe { take_lazy_tagged(first) };
        // SAFETY: `second` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (second, second_tag) = unsafe { take_lazy_tagged(second) };
        let second_class = second_tag.class;
        let class = first_tag.class;
        debug_assert_eq!(
            class, second_class,
            "iter::chain joins two element classes: {class} and {second_class}"
        );
        // Both sides stream one element type, so either side's source vec
        // describes the layout a collecting terminal reads child shares from;
        // the joined stream names whichever side has one.
        let tag = if first_tag.source == 0 {
            second_tag
        } else {
            first_tag
        };
        lazy_tagged(tag, first.chain(second))
    })
}

/// Lazy `enumerate`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_enumerate_i64(
    iter: *mut GosLazyIterI64,
) -> *mut GosLazyIterPairI64 {
    ffi_entry_passthrough!({
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (upstream, tag) = unsafe { take_lazy_word(iter) };
        lazy_pair_i64(
            [lazy_elem_class::WORD, tag.class],
            upstream
                .enumerate()
                .map(|(idx, value)| (i64::try_from(idx).unwrap_or(i64::MAX), value)),
        )
    })
}

/// Lazy `zip`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_zip_i64(
    left: *mut GosLazyIterI64,
    right: *mut GosLazyIterI64,
) -> *mut GosLazyIterPairI64 {
    ffi_entry_passthrough!({
        // SAFETY: `left` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (left, left_tag) = unsafe { take_lazy_word(left) };
        // SAFETY: `right` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (right, right_tag) = unsafe { take_lazy_word(right) };
        let classes = [left_tag.class, right_tag.class];
        if lazy_elem_class::counted(left_tag.class) {
            return lazy_pair_i64(
                classes,
                ZipReleasing {
                    left,
                    right,
                    left_class: left_tag.class,
                },
            );
        }
        lazy_pair_i64(classes, left.zip(right))
    })
}

/// A share of a closure environment, held for as long as the lazy adapter
/// that calls it.
///
/// A lazy adapter stores its callback's environment and invokes it when the
/// pipeline is finally consumed, which is after the frame that built the
/// adapter has dropped its own share. The share taken here is released when
/// the adapter is.
struct EnvShare(*const u8);

impl EnvShare {
    /// Takes a share of `env`, which must be a reference-counted payload.
    unsafe fn new(env: *const u8) -> Self {
        // SAFETY: this `unsafe fn`'s caller passes `env` live or null, which `gos_rt_rc_retain`
        // accepts.
        unsafe { crate::c_abi::gos_rt_rc_retain(env.cast_mut()) };
        Self(env)
    }

    fn ptr(&self) -> *const u8 {
        self.0
    }
}

impl Drop for EnvShare {
    fn drop(&mut self) {
        // SAFETY: the `EnvShare` holds the share of the environment it gives back here.
        unsafe { crate::c_abi::gos_rt_rc_release(self.0.cast_mut()) };
    }
}

// SAFETY: the environment is a reference-counted blob of code addresses and
// captured values, and the adapter holding this share may be consumed on a
// different worker thread than the one that built it.
unsafe impl Send for EnvShare {}

/// Lazy `map(f)` over word-register elements whose results are of
/// `out_class`.
///
/// The callback reads its argument without taking it, so the pulled element's
/// share is released once the callback has answered; the result is the
/// callback's own value, a fresh share when it is counted.
unsafe fn lazy_map_word(
    env: *const u8,
    iter: *mut GosLazyIterI64,
    out_class: u8,
) -> *mut GosLazyIterI64 {
    type CallFn = unsafe extern "C-unwind" fn(env: *const u8, x: i64) -> i64;
    // SAFETY: this `unsafe fn`'s caller passes `iter` a lazy iterator whose share it consumes.
    let (upstream, tag) = unsafe { take_lazy_read(iter) };
    // SAFETY: this `unsafe fn`'s caller passes `env` live or null, which `lazy_callback` accepts.
    let Some(f) = (unsafe { lazy_callback::<CallFn>(env) }) else {
        return lazy_classed(out_class, std::iter::empty());
    };
    // SAFETY: `env` is this closure's live environment, whose share the adapter keeps.
    let share = unsafe { EnvShare::new(env) };
    let in_class = tag.class;
    lazy_classed(
        out_class,
        // SAFETY: `f` is the closure's entry, and the environment share keeps its environment
        // live.
        upstream.map(move |x| unsafe {
            let pulled = Pulled::new(in_class, x);
            let y = f(share.ptr(), x);
            drop(pulled);
            y
        }),
    )
}

/// Lazy `map(f)`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_map_i64(
    env: *const u8,
    iter: *mut GosLazyIterI64,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        // SAFETY: `env` and `iter` are this shim's arguments; `iter` carries the share this call
        // consumes (C-ABI contract).
        unsafe { lazy_map_word(env, iter, lazy_elem_class::WORD) }
    })
}

/// Lazy `map(f)` whose callback answers a `String`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_map_str(
    env: *const u8,
    iter: *mut GosLazyIterI64,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        // SAFETY: `env` and `iter` are this shim's arguments; `iter` carries the share this call
        // consumes (C-ABI contract).
        unsafe { lazy_map_word(env, iter, lazy_elem_class::STRING) }
    })
}

/// Lazy `map(f)` whose callback answers a handle of `class`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_map_held(
    env: *const u8,
    iter: *mut GosLazyIterI64,
    class: i64,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        // SAFETY: `env` and `iter` are this shim's arguments; `iter` carries the share this call
        // consumes (C-ABI contract).
        unsafe { lazy_map_word(env, iter, lazy_elem_class::held(class)) }
    })
}

/// Lazy `filter_map(f)` over word-register elements whose callback answers an
/// `Option` carrying a payload of `out_class`.
///
/// The callback reads its argument without taking it, so the pulled element's
/// share is released once it has answered; a `Some` payload is the callback's
/// own value, a fresh share when it is counted, and a `None` holds nothing.
unsafe fn lazy_filter_map_word(
    env: *const u8,
    iter: *mut GosLazyIterI64,
    out_class: u8,
) -> *mut GosLazyIterI64 {
    type OptionFn = unsafe extern "C-unwind" fn(env: *const u8, x: i64) -> i128;
    // SAFETY: this `unsafe fn`'s caller passes `iter` a lazy iterator whose share it consumes.
    let (upstream, tag) = unsafe { take_lazy_read(iter) };
    // SAFETY: this `unsafe fn`'s caller passes `env` live or null, which `lazy_callback` accepts.
    let Some(f) = (unsafe { lazy_callback::<OptionFn>(env) }) else {
        return lazy_classed(out_class, std::iter::empty());
    };
    // SAFETY: `env` is this closure's live environment, whose share the adapter keeps.
    let share = unsafe { EnvShare::new(env) };
    let in_class = tag.class;
    lazy_classed(
        out_class,
        // SAFETY: `f` is the closure's entry, and the environment share keeps its environment
        // live.
        upstream.filter_map(move |x| unsafe {
            let pulled = Pulled::new(in_class, x);
            let answer = f(share.ptr(), x);
            drop(pulled);
            (super::result::gos_rt_result_disc(answer) == 0)
                .then(|| super::result::gos_rt_result_payload(answer))
        }),
    )
}

/// Lazy `filter_map(f)` whose callback answers `Option<i64>`, `Option<bool>`,
/// or `Option<char>`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_filter_map_i64(
    env: *const u8,
    iter: *mut GosLazyIterI64,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        // SAFETY: `env` and `iter` are this shim's arguments; `iter` carries the share this call
        // consumes (C-ABI contract).
        unsafe { lazy_filter_map_word(env, iter, lazy_elem_class::WORD) }
    })
}

/// Lazy `filter_map(f)` whose callback answers `Option<String>`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_filter_map_str(
    env: *const u8,
    iter: *mut GosLazyIterI64,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        // SAFETY: `env` and `iter` are this shim's arguments; `iter` carries the share this call
        // consumes (C-ABI contract).
        unsafe { lazy_filter_map_word(env, iter, lazy_elem_class::STRING) }
    })
}

/// Lazy `map(f)` whose callback answers a struct, tuple, or array.
///
/// Such a callback returns the address of the element's flat slot block, a
/// collector-owned allocation, so the state yields that address and a consumer
/// reads the element through it. `out_bytes` is the element's width, which a
/// terminal that rebuilds storage strides by.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_map_aggr(
    env: *const u8,
    iter: *mut GosLazyIterI64,
    out_bytes: i64,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (upstream, in_tag) = unsafe { take_lazy_read(iter) };
        let elem_bytes = mapped_stride(out_bytes);
        // An aggregate one word wide is still addressed, which only its kind
        // tells a rebuilt vec; a wider one is inline by its width.
        let elem_kind = crate::c_abi::vec::flat_aggregate_kind(elem_bytes);
        let tag = LazyElemTag {
            class: lazy_elem_class::AGGR,
            elem_bytes,
            elem_kind,
            source: 0,
        };
        type CallFn = unsafe extern "C-unwind" fn(env: *const u8, x: i64) -> i64;
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `lazy_callback` accepts.
        let Some(f) = (unsafe { lazy_callback::<CallFn>(env) }) else {
            return lazy_tagged(tag, std::iter::empty());
        };
        // SAFETY: `env` is this closure's live environment, whose share the adapter keeps.
        let share = unsafe { EnvShare::new(env) };
        let in_class = in_tag.class;
        lazy_tagged(
            tag,
            // SAFETY: `f` is the closure's entry, and the environment share keeps its environment
            // live.
            upstream.map(move |x| unsafe {
                let pulled = Pulled::new(in_class, x);
                let y = f(share.ptr(), x);
                drop(pulled);
                y
            }),
        )
    })
}

/// Lazy `map(f)` whose callback answers an `Option` or a `Result`.
///
/// Each answer moves, with the payload share it carries, into a counted
/// two-word blob of the stream's layout, and the stream hands out the blob's
/// address: the one form a lazy stream carries an element wider than a slot
/// in. A consumer that stops pulling stops the calls with it.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_map_carrier(
    env: *const u8,
    iter: *mut GosLazyIterI64,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        type CarrierFn = unsafe extern "C-unwind" fn(env: *const u8, x: i64) -> i128;
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (upstream, in_tag) = unsafe { take_lazy_read(iter) };
        let tag = LazyElemTag {
            class: lazy_elem_class::AGGR_COUNTED,
            elem_bytes: 16,
            elem_kind: 0,
            source: 0,
        };
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `lazy_callback` accepts.
        let Some(f) = (unsafe { lazy_callback::<CarrierFn>(env) }) else {
            return lazy_tagged(tag, std::iter::empty());
        };
        // SAFETY: `env` is this closure's live environment, whose share the adapter keeps.
        let share = unsafe { EnvShare::new(env) };
        let in_class = in_tag.class;
        let layout = StreamLayout::default();
        let copies = layout.clone();
        lazy_with_layout(
            tag,
            layout,
            // SAFETY: `f` is the closure's entry, and the environment share keeps its environment
            // live.
            upstream.map(move |x| unsafe {
                let pulled = Pulled::new(in_class, x);
                let answer = f(share.ptr(), x);
                drop(pulled);
                let words = [
                    super::result::gos_rt_result_disc(answer),
                    super::result::gos_rt_result_payload(answer),
                ];
                // SAFETY: `words` is the 16-byte carrier the callback handed over, laid out as
                // the stream's layout describes; the copy takes its share.
                copies.copy_moving(words.as_ptr().cast(), 16)
            }),
        )
    })
}

/// Names the layout of a stream's counted elements.
///
/// A stream that already counts them records it. For a lazy `map` over struct,
/// tuple, or array results it makes each element a
/// counted share its consumer owns.
///
/// The callback answers a block it allocated and no one owns. Each pull moves
/// that block's words, with the child shares they carry, into a copy blob
/// `meta` describes, so a consumer that discards an element releases it and
/// one that keeps an element keeps a counted value. Only a mapped stream is
/// converted: a stream borrowed from a vec already has an owner.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_set_elem_meta(
    iter: *mut GosLazyIterI64,
    meta: *const i64,
) {
    ffi_entry_passthrough!({
        if iter.is_null() || meta.is_null() {
            return;
        }
        // SAFETY: the caller hands over a live lazy handle it still owns.
        let state = unsafe { &mut *iter };
        if let Some(layout) = &state.layout {
            layout.0.store(meta.expose_provenance(), Ordering::Relaxed);
            return;
        }
        if state.tag.class != lazy_elem_class::AGGR || state.tag.source != 0 {
            return;
        }
        let bytes = u64::from(state.tag.elem_bytes).div_ceil(8) * 8;
        let meta_addr = meta.expose_provenance();
        let upstream = std::mem::replace(&mut state.inner, Box::new(std::iter::empty()));
        let asked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        state.direct = Some(DirectElements::Block(std::sync::Arc::clone(&asked), bytes));
        state.inner = Box::new(upstream.map(move |word| {
            let block: *mut u8 = std::ptr::with_exposed_provenance_mut(word as usize);
            if block.is_null() || asked.load(std::sync::atomic::Ordering::Relaxed) {
                return word;
            }
            let meta: *const i64 = std::ptr::with_exposed_provenance(meta_addr);
            // SAFETY: the block holds `bytes` of one element the callback built,
            // and the blob takes the shares its words carry.
            let blob = unsafe { crate::c_abi::rc::gos_rt_rc_alloc_move(bytes, meta, block) };
            if blob.is_null() {
                eprintln!(
                    "gossamer runtime: OOM counting a mapped element ({bytes} bytes); aborting"
                );
                std::process::abort();
            }
            // SAFETY: `block` is the heap copy the callback answered, `bytes` long, which nothing
            // else frees.
            unsafe { crate::c_abi::gc::gos_rt_aggr_free(block, bytes) };
            blob.expose_provenance() as i64
        }));
        state.tag.class = lazy_elem_class::AGGR_COUNTED;
    });
}

/// Lazy `filter(p)`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_filter_i64(
    env: *const u8,
    iter: *mut GosLazyIterI64,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (upstream, tag) = unsafe { take_lazy_word(iter) };
        if env.is_null() {
            return lazy_i64(std::iter::empty());
        }
        type PredFn = unsafe extern "C-unwind" fn(env: *const u8, x: i64) -> bool;
        // SAFETY: `env` is non-null (checked above) and this shim's closure environment, whose
        // first word is its entry address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return lazy_i64(std::iter::empty());
        }
        // SAFETY: a non-zero entry word is the address of a compiled closure of the signature
        // this shim calls it through (C-ABI contract).
        let p: PredFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract); non-null,
        // checked above.
        // SAFETY: `env` is this closure's live environment, whose share the adapter keeps.
        let share = unsafe { EnvShare::new(env) };
        let class = tag.class;
        lazy_tagged(
            tag,
            // SAFETY: `p` is the closure's entry, and the environment share keeps its environment
            // live.
            upstream.filter(move |x| unsafe {
                let pulled = Pulled::new(class, *x);
                let keep = p(share.ptr(), *x);
                if keep {
                    pulled.keep();
                }
                keep
            }),
        )
    })
}

/// Consume a lazy i64 iterator into a `GosVec`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_collect_i64(
    iter: *mut GosLazyIterI64,
) -> *mut GosVec {
    ffi_entry_passthrough!({
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (upstream, tag) = unsafe { take_lazy_tagged(iter) };
        // A counted element's pulled share becomes the vec's, so the vec
        // declares that it owns its elements.
        let out = if tag.class == lazy_elem_class::STRING {
            crate::c_abi::vec::gos_rt_vec_new_typed(8, crate::c_abi::vec::vec_elem_kind::STRING)
        } else {
            gos_rt_vec_new(8)
        };
        crate::c_abi::recorded_panic::record_panic(|| {
            for x in upstream {
                // SAFETY: `out` is the live vec made above.
                unsafe { gos_rt_vec_push_i64(out, x) };
            }
        });
        out
    })
}

/// Consume a lazy pair iterator into a `Vec<(i64, i64)>`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_collect_pair_i64(
    iter: *mut GosLazyIterPairI64,
) -> *mut GosVec {
    ffi_entry_passthrough!({
        let out = gos_rt_vec_new(16);
        // SAFETY: `iter` is this shim's pair iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (pairs, _classes) = unsafe { take_lazy_pair_i64(iter) };
        crate::c_abi::recorded_panic::record_panic(|| {
            for (a, b) in pairs {
                let slot: [i64; 2] = [a, b];
                // SAFETY: `out` is the live 16-byte-element vec made above.
                unsafe { gos_rt_vec_push(out, slot.as_ptr().cast::<u8>()) };
            }
        });
        out
    })
}

/// Count a lazy i64 iterator.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_count_i64(iter: *mut GosLazyIterI64) -> i64 {
    ffi_entry_passthrough!({
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (upstream, tag) = unsafe { take_lazy_tagged(iter) };
        if !lazy_elem_class::counted(tag.class) {
            return i64::try_from(upstream.count()).unwrap_or(i64::MAX);
        }
        let mut count = 0i64;
        for x in upstream {
            // SAFETY: each pulled element carries a share of the class `tag.class` names, given
            // back here.
            unsafe { release_pulled(tag.class, x) };
            count = count.saturating_add(1);
        }
        count
    })
}

/// Count a lazy pair iterator.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_count_pair_i64(
    iter: *mut GosLazyIterPairI64,
) -> i64 {
    ffi_entry_passthrough!({
        // SAFETY: `iter` is this shim's pair iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (pairs, [first, second]) = unsafe { take_lazy_pair_i64(iter) };
        let mut count = 0i64;
        for (a, b) in pairs {
            // SAFETY: each pulled pair carries shares of the classes `first` and `second` name,
            // given back here.
            unsafe {
                release_pulled(first, a);
                release_pulled(second, b);
            }
            count = count.saturating_add(1);
        }
        count
    })
}

/// Sum a lazy i64 iterator.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_sum_i64(iter: *mut GosLazyIterI64) -> i64 {
    ffi_entry_passthrough!({
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        unsafe { take_lazy_i64(iter) }.fold(0i64, i64::wrapping_add)
    })
}

/// Product of a lazy i64 iterator.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_product_i64(iter: *mut GosLazyIterI64) -> i64 {
    ffi_entry_passthrough!({
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        unsafe { take_lazy_i64(iter) }.fold(1i64, i64::wrapping_mul)
    })
}

/// Sum of a lazy i64 iterator, raising the language's integer overflow panic
/// where the sum leaves `i64`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_sum_i64_checked(iter: *mut GosLazyIterI64) -> i64 {
    // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes (C-ABI
    // contract).
    ffi_entry_passthrough!({ checked_sum_i64(unsafe { take_lazy_i64(iter) }) })
}

/// Product of a lazy i64 iterator, raising the language's integer overflow
/// panic where the product leaves `i64`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_product_i64_checked(
    iter: *mut GosLazyIterI64,
) -> i64 {
    // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes (C-ABI
    // contract).
    ffi_entry_passthrough!({ checked_product_i64(unsafe { take_lazy_i64(iter) }) })
}

/// The least (or, with `greatest`, the greatest) element of a word-register
/// stream as `Option<T>` in the packed carrier.
///
/// An integer orders by its word. A `String` orders by its text, and every
/// element that loses is released, leaving the caller the winner's share. Ties
/// keep the first minimum and the last maximum, as `Iterator::min` and
/// `Iterator::max` do.
unsafe fn lazy_word_extreme(iter: *mut GosLazyIterI64, greatest: bool) -> i128 {
    // SAFETY: this `unsafe fn`'s caller passes `iter` a lazy iterator whose share it consumes.
    let (upstream, tag) = unsafe { take_lazy_tagged(iter) };
    let best = match tag.class {
        lazy_elem_class::WORD => {
            if greatest {
                upstream.max()
            } else {
                upstream.min()
            }
        }
        lazy_elem_class::STRING => {
            let mut best: Option<i64> = None;
            for x in upstream {
                let Some(current) = best else {
                    best = Some(x);
                    continue;
                };
                let text = |word: i64| -> *const c_char {
                    std::ptr::with_exposed_provenance(word as usize)
                };
                let order =
                    // SAFETY: pulled words of a string iterator are null or live string bodies,
                    // which the comparison accepts.
                    unsafe { crate::c_abi::string::gos_rt_str_compare(text(x), text(current)) };
                let replaces = if greatest { order >= 0 } else { order < 0 };
                if replaces {
                    // SAFETY: `current` carries a share of the class `tag.class` names, given
                    // back as it is replaced.
                    unsafe { release_pulled(tag.class, current) };
                    best = Some(x);
                } else {
                    // SAFETY: `x` carries a share of the class `tag.class` names, given back as
                    // it loses.
                    unsafe { release_pulled(tag.class, x) };
                }
            }
            best
        }
        other => class_mismatch(other, lazy_elem_class::WORD),
    };
    match best {
        Some(value) => gos_rt_result_new(0, value),
        None => gos_rt_result_new(1, 0),
    }
}

/// Minimum of a lazy i64 or `String` iterator as `Option<T>`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_min_i64(iter: *mut GosLazyIterI64) -> i128 {
    ffi_entry_passthrough!({
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        unsafe { lazy_word_extreme(iter, false) }
    })
}

/// Maximum of a lazy i64 or `String` iterator as `Option<T>`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_max_i64(iter: *mut GosLazyIterI64) -> i128 {
    ffi_entry_passthrough!({
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        unsafe { lazy_word_extreme(iter, true) }
    })
}

/// Fold a lazy i64 iterator with an i64 accumulator.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_fold_i64(
    init: i64,
    env: *const u8,
    iter: *mut GosLazyIterI64,
) -> i64 {
    ffi_entry_passthrough!({
        if env.is_null() {
            return init;
        }
        type FoldFn = unsafe extern "C-unwind" fn(env: *const u8, acc: i64, x: i64) -> i64;
        // SAFETY: `env` is non-null (checked above) and this shim's closure environment, whose
        // first word is its entry address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return init;
        }
        // SAFETY: a non-zero entry word is the address of a compiled closure of the signature
        // this shim calls it through (C-ABI contract).
        let f: FoldFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        let mut acc = init;
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (upstream, tag) = unsafe { take_lazy_word(iter) };
        for x in upstream {
            // SAFETY: `x` is a pulled element of the class `tag.class`, released when the
            // callback returns or panics.
            let pulled = unsafe { Pulled::new(tag.class, x) };
            // SAFETY: `env` is the closure's live environment, passed as the closure ABI
            // requires.
            acc = unsafe { f(env, acc, x) };
            drop(pulled);
        }
        acc
    })
}

/// Short-circuiting `any` over a lazy i64 iterator.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_any_i64(
    env: *const u8,
    iter: *mut GosLazyIterI64,
) -> i64 {
    ffi_entry_passthrough!({
        if env.is_null() {
            return 0;
        }
        type PredFn = unsafe extern "C-unwind" fn(env: *const u8, x: i64) -> bool;
        // SAFETY: `env` is non-null (checked above) and this shim's closure environment, whose
        // first word is its entry address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return 0;
        }
        // SAFETY: a non-zero entry word is the address of a compiled closure of the signature
        // this shim calls it through (C-ABI contract).
        let p: PredFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (upstream, tag) = unsafe { take_lazy_word(iter) };
        for x in upstream {
            // SAFETY: `x` is a pulled element of the class `tag.class`, released when the
            // callback returns or panics.
            let pulled = unsafe { Pulled::new(tag.class, x) };
            // SAFETY: `env` is the closure's live environment, passed as the closure ABI
            // requires.
            let hit = unsafe { p(env, x) };
            drop(pulled);
            if hit {
                return 1;
            }
        }
        0
    })
}

/// Short-circuiting `all` over a lazy i64 iterator.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_all_i64(
    env: *const u8,
    iter: *mut GosLazyIterI64,
) -> i64 {
    ffi_entry_passthrough!({
        if env.is_null() {
            return 1;
        }
        type PredFn = unsafe extern "C-unwind" fn(env: *const u8, x: i64) -> bool;
        // SAFETY: `env` is non-null (checked above) and this shim's closure environment, whose
        // first word is its entry address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return 1;
        }
        // SAFETY: a non-zero entry word is the address of a compiled closure of the signature
        // this shim calls it through (C-ABI contract).
        let p: PredFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (upstream, tag) = unsafe { take_lazy_word(iter) };
        for x in upstream {
            // SAFETY: `x` is a pulled element of the class `tag.class`, released when the
            // callback returns or panics.
            let pulled = unsafe { Pulled::new(tag.class, x) };
            // SAFETY: `env` is the closure's live environment, passed as the closure ABI
            // requires.
            let hit = unsafe { p(env, x) };
            drop(pulled);
            if !hit {
                return 0;
            }
        }
        1
    })
}

/// Short-circuiting `find` over a lazy i64 iterator. Returns `Option<i64>`
/// using the runtime Result/Option i128 carrier, with disc 0 for Some and
/// disc 1 for None.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_find_i64(
    env: *const u8,
    iter: *mut GosLazyIterI64,
) -> i128 {
    ffi_entry_passthrough!({
        if env.is_null() {
            return gos_rt_result_new(1, 0);
        }
        type PredFn = unsafe extern "C-unwind" fn(env: *const u8, x: i64) -> bool;
        // SAFETY: `env` is non-null (checked above) and this shim's closure environment, whose
        // first word is its entry address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: a non-zero entry word is the address of a compiled closure of the signature
        // this shim calls it through (C-ABI contract).
        let p: PredFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (upstream, tag) = unsafe { take_lazy_word(iter) };
        for x in upstream {
            // SAFETY: `x` is a pulled element of the class `tag.class`, released when the
            // callback returns false or panics.
            let pulled = unsafe { Pulled::new(tag.class, x) };
            // SAFETY: `env` is the closure's live environment, passed as the closure ABI
            // requires.
            if unsafe { p(env, x) } {
                pulled.keep();
                return gos_rt_result_new(0, x);
            }
        }
        gos_rt_result_new(1, 0)
    })
}

/// Lazy repeat of an f64 value.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn gos_rt_lazy_iter_repeat_f64(value: f64, n: i64) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        if n < 0 {
            crate::c_abi::panic::panic_text("iter::repeat: count must be non-negative");
        }
        let n = usize::try_from(n).unwrap_or(0);
        lazy_f64(std::iter::repeat_n(value, n))
    })
}

/// Lazy single-item f64 iterator.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn gos_rt_lazy_iter_once_f64(value: f64) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({ lazy_f64(std::iter::once(value)) })
}

/// Advance a float-carrying lazy iterator without consuming the handle.
///
/// Returns `Option<f64>` in the packed i128 carrier; the payload word holds the
/// element's float bits, which is the representation an `Option<f64>` slot uses.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_next_f64(iter: *mut GosLazyIterI64) -> i128 {
    ffi_entry_passthrough!({
        if iter.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: the handle remains owned by the caller; this only advances
        // the state in place.
        let state = unsafe { &mut *iter };
        debug_assert_eq!(
            state.tag.class,
            lazy_elem_class::FLOAT,
            "lazy iterator element class mismatch on next()"
        );
        match state.inner.next() {
            Some(bits) => gos_rt_result_new(0, bits),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// Lazy `map(f)` for `f64 -> f64`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_map_f64(
    env: *const u8,
    iter: *mut GosLazyIterI64,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let upstream = unsafe { take_lazy_f64(iter) };
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `lazy_callback` accepts.
        let Some(f) = (unsafe { lazy_callback::<CallF64F64>(env) }) else {
            return lazy_f64(std::iter::empty());
        };
        // SAFETY: `env` is this closure's live environment, whose share the adapter keeps.
        let share = unsafe { EnvShare::new(env) };
        // SAFETY: `f` is the closure's entry, and the environment share keeps its environment
        // live.
        lazy_f64(upstream.map(move |x| unsafe { f(share.ptr(), x) }))
    })
}

/// Lazy `map(f)` from `f64` to a word-register result of `out_class`.
unsafe fn lazy_map_f64_word(
    env: *const u8,
    iter: *mut GosLazyIterI64,
    out_class: u8,
) -> *mut GosLazyIterI64 {
    // SAFETY: this `unsafe fn`'s caller passes `iter` a lazy iterator whose share it consumes.
    let upstream = unsafe { take_lazy_f64(iter) };
    // SAFETY: this `unsafe fn`'s caller passes `env` live or null, which `lazy_callback` accepts.
    let Some(f) = (unsafe { lazy_callback::<CallF64Word>(env) }) else {
        return lazy_classed(out_class, std::iter::empty());
    };
    // SAFETY: `env` is this closure's live environment, whose share the adapter keeps.
    let share = unsafe { EnvShare::new(env) };
    lazy_classed(
        out_class,
        // SAFETY: `f` is the closure's entry, and the environment share keeps its environment
        // live.
        upstream.map(move |x| unsafe { f(share.ptr(), x) }),
    )
}

/// Lazy `map(f)` for `f64 -> i64`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_map_f64_word(
    env: *const u8,
    iter: *mut GosLazyIterI64,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        // SAFETY: `env` and `iter` are this shim's arguments; `iter` carries the share this call
        // consumes (C-ABI contract).
        unsafe { lazy_map_f64_word(env, iter, lazy_elem_class::WORD) }
    })
}

/// Lazy `map(f)` for `f64 -> String`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_map_f64_str(
    env: *const u8,
    iter: *mut GosLazyIterI64,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        // SAFETY: `env` and `iter` are this shim's arguments; `iter` carries the share this call
        // consumes (C-ABI contract).
        unsafe { lazy_map_f64_word(env, iter, lazy_elem_class::STRING) }
    })
}

/// Lazy `map(f)` from `f64` to a handle of `class`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_map_f64_held(
    env: *const u8,
    iter: *mut GosLazyIterI64,
    class: i64,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        // SAFETY: `env` and `iter` are this shim's arguments; `iter` carries the share this call
        // consumes (C-ABI contract).
        unsafe { lazy_map_f64_word(env, iter, lazy_elem_class::held(class)) }
    })
}

/// Lazy `map(f)` for `i64 -> f64`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_map_word_f64(
    env: *const u8,
    iter: *mut GosLazyIterI64,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        // The word reaches the callback in an integer register whether it is
        // an element's value or an aggregate element's address, so both
        // classes are operands here - only a float slot would be read in the
        // wrong register file.
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (upstream, tag) = unsafe { take_lazy_word(iter) };
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `lazy_callback` accepts.
        let Some(f) = (unsafe { lazy_callback::<CallWordF64>(env) }) else {
            return lazy_f64(std::iter::empty());
        };
        // SAFETY: `env` is this closure's live environment, whose share the adapter keeps.
        let share = unsafe { EnvShare::new(env) };
        let in_class = tag.class;
        // SAFETY: `f` is the closure's entry, and the environment share keeps its environment
        // live.
        lazy_f64(upstream.map(move |x| unsafe {
            let pulled = Pulled::new(in_class, x);
            let y = f(share.ptr(), x);
            drop(pulled);
            y
        }))
    })
}

/// Lazy `filter(p)` over f64 elements.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_filter_f64(
    env: *const u8,
    iter: *mut GosLazyIterI64,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let upstream = unsafe { take_lazy_f64(iter) };
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `lazy_callback` accepts.
        let Some(p) = (unsafe { lazy_callback::<PredF64>(env) }) else {
            return lazy_f64(std::iter::empty());
        };
        // SAFETY: `env` is this closure's live environment, whose share the adapter keeps.
        let share = unsafe { EnvShare::new(env) };
        // SAFETY: `p` is the closure's entry, and the environment share keeps its environment
        // live.
        lazy_f64(upstream.filter(move |x| unsafe { p(share.ptr(), *x) }))
    })
}

/// Sum a lazy f64 iterator.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_sum_f64(iter: *mut GosLazyIterI64) -> f64 {
    // Starts from +0.0 as `gos_rt_iter_sum_f64` does.
    ffi_entry_passthrough!({
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        unsafe { take_lazy_f64(iter) }.fold(0.0, |total, value| total + value)
    })
}

/// Product of a lazy f64 iterator.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_product_f64(iter: *mut GosLazyIterI64) -> f64 {
    // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes (C-ABI
    // contract).
    ffi_entry_passthrough!({ unsafe { take_lazy_f64(iter) }.product() })
}

/// Minimum of a lazy f64 iterator as `Option<f64>`, with the payload word
/// holding the winner's float bits.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_min_f64(iter: *mut GosLazyIterI64) -> i128 {
    ffi_entry_passthrough!({
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        match unsafe { take_lazy_f64(iter) }.reduce(f64::min) {
            Some(value) => gos_rt_result_new(0, value.to_bits() as i64),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// Maximum of a lazy f64 iterator as `Option<f64>`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_max_f64(iter: *mut GosLazyIterI64) -> i128 {
    ffi_entry_passthrough!({
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        match unsafe { take_lazy_f64(iter) }.reduce(f64::max) {
            Some(value) => gos_rt_result_new(0, value.to_bits() as i64),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// Fold a lazy f64 iterator with an f64 accumulator.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_fold_f64(
    init: f64,
    env: *const u8,
    iter: *mut GosLazyIterI64,
) -> f64 {
    ffi_entry_passthrough!({
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let upstream = unsafe { take_lazy_f64(iter) };
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `lazy_callback` accepts.
        let Some(f) = (unsafe { lazy_callback::<FoldF64F64>(env) }) else {
            return init;
        };
        let mut acc = init;
        for x in upstream {
            // SAFETY: `env` is the closure's live environment, passed as the closure ABI
            // requires.
            acc = unsafe { f(env, acc, x) };
        }
        acc
    })
}

/// Fold a lazy i64 iterator with an f64 accumulator.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_fold_f64_word(
    init: f64,
    env: *const u8,
    iter: *mut GosLazyIterI64,
) -> f64 {
    ffi_entry_passthrough!({
        // See `gos_rt_lazy_iter_map_word_f64`: the element reaches the
        // callback as a word either way.
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (upstream, tag) = unsafe { take_lazy_word(iter) };
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `lazy_callback` accepts.
        let Some(f) = (unsafe { lazy_callback::<FoldF64Word>(env) }) else {
            return init;
        };
        let mut acc = init;
        for x in upstream {
            // SAFETY: `x` is a pulled element of the class `tag.class`, released when the
            // callback returns or panics.
            let pulled = unsafe { Pulled::new(tag.class, x) };
            // SAFETY: `env` is the closure's live environment, passed as the closure ABI
            // requires.
            acc = unsafe { f(env, acc, x) };
            drop(pulled);
        }
        acc
    })
}

/// Fold a lazy f64 iterator with an i64 accumulator.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_fold_word_f64(
    init: i64,
    env: *const u8,
    iter: *mut GosLazyIterI64,
) -> i64 {
    ffi_entry_passthrough!({
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let upstream = unsafe { take_lazy_f64(iter) };
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `lazy_callback` accepts.
        let Some(f) = (unsafe { lazy_callback::<FoldWordF64>(env) }) else {
            return init;
        };
        let mut acc = init;
        for x in upstream {
            // SAFETY: `env` is the closure's live environment, passed as the closure ABI
            // requires.
            acc = unsafe { f(env, acc, x) };
        }
        acc
    })
}

/// Short-circuiting `any` over a lazy f64 iterator.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_any_f64(
    env: *const u8,
    iter: *mut GosLazyIterI64,
) -> i64 {
    ffi_entry_passthrough!({
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let upstream = unsafe { take_lazy_f64(iter) };
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `lazy_callback` accepts.
        let Some(p) = (unsafe { lazy_callback::<PredF64>(env) }) else {
            return 0;
        };
        // SAFETY: `env` is the closure's live environment, passed as the closure ABI requires.
        i64::from(upstream.into_iter().any(|x| unsafe { p(env, x) }))
    })
}

/// Short-circuiting `all` over a lazy f64 iterator.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_all_f64(
    env: *const u8,
    iter: *mut GosLazyIterI64,
) -> i64 {
    ffi_entry_passthrough!({
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let upstream = unsafe { take_lazy_f64(iter) };
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `lazy_callback` accepts.
        let Some(p) = (unsafe { lazy_callback::<PredF64>(env) }) else {
            return 1;
        };
        // SAFETY: `env` is the closure's live environment, passed as the closure ABI requires.
        i64::from(upstream.into_iter().all(|x| unsafe { p(env, x) }))
    })
}

/// Short-circuiting `find` over a lazy f64 iterator, as `Option<f64>` in the
/// i128 carrier with the payload word holding the match's float bits.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_find_f64(
    env: *const u8,
    iter: *mut GosLazyIterI64,
) -> i128 {
    ffi_entry_passthrough!({
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let upstream = unsafe { take_lazy_f64(iter) };
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `lazy_callback` accepts.
        let Some(p) = (unsafe { lazy_callback::<PredF64>(env) }) else {
            return gos_rt_result_new(1, 0);
        };
        for x in upstream {
            // SAFETY: `env` is the closure's live environment, passed as the closure ABI
            // requires.
            if unsafe { p(env, x) } {
                return gos_rt_result_new(0, x.to_bits() as i64);
            }
        }
        gos_rt_result_new(1, 0)
    })
}

/// Build `Vec<i64>` from the first `n` elements of `v`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_take_i64(n: i64, v: *const GosVec) -> *mut GosVec {
    ffi_entry_passthrough!({
        // SAFETY: `v` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `vec_like_source` accepts.
        let out = unsafe { vec_like_source(v, 0) };
        if n < 0 {
            crate::c_abi::panic::panic_text("iter::take: count must be non-negative");
        }
        if v.is_null() {
            return out;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        let take_n = n.min(vec.len);
        for i in 0..take_n {
            // SAFETY: `i` is below `take_n`, within `v`'s length, and `out` is the live vec made
            // above.
            unsafe { crate::c_abi::vec::vec_push_elem_from(out, v, i) };
        }
        out
    })
}

/// Build `Vec<i64>` dropping the first `n` elements of `v`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_skip_i64(n: i64, v: *const GosVec) -> *mut GosVec {
    ffi_entry_passthrough!({
        // SAFETY: `v` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `vec_like_source` accepts.
        let out = unsafe { vec_like_source(v, 0) };
        if n < 0 {
            crate::c_abi::panic::panic_text("iter::skip: count must be non-negative");
        }
        if v.is_null() {
            return out;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        let start = n.min(vec.len);
        for i in start..vec.len {
            // SAFETY: `i` is below `v`'s length, and `out` is the live vec made above.
            unsafe { crate::c_abi::vec::vec_push_elem_from(out, v, i) };
        }
        out
    })
}

/// Reverse a `Vec<i64>` into a fresh vec.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_iter_reversed_i64(v: *const GosVec) -> *mut GosVec {
    ffi_entry!({
        // SAFETY: `v` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `vec_like_source` accepts.
        let out = unsafe { vec_like_source(v, 0) };
        if v.is_null() {
            return out;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        for i in (0..vec.len).rev() {
            // SAFETY: `i` is below `v`'s length, and `out` is the live vec made above.
            unsafe { crate::c_abi::vec::vec_push_elem_from(out, v, i) };
        }
        out
    })
}

/// Concatenate two `Vec<i64>`s.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_iter_chain_i64(a: *const GosVec, b: *const GosVec) -> *mut GosVec {
    ffi_entry!({
        // SAFETY: `a` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `vec_like_source` accepts.
        let out = unsafe { vec_like_source(a, 0) };
        for v in [a, b] {
            if v.is_null() {
                continue;
            }
            // SAFETY: `v` is non-null (checked above) and one of this shim's live `Vec` arguments
            // (C-ABI contract).
            let vec = unsafe { &*v };
            for i in 0..vec.len {
                // SAFETY: `i` is below `v`'s length, and `out` is the live vec made above.
                unsafe { crate::c_abi::vec::vec_push_elem_from(out, v, i) };
            }
        }
        out
    })
}

/// `iter::dedup(xs)` - drop consecutive duplicate elements.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_iter_dedup_i64(
    v: *const GosVec,
    desc: *const u8,
    has_desc: i64,
) -> *mut GosVec {
    ffi_entry!({
        // SAFETY: `v` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `vec_like_source` accepts.
        let out = unsafe { vec_like_source(v, 0) };
        if v.is_null() {
            return out;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        // Consecutive equality is over the whole element. An element whose
        // slot word is not its value - a String, an enum reached through its
        // node - is compared through the ordering descriptor, which is what
        // makes two equal values built at different addresses one element.
        // The descriptor is a tag stream, not text: its bytes include zero,
        // so the caller says whether one is present rather than the stream
        // being read to a terminator.
        let tags = (has_desc != 0 && !desc.is_null()).then_some(desc);
        let mut prev: Option<i64> = None;
        for i in 0..vec.len {
            // SAFETY: `i` and `j` are below `v`'s length.
            let dup = prev.is_some_and(|j| unsafe { elems_equal(v, i, j, tags) });
            if !dup {
                // SAFETY: `i` is below `v`'s length, and `out` is the live vec made above.
                unsafe { crate::c_abi::vec::vec_push_elem_from(out, v, i) };
                prev = Some(i);
            }
        }
        out
    })
}

/// Whether `v[i]` and `v[j]` are the same value: through the ordering
/// descriptor when one is given, and byte-wise at the element's stride
/// otherwise.
unsafe fn elems_equal(v: *const GosVec, i: i64, j: i64, tags: Option<*const u8>) -> bool {
    let Some(tags) = tags else {
        // SAFETY: this `unsafe fn`'s caller passes `i` and `j` below `v`'s length.
        return unsafe { crate::c_abi::vec::vec_elem_bytes_eq(v, i, v, j) };
    };
    // SAFETY: this `unsafe fn`'s caller passes `i` and `j` below `v`'s length.
    let (a, b) = unsafe {
        (
            crate::c_abi::gos_rt_vec_get_ptr(v, i),
            crate::c_abi::gos_rt_vec_get_ptr(v, j),
        )
    };
    if a.is_null() || b.is_null() {
        return false;
    }
    // SAFETY: `v` is the live vec `a` and `b` index into (caller contract).
    let width = unsafe { (*v).elem_bytes };
    // The tag 2 names a float.
    // SAFETY: `tags` is a compiler-emitted descriptor with at least one byte.
    if width == 4 && unsafe { *tags } == 2 {
        // SAFETY: `a` and `b` address one `f32` each.
        return unsafe { a.cast::<f32>().read_unaligned() == b.cast::<f32>().read_unaligned() };
    }
    if width < 8 {
        // A narrow element (a fieldless enum's discriminant) compares as the
        // word it widens to, the value the descriptor describes.
        // SAFETY: `tags` is a compiler-emitted descriptor with at least one byte.
        let signed = unsafe { *tags } == 0;
        // SAFETY: `a` and `b` address one element of `width` bytes each.
        let (wa, wb) = unsafe {
            (
                crate::c_abi::desc_cmp::narrow_scalar(a, width, signed),
                crate::c_abi::desc_cmp::narrow_scalar(b, width, signed),
            )
        };
        // SAFETY: `wa` and `wb` are words on the stack, laid out as `tags`
        // describes a word-sized element.
        return unsafe {
            crate::c_abi::desc_cmp::gos_rt_desc_eq(
                (&raw const wa).cast(),
                (&raw const wb).cast(),
                tags,
            ) != 0
        };
    }
    // SAFETY: `a` and `b` are non-null elements laid out as `tags` describes.
    unsafe { crate::c_abi::desc_cmp::gos_rt_desc_eq(a, b, tags) != 0 }
}

/// `iter::flatten(xss)` - concatenate a `Vec<Vec<i64>>` into one
/// `Vec<i64>`. Each outer element is an 8-byte `*mut GosVec`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_iter_flatten_i64(v: *const GosVec) -> *mut GosVec {
    ffi_entry!({
        if v.is_null() {
            return gos_rt_vec_new(8);
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let outer = unsafe { &*v };
        // The flattened sequence carries the inner sequence's element, so the
        // result takes its width and kind from the first inner vec present.
        let mut out: *mut GosVec = std::ptr::null_mut();
        for i in 0..outer.len {
            // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
            // contract).
            let inner = unsafe { gos_rt_vec_get_i64(v, i) } as usize as *const GosVec;
            if inner.is_null() {
                continue;
            }
            if out.is_null() {
                // SAFETY: `inner` is non-null (checked above), a live inner vec.
                out = unsafe { vec_like_source(inner, 0) };
            }
            // SAFETY: `inner` is non-null (checked above), a live inner vec.
            let inner_ref = unsafe { &*inner };
            for j in 0..inner_ref.len {
                // SAFETY: `j` is below `inner`'s length, and `out` is the vec made just above.
                unsafe { crate::c_abi::vec::vec_push_elem_from(out, inner, j) };
            }
        }
        if out.is_null() {
            out = gos_rt_vec_new(8);
        }
        out
    })
}

/// `iter::enumerate(xs)` - `Vec<(i64, i64)>` of `(index, value)`.
/// Each element is a 16-byte 2-slot tuple read by the multislot
/// for-loop path (`gos_rt_vec_get_ptr` + `gos_load` at 0 / 8).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_iter_enumerate_i64(v: *const GosVec) -> *mut GosVec {
    ffi_entry!({
        let out = gos_rt_vec_new(16);
        if v.is_null() {
            return out;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        for i in 0..vec.len {
            // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
            // contract).
            let x = unsafe { gos_rt_vec_get_i64(v, i) };
            let slot: [i64; 2] = [i, x];
            // SAFETY: `out` is the live 16-byte-element vec made above.
            unsafe { gos_rt_vec_push(out, slot.as_ptr().cast::<u8>()) };
        }
        out
    })
}

/// `iter::zip(a, b)` - `Vec<(i64, i64)>`, stopping at the shorter
/// input. 16-byte 2-slot tuple elements.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_iter_zip_i64(a: *const GosVec, b: *const GosVec) -> *mut GosVec {
    ffi_entry!({
        let out = gos_rt_vec_new(16);
        if a.is_null() || b.is_null() {
            return out;
        }
        // SAFETY: `a` is a handle from compiled code, checked non-null above and live for the whole call.
        let av = unsafe { &*a };
        // SAFETY: `b` is a handle from compiled code, checked non-null above and live for the whole call.
        let bv = unsafe { &*b };
        let n = av.len.min(bv.len);
        for i in 0..n {
            // SAFETY: `i` is below both vecs' length, and `a` is live (checked above; C-ABI
            // contract).
            let x = unsafe { gos_rt_vec_get_i64(a, i) };
            // SAFETY: `i` is below both vecs' length, and `b` is live (checked above; C-ABI
            // contract).
            let y = unsafe { gos_rt_vec_get_i64(b, i) };
            let slot: [i64; 2] = [x, y];
            // SAFETY: `out` is the live 16-byte-element vec made above.
            unsafe { gos_rt_vec_push(out, slot.as_ptr().cast::<u8>()) };
        }
        out
    })
}

/// `iter::windows(n, xs)` - `Vec<Vec<i64>>` of every contiguous
/// width-`n` window. Empty when `xs` is shorter than `n`. Outer is a
/// VEC-typed vec of inner `*mut GosVec` pointers
/// (recursively freed).
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_windowed_i64(n: i64, v: *const GosVec) -> *mut GosVec {
    ffi_entry_passthrough!({
        let out =
            { crate::c_abi::vec::gos_rt_vec_new_typed(8, crate::c_abi::vec::vec_elem_kind::VEC) };
        if n <= 0 {
            crate::c_abi::panic::panic_text("iter::windows: count must be positive");
        }
        if v.is_null() {
            return out;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        if vec.len < n {
            return out;
        }
        for start in 0..=(vec.len - n) {
            // SAFETY: `v` is live (checked above; C-ABI contract).
            let inner = unsafe { vec_like_source(v, n) };
            for j in 0..n {
                // SAFETY: `start + j` is below `v`'s length, and `inner` is the vec made just
                // above.
                unsafe { crate::c_abi::vec::vec_push_elem_from(inner, v, start + j) };
            }
            let inner_val = inner as i64;
            // SAFETY: `out` is the live vec made above, and `inner_val` one 8-byte element.
            unsafe { gos_rt_vec_push(out, std::ptr::addr_of!(inner_val).cast::<u8>()) };
        }
        out
    })
}

/// `iter::chunks(n, xs)` - `Vec<Vec<i64>>` of consecutive
/// width-`n` chunks; the final chunk may be short.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_chunk_by_size_i64(
    n: i64,
    v: *const GosVec,
) -> *mut GosVec {
    ffi_entry_passthrough!({
        let out =
            { crate::c_abi::vec::gos_rt_vec_new_typed(8, crate::c_abi::vec::vec_elem_kind::VEC) };
        if n <= 0 {
            crate::c_abi::panic::panic_text("iter::chunks: count must be positive");
        }
        if v.is_null() {
            return out;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        let mut start = 0;
        while start < vec.len {
            // SAFETY: `v` is live (checked above; C-ABI contract).
            let inner = unsafe { vec_like_source(v, n) };
            let end = (start + n).min(vec.len);
            for j in start..end {
                // SAFETY: `j` is below `end`, within `v`'s length, and `inner` is the vec made
                // just above.
                unsafe { crate::c_abi::vec::vec_push_elem_from(inner, v, j) };
            }
            let inner_val = inner as i64;
            // SAFETY: `out` is the live vec made above, and `inner_val` one 8-byte element.
            unsafe { gos_rt_vec_push(out, std::ptr::addr_of!(inner_val).cast::<u8>()) };
            start += n;
        }
        out
    })
}

// -- Closure-taking iter helpers. Closure ABI: env pointer with
// fn_addr at env[0]. Each helper transmutes env[0] to a specific
// `(env, args...) -> ret` signature determined by the combinator's
// callback contract.

/// `iter::for_each(f, xs)` - call `f(x)` once per element.
/// Closure body sig: `(env: *const u8, x: i64) -> i64` (return value
/// ignored; using i64 keeps the callback ABI uniform with sort_by).
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_for_each_i64(env: *const u8, v: *const GosVec) {
    ffi_entry_passthrough!({
        if env.is_null() || v.is_null() {
            return;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        if vec.len <= 0 {
            return;
        }
        type CallFn = unsafe extern "C-unwind" fn(env: *const u8, x: i64) -> i64;
        // SAFETY: `env` is non-null (checked above) and this shim's closure environment, whose
        // first word is its entry address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return;
        }
        // SAFETY: a non-zero entry word is the address of a compiled closure of the signature
        // this shim calls it through (C-ABI contract).
        let f: CallFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        for i in 0..vec.len {
            // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
            // contract).
            let x = unsafe { gos_rt_vec_get_i64(v, i) };
            // SAFETY: `env` is the closure's live environment, passed as the closure ABI
            // requires.
            unsafe { f(env, x) };
        }
    });
}

/// `iter::for_each(f, xs)` for `Vec<String>` / `Vec<*ptr>` shape.
/// Closure body sig: `(env: *const u8, x: *const u8) -> i64`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_for_each_ptr(env: *const u8, v: *const GosVec) {
    ffi_entry_passthrough!({
        if env.is_null() || v.is_null() {
            return;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        if vec.len <= 0 {
            return;
        }
        type CallFn = unsafe extern "C-unwind" fn(env: *const u8, x: *const u8) -> i64;
        // SAFETY: `env` is non-null (checked above) and this shim's closure environment, whose
        // first word is its entry address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return;
        }
        // SAFETY: a non-zero entry word is the address of a compiled closure of the signature
        // this shim calls it through (C-ABI contract).
        let f: CallFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        for i in 0..vec.len {
            // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
            // contract).
            let p = unsafe { gos_rt_vec_get_ptr(v, i) };
            // SAFETY: `env` is the closure's live environment, passed as the closure ABI
            // requires.
            unsafe { f(env, p) };
        }
    });
}

/// `iter::map(f, xs)` for `Vec<i64> -> Vec<i64>`.
///
/// Closure body sig: `(env, i64) -> i64`. `out_bytes` is the declared width of
/// the mapped element: a map changes the element type, so the output's stride
/// comes from the call site rather than from the source header.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_map_i64(
    env: *const u8,
    v: *const GosVec,
    out_bytes: i64,
    out_is_block: i64,
) -> *mut GosVec {
    ffi_entry_passthrough!({
        let out = mapped_vec(out_bytes, out_is_block != 0);
        if env.is_null() || v.is_null() {
            return out;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        type CallFn = unsafe extern "C-unwind" fn(env: *const u8, x: i64) -> i64;
        // SAFETY: `env` is non-null (checked above) and this shim's closure environment, whose
        // first word is its entry address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return out;
        }
        // SAFETY: a non-zero entry word is the address of a compiled closure of the signature
        // this shim calls it through (C-ABI contract).
        let f: CallFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        crate::c_abi::recorded_panic::record_panic(|| {
            for i in 0..vec.len {
                // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
                // contract).
                let x = unsafe { gos_rt_vec_get_i64(v, i) };
                // SAFETY: `env` is the closure's live environment, passed as the closure ABI
                // requires.
                let y = unsafe { f(env, x) };
                // SAFETY: `out` is the live vec made above.
                unsafe { push_mapped(out, y, out_bytes, out_is_block != 0) };
            }
        });
        out
    })
}

/// `iter::map(f, xs)` for aggregate elements whose callback receives an
/// address to the element's complete flat-slot storage.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_map_ptr_i64(
    env: *const u8,
    v: *const GosVec,
    out_bytes: i64,
    out_is_block: i64,
) -> *mut GosVec {
    ffi_entry_passthrough!({
        let out = mapped_vec(out_bytes, out_is_block != 0);
        if env.is_null() || v.is_null() {
            return out;
        }
        type CallFn = unsafe extern "C-unwind" fn(env: *const u8, x: *const u8) -> i64;
        // SAFETY: `env` is non-null (checked above) and this shim's closure environment, whose
        // first word is its entry address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return out;
        }
        // SAFETY: a non-zero entry word is the address of a compiled closure of the signature
        // this shim calls it through (C-ABI contract).
        let f: CallFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        // SAFETY: `v` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `gos_rt_vec_len` accepts.
        let len = unsafe { gos_rt_vec_len(v) };
        crate::c_abi::recorded_panic::record_panic(|| {
            for i in 0..len {
                // SAFETY: `i` is below `v`'s length, and `v` is live (checked above; C-ABI contract).
                let x = unsafe { gos_rt_vec_get_ptr(v, i) };
                // SAFETY: `env` is the closure's live environment, passed as the closure ABI
                // requires.
                let y = unsafe { f(env, x) };
                // SAFETY: `out` is the live vec made above.
                unsafe { push_mapped(out, y, out_bytes, out_is_block != 0) };
            }
        });
        out
    })
}

/// `iter::filter(p, xs)` for `Vec<i64>`. Predicate returns i64
/// (truthy = nonzero) to keep the callback ABI uniform.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_filter_i64(
    env: *const u8,
    v: *const GosVec,
) -> *mut GosVec {
    ffi_entry_passthrough!({
        // SAFETY: `v` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `vec_like_source` accepts.
        let out = unsafe { vec_like_source(v, 0) };
        if env.is_null() || v.is_null() {
            return out;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        type PredFn = unsafe extern "C-unwind" fn(env: *const u8, x: i64) -> bool;
        // SAFETY: `env` is non-null (checked above) and this shim's closure environment, whose
        // first word is its entry address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return out;
        }
        // SAFETY: a non-zero entry word is the address of a compiled closure of the signature
        // this shim calls it through (C-ABI contract).
        let p: PredFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        crate::c_abi::recorded_panic::record_panic(|| {
            for i in 0..vec.len {
                // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
                // contract).
                let x = unsafe { gos_rt_vec_get_i64(v, i) };
                // SAFETY: `env` is the closure's live environment, passed as the closure ABI
                // requires.
                if unsafe { p(env, x) } {
                    // SAFETY: `out` is the live vec made above.
                    unsafe { gos_rt_vec_push_i64(out, x) };
                }
            }
        });
        // The kept slots are raw copies of the source's; when the source
        // owns pointer-bearing elements the result must hold its own
        // shares (and carry the same element kind) or the source's free
        // would dangle every survivor.
        // SAFETY: `v` is live, and `out` holds raw copies of some of its elements.
        unsafe { crate::c_abi::vec::vec_share_owned_elements(v, out) };
        out
    })
}

/// `iter::for_each(f, xs)` for `Vec<f64>`. Element bits are read as an
/// 8-byte word and reinterpreted as `f64` so the closure receives the
/// value in the float ABI (an `f64` param rides an SSE register, not the
/// integer register `f(env, x: i64)` would fill).
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_for_each_f64(env: *const u8, v: *const GosVec) {
    ffi_entry_passthrough!({
        if env.is_null() || v.is_null() {
            return;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        if vec.len <= 0 {
            return;
        }
        type CallFn = unsafe extern "C-unwind" fn(env: *const u8, x: f64) -> i64;
        // SAFETY: `env` is non-null (checked above) and this shim's closure environment, whose
        // first word is its entry address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return;
        }
        // SAFETY: a non-zero entry word is the address of a compiled closure of the signature
        // this shim calls it through (C-ABI contract).
        let f: CallFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        for i in 0..vec.len {
            // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
            // contract).
            let x = f64::from_bits(unsafe { gos_rt_vec_get_i64(v, i) } as u64);
            // SAFETY: `env` is the closure's live environment, passed as the closure ABI
            // requires.
            unsafe { f(env, x) };
        }
    });
}

/// `iter::map(f, xs)` for `Vec<f64> -> Vec<f64>`. Reads each element's
/// bits as `f64`, calls the float-ABI closure, and stores the result
/// bits back into the new Vec. The input and output register class each
/// pick their own shim (an `f64` rides an SSE register, an `i64` /
/// pointer an integer one) - a mismatched pairing would read the result
/// out of the wrong register.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_map_f64(
    env: *const u8,
    v: *const GosVec,
) -> *mut GosVec {
    ffi_entry_passthrough!({
        let out = gos_rt_vec_new(8);
        if env.is_null() || v.is_null() {
            return out;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        type CallFn = unsafe extern "C-unwind" fn(env: *const u8, x: f64) -> f64;
        // SAFETY: `env` is non-null (checked above) and this shim's closure environment, whose
        // first word is its entry address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return out;
        }
        // SAFETY: a non-zero entry word is the address of a compiled closure of the signature
        // this shim calls it through (C-ABI contract).
        let f: CallFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        crate::c_abi::recorded_panic::record_panic(|| {
            for i in 0..vec.len {
                // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
                // contract).
                let x = f64::from_bits(unsafe { gos_rt_vec_get_i64(v, i) } as u64);
                // SAFETY: `env` is the closure's live environment, passed as the closure ABI
                // requires.
                let y = unsafe { f(env, x) };
                // SAFETY: `out` is the live vec made above.
                unsafe { gos_rt_vec_push_i64(out, y.to_bits() as i64) };
            }
        });
        out
    })
}

/// `iter::map(f, xs)` for `Vec<f64> -> Vec<i64 / ptr>` - an `f64`
/// element mapped to an integer-register result (`|x| x as i64`,
/// `|x| format!("{}", x)`).
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_map_f64_word(
    env: *const u8,
    v: *const GosVec,
    out_bytes: i64,
    out_is_block: i64,
) -> *mut GosVec {
    ffi_entry_passthrough!({
        let out = mapped_vec(out_bytes, out_is_block != 0);
        if env.is_null() || v.is_null() {
            return out;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        type CallFn = unsafe extern "C-unwind" fn(env: *const u8, x: f64) -> i64;
        // SAFETY: `env` is non-null (checked above) and this shim's closure environment, whose
        // first word is its entry address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return out;
        }
        // SAFETY: a non-zero entry word is the address of a compiled closure of the signature
        // this shim calls it through (C-ABI contract).
        let f: CallFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        crate::c_abi::recorded_panic::record_panic(|| {
            for i in 0..vec.len {
                // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
                // contract).
                let x = f64::from_bits(unsafe { gos_rt_vec_get_i64(v, i) } as u64);
                // SAFETY: `env` is the closure's live environment, passed as the closure ABI
                // requires.
                let y = unsafe { f(env, x) };
                // SAFETY: `out` is the live vec made above.
                unsafe { push_mapped(out, y, out_bytes, out_is_block != 0) };
            }
        });
        out
    })
}

/// `iter::map(f, xs)` for `Vec<i64 / ptr> -> Vec<f64>` - an
/// integer-register element mapped to an `f64` result (`|i| i as f64`).
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_map_word_f64(
    env: *const u8,
    v: *const GosVec,
) -> *mut GosVec {
    ffi_entry_passthrough!({
        let out = gos_rt_vec_new(8);
        if env.is_null() || v.is_null() {
            return out;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        type CallFn = unsafe extern "C-unwind" fn(env: *const u8, x: i64) -> f64;
        // SAFETY: `env` is non-null (checked above) and this shim's closure environment, whose
        // first word is its entry address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return out;
        }
        // SAFETY: a non-zero entry word is the address of a compiled closure of the signature
        // this shim calls it through (C-ABI contract).
        let f: CallFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        crate::c_abi::recorded_panic::record_panic(|| {
            for i in 0..vec.len {
                // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
                // contract).
                let x = unsafe { gos_rt_vec_get_i64(v, i) };
                // SAFETY: `env` is the closure's live environment, passed as the closure ABI
                // requires.
                let y = unsafe { f(env, x) };
                // SAFETY: `out` is the live vec made above.
                unsafe { gos_rt_vec_push_i64(out, y.to_bits() as i64) };
            }
        });
        out
    })
}

/// `iter::filter(p, xs)` for `Vec<f64>`. The kept elements are the
/// original bit patterns; only the predicate sees the reinterpreted
/// `f64` value.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_filter_f64(
    env: *const u8,
    v: *const GosVec,
) -> *mut GosVec {
    ffi_entry_passthrough!({
        // SAFETY: `v` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `vec_like_source` accepts.
        let out = unsafe { vec_like_source(v, 0) };
        if env.is_null() || v.is_null() {
            return out;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        type PredFn = unsafe extern "C-unwind" fn(env: *const u8, x: f64) -> bool;
        // SAFETY: `env` is non-null (checked above) and this shim's closure environment, whose
        // first word is its entry address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return out;
        }
        // SAFETY: a non-zero entry word is the address of a compiled closure of the signature
        // this shim calls it through (C-ABI contract).
        let p: PredFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        crate::c_abi::recorded_panic::record_panic(|| {
            for i in 0..vec.len {
                // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
                // contract).
                let bits = unsafe { gos_rt_vec_get_i64(v, i) };
                // SAFETY: `env` is the closure's live environment, passed as the closure ABI
                // requires.
                if unsafe { p(env, f64::from_bits(bits as u64)) } {
                    // SAFETY: `out` is the live vec made above.
                    unsafe { gos_rt_vec_push_i64(out, bits) };
                }
            }
        });
        out
    })
}

/// `iter::any(p, xs)` over a `Vec<f64>`: the slot bits are reinterpreted as
/// `f64` so the predicate sees the float value rather than its bit pattern.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_any_f64(env: *const u8, v: *const GosVec) -> i64 {
    ffi_entry_passthrough!({
        if env.is_null() || v.is_null() {
            return 0;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        type PredFn = unsafe extern "C-unwind" fn(env: *const u8, x: f64) -> bool;
        // SAFETY: `env` is non-null (checked above) and this shim's closure environment, whose
        // first word is its entry address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return 0;
        }
        // SAFETY: a non-zero entry word is the address of a compiled closure of the signature
        // this shim calls it through (C-ABI contract).
        let p: PredFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        for i in 0..vec.len {
            // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
            // contract).
            let bits = unsafe { gos_rt_vec_get_i64(v, i) };
            // SAFETY: `env` is the closure's live environment, passed as the closure ABI
            // requires.
            if unsafe { p(env, f64::from_bits(bits as u64)) } {
                return 1;
            }
        }
        0
    })
}

/// `iter::filter(p, xs)` for multi-slot aggregate elements. The predicate
/// receives each element's storage address, and a kept element is copied out
/// whole, so the result keeps the source's element width and ownership shape.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_filter_ptr(
    env: *const u8,
    v: *const GosVec,
) -> *mut GosVec {
    ffi_entry_passthrough!({
        if v.is_null() {
            return gos_rt_vec_new(8);
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        let out = {
            crate::c_abi::vec::gos_rt_vec_with_capacity_typed(
                vec.elem_bytes,
                vec.len.max(0),
                vec.elem_kind,
            )
        };
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `lazy_callback` accepts.
        let Some(p) = (unsafe { lazy_callback::<PredPtr>(env) }) else {
            return out;
        };
        crate::c_abi::recorded_panic::record_panic(|| {
            for i in 0..vec.len {
                // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
                // contract).
                let slot = unsafe { gos_rt_vec_get_ptr(v, i) };
                // SAFETY: `p` is the closure's entry and `env` its live environment.
                if unsafe { p(env, slot) } {
                    // SAFETY: `out` is the live vec made above, and `slot` one element of `v`'s
                    // width.
                    unsafe { gos_rt_vec_push(out, slot) };
                }
            }
        });
        // Kept slots are raw copies of the source's, so pointer-bearing
        // elements need their own shares before either vec is freed.
        // SAFETY: `v` is live, and `out` holds raw copies of some of its elements.
        unsafe { crate::c_abi::vec::vec_share_owned_elements(v, out) };
        out
    })
}

/// `iter::map(f, xs)` for aggregate elements producing `f64`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_map_ptr_f64(
    env: *const u8,
    v: *const GosVec,
) -> *mut GosVec {
    ffi_entry_passthrough!({
        let out = gos_rt_vec_new(8);
        if v.is_null() {
            return out;
        }
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `lazy_callback` accepts.
        let Some(f) = (unsafe { lazy_callback::<CallPtrF64>(env) }) else {
            return out;
        };
        // SAFETY: `v` is this shim's argument, live for the call (C-ABI contract); non-null,
        // checked above.
        let len = unsafe { gos_rt_vec_len(v) };
        crate::c_abi::recorded_panic::record_panic(|| {
            for i in 0..len {
                // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
                // contract).
                let slot = unsafe { gos_rt_vec_get_ptr(v, i) };
                // SAFETY: `f` is the closure's entry and `env` its live environment.
                let y = unsafe { f(env, slot) };
                // SAFETY: `out` is the live vec made above.
                unsafe { gos_rt_vec_push_i64(out, y.to_bits() as i64) };
            }
        });
        out
    })
}

/// `iter::all(p, xs)` for `Vec<f64>`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_all_f64(env: *const u8, v: *const GosVec) -> i64 {
    ffi_entry_passthrough!({
        if v.is_null() {
            return 1;
        }
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `lazy_callback` accepts.
        let Some(p) = (unsafe { lazy_callback::<PredF64>(env) }) else {
            return 1;
        };
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        for i in 0..vec.len {
            // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
            // contract).
            let bits = unsafe { gos_rt_vec_get_i64(v, i) };
            // SAFETY: `p` is the closure's entry and `env` its live environment.
            if !unsafe { p(env, f64::from_bits(bits as u64)) } {
                return 0;
            }
        }
        1
    })
}

/// `iter::fold(init, f, xs)` for `Vec<f64>` with an f64 accumulator.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_fold_f64(
    init: f64,
    env: *const u8,
    v: *const GosVec,
) -> f64 {
    ffi_entry_passthrough!({
        if v.is_null() {
            return init;
        }
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `lazy_callback` accepts.
        let Some(f) = (unsafe { lazy_callback::<FoldF64F64>(env) }) else {
            return init;
        };
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        let mut acc = init;
        for i in 0..vec.len {
            // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
            // contract).
            let bits = unsafe { gos_rt_vec_get_i64(v, i) };
            // SAFETY: `f` is the closure's entry and `env` its live environment.
            acc = unsafe { f(env, acc, f64::from_bits(bits as u64)) };
        }
        acc
    })
}

/// `iter::fold(init, f, xs)` for `Vec<i64>` with an f64 accumulator.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_fold_f64_word(
    init: f64,
    env: *const u8,
    v: *const GosVec,
) -> f64 {
    ffi_entry_passthrough!({
        if v.is_null() {
            return init;
        }
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `lazy_callback` accepts.
        let Some(f) = (unsafe { lazy_callback::<FoldF64Word>(env) }) else {
            return init;
        };
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        let mut acc = init;
        for i in 0..vec.len {
            // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
            // contract).
            let x = unsafe { gos_rt_vec_get_i64(v, i) };
            // SAFETY: `f` is the closure's entry and `env` its live environment.
            acc = unsafe { f(env, acc, x) };
        }
        acc
    })
}

/// `iter::fold(init, f, xs)` for `Vec<f64>` with an i64 accumulator.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_fold_word_f64(
    init: i64,
    env: *const u8,
    v: *const GosVec,
) -> i64 {
    ffi_entry_passthrough!({
        if v.is_null() {
            return init;
        }
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `lazy_callback` accepts.
        let Some(f) = (unsafe { lazy_callback::<FoldWordF64>(env) }) else {
            return init;
        };
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        let mut acc = init;
        for i in 0..vec.len {
            // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
            // contract).
            let bits = unsafe { gos_rt_vec_get_i64(v, i) };
            // SAFETY: `f` is the closure's entry and `env` its live environment.
            acc = unsafe { f(env, acc, f64::from_bits(bits as u64)) };
        }
        acc
    })
}

/// `iter::fold(init, f, xs)` for aggregate elements with an i64 accumulator;
/// the callback receives each element's storage address.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_fold_ptr(
    init: i64,
    env: *const u8,
    v: *const GosVec,
) -> i64 {
    ffi_entry_passthrough!({
        if v.is_null() {
            return init;
        }
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `lazy_callback` accepts.
        let Some(f) = (unsafe { lazy_callback::<FoldWordPtr>(env) }) else {
            return init;
        };
        // SAFETY: `v` is this shim's argument, live for the call (C-ABI contract); non-null,
        // checked above.
        let len = unsafe { gos_rt_vec_len(v) };
        let mut acc = init;
        for i in 0..len {
            // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
            // contract).
            let slot = unsafe { gos_rt_vec_get_ptr(v, i) };
            // SAFETY: `f` is the closure's entry and `env` its live environment.
            acc = unsafe { f(env, acc, slot) };
        }
        acc
    })
}

/// `iter::fold(init, f, xs)` for aggregate elements with an f64 accumulator.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_fold_f64_ptr(
    init: f64,
    env: *const u8,
    v: *const GosVec,
) -> f64 {
    ffi_entry_passthrough!({
        if v.is_null() {
            return init;
        }
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `lazy_callback` accepts.
        let Some(f) = (unsafe { lazy_callback::<FoldF64Ptr>(env) }) else {
            return init;
        };
        // SAFETY: `v` is this shim's argument, live for the call (C-ABI contract); non-null,
        // checked above.
        let len = unsafe { gos_rt_vec_len(v) };
        let mut acc = init;
        for i in 0..len {
            // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
            // contract).
            let slot = unsafe { gos_rt_vec_get_ptr(v, i) };
            // SAFETY: `f` is the closure's entry and `env` its live environment.
            acc = unsafe { f(env, acc, slot) };
        }
        acc
    })
}

/// `iter::sum_by(f, xs)` for `Vec<f64>` summing `f64` projections.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_sum_by_f64(env: *const u8, v: *const GosVec) -> f64 {
    ffi_entry_passthrough!({
        if v.is_null() {
            return 0.0;
        }
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `lazy_callback` accepts.
        let Some(f) = (unsafe { lazy_callback::<CallF64F64>(env) }) else {
            return 0.0;
        };
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        let mut total = 0.0f64;
        for i in 0..vec.len {
            // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
            // contract).
            let bits = unsafe { gos_rt_vec_get_i64(v, i) };
            // SAFETY: `f` is the closure's entry and `env` its live environment.
            total += unsafe { f(env, f64::from_bits(bits as u64)) };
        }
        total
    })
}

/// `iter::sum_by(f, xs)` for `Vec<i64>` summing `f64` projections.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_sum_by_word_f64(
    env: *const u8,
    v: *const GosVec,
) -> f64 {
    ffi_entry_passthrough!({
        if v.is_null() {
            return 0.0;
        }
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `lazy_callback` accepts.
        let Some(f) = (unsafe { lazy_callback::<CallWordF64>(env) }) else {
            return 0.0;
        };
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        let mut total = 0.0f64;
        for i in 0..vec.len {
            // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
            // contract).
            let x = unsafe { gos_rt_vec_get_i64(v, i) };
            // SAFETY: `f` is the closure's entry and `env` its live environment.
            total += unsafe { f(env, x) };
        }
        total
    })
}

/// `iter::sum_by(f, xs)` for `Vec<f64>` summing `i64` projections.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_sum_by_f64_word(
    env: *const u8,
    v: *const GosVec,
) -> i64 {
    ffi_entry_passthrough!({
        if v.is_null() {
            return 0;
        }
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `lazy_callback` accepts.
        let Some(f) = (unsafe { lazy_callback::<CallF64Word>(env) }) else {
            return 0;
        };
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        let mut total = 0i64;
        for i in 0..vec.len {
            // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
            // contract).
            let bits = unsafe { gos_rt_vec_get_i64(v, i) };
            // SAFETY: `f` is the closure's entry and `env` its live environment.
            total = total.wrapping_add(unsafe { f(env, f64::from_bits(bits as u64)) });
        }
        total
    })
}

/// `iter::sum_by(f, xs)` for aggregate elements summing `i64` projections;
/// the callback receives each element's storage address.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_sum_by_ptr(env: *const u8, v: *const GosVec) -> i64 {
    ffi_entry_passthrough!({
        if v.is_null() {
            return 0;
        }
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `lazy_callback` accepts.
        let Some(f) = (unsafe { lazy_callback::<CallPtrWord>(env) }) else {
            return 0;
        };
        // SAFETY: `v` is this shim's argument, live for the call (C-ABI contract); non-null,
        // checked above.
        let len = unsafe { gos_rt_vec_len(v) };
        let mut total = 0i64;
        for i in 0..len {
            // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
            // contract).
            let slot = unsafe { gos_rt_vec_get_ptr(v, i) };
            // SAFETY: `f` is the closure's entry and `env` its live environment.
            total = total.wrapping_add(unsafe { f(env, slot) });
        }
        total
    })
}

/// `iter::sum_by(f, xs)` for aggregate elements summing `f64` projections.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_sum_by_ptr_f64(
    env: *const u8,
    v: *const GosVec,
) -> f64 {
    ffi_entry_passthrough!({
        if v.is_null() {
            return 0.0;
        }
        // SAFETY: `env` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `lazy_callback` accepts.
        let Some(f) = (unsafe { lazy_callback::<CallPtrF64>(env) }) else {
            return 0.0;
        };
        // SAFETY: `v` is this shim's argument, live for the call (C-ABI contract); non-null,
        // checked above.
        let len = unsafe { gos_rt_vec_len(v) };
        let mut total = 0.0f64;
        for i in 0..len {
            // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
            // contract).
            let slot = unsafe { gos_rt_vec_get_ptr(v, i) };
            // SAFETY: `f` is the closure's entry and `env` its live environment.
            total += unsafe { f(env, slot) };
        }
        total
    })
}

/// `iter::fold(init, f, xs)` for `Vec<i64>` with i64 accumulator.
/// Closure body sig: `(env, acc, x) -> acc`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_fold_i64(
    init: i64,
    env: *const u8,
    v: *const GosVec,
) -> i64 {
    ffi_entry_passthrough!({
        if env.is_null() || v.is_null() {
            return init;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        type FoldFn = unsafe extern "C-unwind" fn(env: *const u8, acc: i64, x: i64) -> i64;
        // SAFETY: `env` is non-null (checked above) and this shim's closure environment, whose
        // first word is its entry address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return init;
        }
        // SAFETY: a non-zero entry word is the address of a compiled closure of the signature
        // this shim calls it through (C-ABI contract).
        let f: FoldFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        let mut acc = init;
        for i in 0..vec.len {
            // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
            // contract).
            let x = unsafe { gos_rt_vec_get_i64(v, i) };
            // SAFETY: `env` is the closure's live environment, passed as the closure ABI
            // requires.
            acc = unsafe { f(env, acc, x) };
        }
        acc
    })
}

/// `iter::sum_by(f, xs)` for `Vec<i64>` -> i64. `f` maps each element
/// to its contribution.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_sum_by_i64(env: *const u8, v: *const GosVec) -> i64 {
    ffi_entry_passthrough!({
        if env.is_null() || v.is_null() {
            return 0;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        type MapFn = unsafe extern "C-unwind" fn(env: *const u8, x: i64) -> i64;
        // SAFETY: `env` is non-null (checked above) and this shim's closure environment, whose
        // first word is its entry address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return 0;
        }
        // SAFETY: a non-zero entry word is the address of a compiled closure of the signature
        // this shim calls it through (C-ABI contract).
        let f: MapFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        let mut total: i64 = 0;
        for i in 0..vec.len {
            // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
            // contract).
            let x = unsafe { gos_rt_vec_get_i64(v, i) };
            // SAFETY: `env` is the closure's live environment, passed as the closure ABI
            // requires.
            total = total.wrapping_add(unsafe { f(env, x) });
        }
        total
    })
}

/// `iter::any(p, xs)` for `Vec<i64>` -> bool (returned as i64 0/1).
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_any_i64(env: *const u8, v: *const GosVec) -> i64 {
    ffi_entry_passthrough!({
        if env.is_null() || v.is_null() {
            return 0;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        type PredFn = unsafe extern "C-unwind" fn(env: *const u8, x: i64) -> bool;
        // SAFETY: `env` is non-null (checked above) and this shim's closure environment, whose
        // first word is its entry address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return 0;
        }
        // SAFETY: a non-zero entry word is the address of a compiled closure of the signature
        // this shim calls it through (C-ABI contract).
        let p: PredFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        for i in 0..vec.len {
            // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
            // contract).
            let x = unsafe { gos_rt_vec_get_i64(v, i) };
            // SAFETY: `env` is the closure's live environment, passed as the closure ABI
            // requires.
            if unsafe { p(env, x) } {
                return 1;
            }
        }
        0
    })
}

/// `iter::all(p, xs)` for `Vec<i64>` -> bool (returned as i64 0/1).
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_all_i64(env: *const u8, v: *const GosVec) -> i64 {
    ffi_entry_passthrough!({
        if env.is_null() || v.is_null() {
            return 1;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        type PredFn = unsafe extern "C-unwind" fn(env: *const u8, x: i64) -> bool;
        // SAFETY: `env` is non-null (checked above) and this shim's closure environment, whose
        // first word is its entry address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return 1;
        }
        // SAFETY: a non-zero entry word is the address of a compiled closure of the signature
        // this shim calls it through (C-ABI contract).
        let p: PredFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        for i in 0..vec.len {
            // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
            // contract).
            let x = unsafe { gos_rt_vec_get_i64(v, i) };
            // SAFETY: `env` is the closure's live environment, passed as the closure ABI
            // requires.
            if !unsafe { p(env, x) } {
                return 0;
            }
        }
        1
    })
}

/// `iter::all(p, xs)` for vectors whose elements must be passed by slot
/// address, such as user structs.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_all_ptr(env: *const u8, v: *const GosVec) -> i64 {
    ffi_entry_passthrough!({
        if env.is_null() || v.is_null() {
            return 1;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        type PredFn = unsafe extern "C-unwind" fn(env: *const u8, x: *mut u8) -> bool;
        // SAFETY: `env` is non-null (checked above) and this shim's closure environment, whose
        // first word is its entry address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return 1;
        }
        // SAFETY: a non-zero entry word is the address of a compiled closure of the signature
        // this shim calls it through (C-ABI contract).
        let p: PredFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        for i in 0..vec.len {
            // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
            // contract).
            let x = unsafe { gos_rt_vec_get_ptr(v, i) };
            // SAFETY: `env` is the closure's live environment, passed as the closure ABI
            // requires.
            if !unsafe { p(env, x) } {
                return 0;
            }
        }
        1
    })
}

/// `iter::any(p, xs)` for vectors whose elements must be passed by slot
/// address, such as user structs.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_iter_any_ptr(env: *const u8, v: *const GosVec) -> i64 {
    ffi_entry_passthrough!({
        if env.is_null() || v.is_null() {
            return 0;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        type PredFn = unsafe extern "C-unwind" fn(env: *const u8, x: *mut u8) -> bool;
        // SAFETY: `env` is non-null (checked above) and this shim's closure environment, whose
        // first word is its entry address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return 0;
        }
        // SAFETY: a non-zero entry word is the address of a compiled closure of the signature
        // this shim calls it through (C-ABI contract).
        let p: PredFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        for i in 0..vec.len {
            // SAFETY: `i` is below the vec's length, and `v` is live (checked above; C-ABI
            // contract).
            let x = unsafe { gos_rt_vec_get_ptr(v, i) };
            // SAFETY: `env` is the closure's live environment, passed as the closure ABI
            // requires.
            if unsafe { p(env, x) } {
                return 1;
            }
        }
        0
    })
}

// ======================================================================
// std::option - non-closure accessors. The closure-taking option::map /
// and_then / filter / default_with / or_else / iter helpers stay in the
// interp VM only for the moment; they need per-shape thunks across all
// inner types, which is the open piece of the Phase 1b follow-up.

/// `option::is_some(opt)` - opt is the `*mut GosResult`-shaped enum
/// handle produced by the `Option<T>` constructor lowering (disc 0 =
/// Some, 1 = None per `lower_result_ctor`).
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_option_is_some(opt: i128) -> i64 {
    i64::from(super::result::gos_rt_result_disc(opt) == 0)
}

/// `option::is_none(opt)`.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_option_is_none(opt: i128) -> i64 {
    i64::from(super::result::gos_rt_result_disc(opt) != 0)
}

/// `option::default(v, opt) -> v if opt is None else inner`. Specialised
/// for i64 payloads (the dominant case in arithmetic pipelines).
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_option_default_i64(fallback: i64, opt: i128) -> i64 {
    if super::result::gos_rt_result_disc(opt) != 0 {
        fallback
    } else {
        super::result::gos_rt_result_payload(opt)
    }
}

/// `option::default(v, opt)` specialised for f64 payloads: the stored
/// payload word is reinterpreted as its IEEE-754 bit pattern, and the
/// fallback rides the float register directly.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_option_default_f64(fallback: f64, opt: i128) -> f64 {
    if super::result::gos_rt_result_disc(opt) != 0 {
        fallback
    } else {
        f64::from_bits(super::result::gos_rt_result_payload(opt) as u64)
    }
}

/// `option::map(f, opt) -> Option<i64>`. Mirrors `iter::map` shape:
/// `env[0]` holds the closure body fn-addr (i64), and the closure
/// is called as `f(env, x) -> i64`. Returns a fresh `*mut GosResult`
/// (disc=0 Some, disc=1 None) so the surrounding pattern match
/// reads the standard discriminant.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_option_map_i64(env: *const u8, opt: i128) -> i128 {
    ffi_entry_passthrough!({
        // None passes through unchanged.
        if env.is_null() {
            return gos_rt_result_new(1, 0);
        }
        if super::result::gos_rt_result_disc(opt) != 0 {
            return gos_rt_result_new(1, 0);
        }
        let payload = super::result::gos_rt_result_payload(opt);
        type CallFn = unsafe extern "C-unwind" fn(env: *const u8, x: i64) -> i64;
        // SAFETY: `env` is non-null (checked above) and this shim's closure environment, whose
        // first word is its entry address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: a non-zero entry word is the address of a compiled closure of the signature
        // this shim calls it through (C-ABI contract).
        let f: CallFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        // SAFETY: `env` is the closure's live environment, passed as the closure ABI requires.
        let mapped = unsafe { f(env, payload) };
        gos_rt_result_new(0, mapped)
    })
}

/// `result::map(f, res) -> Result<i64, E>`. Mirror of
/// `gos_rt_option_map_i64`: maps Ok payload, passes Err through.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_result_map_i64(env: *const u8, res: i128) -> i128 {
    ffi_entry_passthrough!({
        if env.is_null() {
            return gos_rt_result_new(1, 0);
        }
        let disc = super::result::gos_rt_result_disc(res);
        let payload = super::result::gos_rt_result_payload(res);
        if disc != 0 {
            // Err - pass through.
            return gos_rt_result_new(disc, payload);
        }
        type CallFn = unsafe extern "C-unwind" fn(env: *const u8, x: i64) -> i64;
        // SAFETY: `env` is non-null (checked above) and this shim's closure environment, whose
        // first word is its entry address (C-ABI contract).
        let fn_addr_raw = unsafe { (env as *const usize).read() };
        if fn_addr_raw == 0 {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: a non-zero entry word is the address of a compiled closure of the signature
        // this shim calls it through (C-ABI contract).
        let f: CallFn = unsafe { std::mem::transmute(crate::c_abi::code_address(fn_addr_raw)) };
        // SAFETY: `env` is the closure's live environment, passed as the closure ABI requires.
        let mapped = unsafe { f(env, payload) };
        gos_rt_result_new(0, mapped)
    })
}

#[cfg(test)]
mod lazy_iterator_tests {
    use super::*;

    #[test]
    fn borrowed_vec_observes_element_replacement() {
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe {
            let source = gos_rt_vec_new(8);
            gos_rt_vec_push_i64(source, 1);
            gos_rt_vec_push_i64(source, 2);
            let iter = gos_rt_lazy_iter_from_vec_i64(source);
            crate::c_abi::signal::gos_rt_vec_set_i64(source, 0, 9);
            assert_eq!(gos_rt_lazy_iter_sum_i64(iter), 11);
            crate::c_abi::map::gos_rt_vec_free(source);
        }
    }

    #[test]
    fn borrowed_vec_rejects_shape_restored_after_mutation() {
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe {
            let source = gos_rt_vec_new(8);
            gos_rt_vec_push_i64(source, 1);
            gos_rt_vec_push_i64(source, 2);
            let iter = gos_rt_lazy_iter_from_vec_i64(source);
            gos_rt_vec_push_i64(source, 3);
            let mut popped = 0i64;
            assert_eq!(
                crate::c_abi::signal::gos_rt_vec_pop(
                    source,
                    std::ptr::addr_of_mut!(popped).cast::<u8>()
                ),
                1
            );
            assert_eq!(popped, 3);
            assert_ne!(crate::c_abi::vec::vec_mutation_stamp(&*source).1, 0);
            gos_rt_lazy_iter_drop_i64(iter);
            crate::c_abi::map::gos_rt_vec_free(source);
        }
    }

    #[test]
    fn next_is_idempotent_after_exhaustion() {
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe {
            let iter = gos_rt_lazy_iter_range_i64(0, 2);
            assert_eq!(gos_rt_result_disc(gos_rt_lazy_iter_next_i64(iter)), 0);
            assert_eq!(gos_rt_result_payload(gos_rt_lazy_iter_next_i64(iter)), 1);
            assert_eq!(gos_rt_result_disc(gos_rt_lazy_iter_next_i64(iter)), 1);
            assert_eq!(gos_rt_result_disc(gos_rt_lazy_iter_next_i64(iter)), 1);
            gos_rt_lazy_iter_drop_i64(iter);
        }
    }

    #[test]
    fn open_range_boundary_follows_the_program_profile() {
        for checked in [true, false] {
            assert_eq!(
                advance_range_from_i64(i64::MAX - 1, checked),
                Some((i64::MAX - 1, i64::MAX))
            );
        }
        assert_eq!(advance_range_from_i64(i64::MAX, true), None);
        assert_eq!(
            advance_range_from_i64(i64::MAX, false),
            Some((i64::MAX, i64::MIN))
        );
    }

    #[test]
    fn dropping_unconsumed_vec_iterator_releases_its_source_once() {
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe {
            let source = gos_rt_vec_new(8);
            gos_rt_vec_push_i64(source, 1);
            gos_rt_vec_push_i64(source, 2);
            let iter = gos_rt_lazy_iter_from_vec_i64(source);
            assert_eq!(crate::c_abi::vec::vec_rc(&*source), 2);

            crate::c_abi::map::gos_rt_vec_free(source);
            assert_eq!(crate::c_abi::vec::vec_rc(&*source), 1);
            gos_rt_lazy_iter_drop_i64(iter);
        }
    }
}
