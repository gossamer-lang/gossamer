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

use std::alloc::{Layout, alloc, dealloc, realloc};
use std::ffi::CStr;
use std::os::raw::c_char;
use std::sync::atomic::{AtomicU32, Ordering};
#[cfg(any(tsan, miri, fuzzing, target_arch = "wasm32"))]
use std::sync::{Mutex, OnceLock};

#[cfg(any(tsan, miri, fuzzing, target_arch = "wasm32"))]
use rustc_hash::FxHashSet;

use super::*;

// ---------------------------------------------------------------
// String runtime
// ---------------------------------------------------------------
// Strings are represented as owning `CString`-shaped pointers
// allocated by Rust's `String::into_boxed_str`/`into_raw`. The
// pointer passed across the FFI is the first byte of the UTF-8
// payload; it is nul-terminated so C code can `%s`-print it. We
// track length separately by scanning for the nul byte in the C
// ABI; users that want O(1) length should use the GosStr header
// helpers (future). The ABI pointer remains the first content byte, but every
// runtime string now has an explicit carrier immediately before its legacy
// header.  The carrier is selected by the pointer's fixed low-bit shape before
// any backwards read, so public C-ABI helpers never probe a foreign C string.

/// ABI-versioned ownership carrier preceding every Gossamer string header.
/// The legacy `[rc, cap, len, tag]` suffix stays immediately before the C
/// string body, preserving all native-code offsets.
#[repr(C)]
struct StringOwner {
    abi_version: u16,
    kind: u16,
    destructor: u32,
    /// The body address this owner was written for, mixed with a salt: an
    /// untyped entry point accepts a pointer as a runtime string only when
    /// the owner it reads names that very body, so a foreign allocation that
    /// happens to sit in the heap cannot pass as one.
    check: u64,
}

const STRING_OWNER_VERSION: u16 = 1;
const STRING_OWNER_KIND: u16 = 2;
const STRING_DTOR_HEAP: u32 = 1;
const STRING_DTOR_REGION: u32 = 2;
const STRING_DTOR_STATIC: u32 = 3;
/// Heap bytes whose lifetime belongs to the region that was open when they
/// were allocated. A copy of region-backed bytes cannot be bump-allocated -
/// a recycled slab could land on its own source - so it goes to the heap,
/// but the region remains its owner and frees it at pop. Retain and release
/// therefore leave it alone, exactly as they do region-backed bytes.
const STRING_DTOR_REGION_HEAP: u32 = 4;
/// One piece of a slab: an ordinary builder with no spare capacity whose bytes
/// belong to one allocation shared by every piece of the same split. Retain
/// and release count it like a heap string; its last release gives the piece
/// back to the slab instead of freeing it.
const STRING_DTOR_SLAB: u32 = 5;
const STRING_OWNER_BYTES: usize = std::mem::size_of::<StringOwner>();

/// The first word of a [`StringOwner`] (version, kind, destructor, in field
/// order) for an owner with `destructor`, so one load and compare tests all
/// three fields.
const fn owner_head(destructor: u32) -> u64 {
    let v = STRING_OWNER_VERSION.to_ne_bytes();
    let k = STRING_OWNER_KIND.to_ne_bytes();
    let d = destructor.to_ne_bytes();
    u64::from_ne_bytes([v[0], v[1], k[0], k[1], d[0], d[1], d[2], d[3]])
}

const OWNER_HEAD_HEAP: u64 = owner_head(STRING_DTOR_HEAP);
const OWNER_HEAD_SLAB: u64 = owner_head(STRING_DTOR_SLAB);
const STRING_LEGACY_HEADER_BYTES: usize = 13;
const STRING_BODY_OFFSET: usize = STRING_OWNER_BYTES + STRING_LEGACY_HEADER_BYTES;
const STRING_BODY_TAG: usize = STRING_BODY_OFFSET & 7;
const OWNER_CHECK_SALT: u64 = 0x5347_4F53_5452_4F57;

const _: () = assert!(STRING_OWNER_BYTES == 16);
const _: () = assert!(STRING_BODY_TAG as u64 == gossamer_abi::string_layout::BODY_ADDR_TAG);
// The back-ends read this header inline from the same constants, so a
// change to either side that the other does not follow stops the build.
const _: () =
    assert!(STRING_LEGACY_HEADER_BYTES as i64 + gossamer_abi::string_layout::CAP_OFFSET == 4);
const _: () = assert!(gossamer_abi::string_layout::LEN_OFFSET == -5);
const _: () = assert!(gossamer_abi::string_layout::TAG_OFFSET == -1);

#[inline]
fn owner_check(body: *const c_char) -> u64 {
    (body as usize as u64) ^ OWNER_CHECK_SALT
}

// Whether the sixteen bytes before `s` may be read as a string owner. A
// runtime string body lives in an allocation the global allocator handed
// out, and the owner sits at the front of that allocation, so an address
// mimalloc manages is one the read stays inside. A pointer into rodata, a
// stack, or another allocator's memory is a foreign C string, and the bytes
// before it belong to whoever placed it; they are never read.
#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
#[inline]
fn body_is_probeable(s: *const c_char) -> bool {
    let base = s.cast::<u8>().wrapping_sub(STRING_BODY_OFFSET);
    // SAFETY: mimalloc answers from its segment map without touching `p`.
    let in_heap = unsafe { libmimalloc_sys::mi_is_in_heap_region(base.cast()) };
    // A mapped body's allocation starts on the page `s` is on, which a
    // readable `s` proves mapped.
    in_heap || crate::c_abi::vec::mapped::has_buffer_shape(base)
}

#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
#[inline]
fn register_heap_string_body(_s: *const c_char) {}

#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
#[inline]
fn unregister_heap_string_body(_s: *const c_char) {}

// Builds whose global allocator is not mimalloc keep a registry of live heap
// bodies, so the untyped entry points can still tell a runtime string from a
// foreign pointer without reading in front of it.
#[cfg(any(tsan, miri, fuzzing, target_arch = "wasm32"))]
#[inline]
fn body_is_probeable(s: *const c_char) -> bool {
    is_registered_heap_string_body(s)
}

/// Number of independent registry shards. A string body's address selects its
/// shard, so allocation and release on different goroutines contend only when
/// two live bodies hash to the same shard.
#[cfg(any(tsan, miri, fuzzing, target_arch = "wasm32"))]
const STRING_REGISTRY_SHARDS: usize = 64;
#[cfg(any(tsan, miri, fuzzing, target_arch = "wasm32"))]
static HEAP_STRING_BODIES: OnceLock<Box<[Mutex<FxHashSet<usize>>]>> = OnceLock::new();

#[cfg(any(tsan, miri, fuzzing, target_arch = "wasm32"))]
const _: () = assert!(STRING_REGISTRY_SHARDS.is_power_of_two());

#[cfg(any(tsan, miri, fuzzing, target_arch = "wasm32"))]
fn heap_string_shard(s: *const c_char) -> &'static Mutex<FxHashSet<usize>> {
    let shards = HEAP_STRING_BODIES.get_or_init(|| {
        (0..STRING_REGISTRY_SHARDS)
            .map(|_| Mutex::new(FxHashSet::default()))
            .collect()
    });
    // Body addresses share a fixed low-bit shape, so the selector mixes the
    // allocation-varying high bits rather than reading the address directly.
    // The mix is done at a fixed 64-bit width so a 32-bit target selects
    // shards the same way instead of truncating the multiplier.
    let mixed = ((s as usize as u64) >> 3).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let index = (mixed >> (u64::BITS - STRING_REGISTRY_SHARDS.trailing_zeros())) as usize;
    &shards[index]
}

#[cfg(any(tsan, miri, fuzzing, target_arch = "wasm32"))]
fn register_heap_string_body(s: *const c_char) {
    heap_string_shard(s)
        .lock()
        .expect("heap string registry poisoned")
        .insert(s as usize);
}

#[cfg(any(tsan, miri, fuzzing, target_arch = "wasm32"))]
fn unregister_heap_string_body(s: *const c_char) {
    heap_string_shard(s)
        .lock()
        .expect("heap string registry poisoned")
        .remove(&(s as usize));
}

/// Releases empty diagnostic string-registry tables at native shutdown while
/// preserving entries for any genuinely live strings.
pub(crate) fn trim_heap_string_registry() {
    #[cfg(any(tsan, miri, fuzzing, target_arch = "wasm32"))]
    if let Some(shards) = HEAP_STRING_BODIES.get() {
        for shard in shards {
            shard
                .lock()
                .expect("heap string registry poisoned")
                .shrink_to_fit();
        }
    }
}

#[cfg(any(tsan, miri, fuzzing, target_arch = "wasm32"))]
fn is_registered_heap_string_body(s: *const c_char) -> bool {
    heap_string_shard(s)
        .lock()
        .expect("heap string registry poisoned")
        .contains(&(s as usize))
}

/// Whether `s` carries the fixed low-bit shape of a Gossamer string body.
///
/// Every body sits `STRING_BODY_OFFSET` bytes into an 8-aligned allocation, so
/// its address is congruent to `STRING_BODY_TAG` modulo 8. A pointer failing
/// this test is a foreign C string, and the bytes before it belong to whoever
/// allocated it - reading them addresses memory outside the allocation, which
/// faults outright when the string begins an OS mapping.
#[inline]
fn has_body_shape(s: *const c_char) -> bool {
    (s as usize & 7) == STRING_BODY_TAG
}

/// Whether a typed reader may read the header in front of `s`: the pointer
/// has a body's shape and, where the runtime can enumerate every body, is one.
#[inline]
fn has_typed_body_shape(s: *const c_char) -> bool {
    has_body_shape(s) && typed_body_is_known(s)
}

// Miri runs no compiled code, so every body that exists is a registered heap
// body or a region body. A body-shaped pointer that is neither is a foreign C
// string with no alignment promise, whose leading bytes belong to another
// allocation.
#[cfg(miri)]
#[inline]
fn typed_body_is_known(s: *const c_char) -> bool {
    body_is_probeable(s)
        || crate::c_abi::rc::in_region_arena(s.cast())
        || ASCII_STRINGS
            .0
            .iter()
            .any(|blob| blob[STATIC_BODY_AT..].as_ptr().cast::<c_char>() == s)
        || HTTP_METHODS
            .iter()
            .any(|blob| blob.0[STATIC_BODY_AT..].as_ptr().cast::<c_char>() == s)
}

// Compiled code's static literals are bodies the runtime cannot enumerate, so
// the shape alone selects the header.
#[cfg(not(miri))]
#[inline]
fn typed_body_is_known(_s: *const c_char) -> bool {
    true
}

#[inline]
fn str_owner(s: *const c_char) -> Option<&'static StringOwner> {
    if s.is_null() || !has_body_shape(s) {
        return None;
    }
    if !body_is_probeable(s) {
        return None;
    }
    // The read stays inside heap memory, and an owner naming this very body
    // proves the pointer was returned from `alloc_growable_with_fill`.
    // SAFETY: the probe above found `s` inside heap memory with a body's shape, so the owner
    // bytes before it are readable heap memory.
    let owner = unsafe { &*s.cast::<u8>().sub(STRING_BODY_OFFSET).cast::<StringOwner>() };
    (owner.abi_version == STRING_OWNER_VERSION
        && owner.kind == STRING_OWNER_KIND
        && matches!(owner.destructor, STRING_DTOR_HEAP | STRING_DTOR_SLAB)
        && owner.check == owner_check(s))
    .then_some(owner)
}

#[inline]
unsafe fn typed_str_owner(s: *const c_char) -> Option<&'static StringOwner> {
    if s.is_null() || !has_typed_body_shape(s) {
        return None;
    }
    // SAFETY: `s` is non-null (checked above), and this `unsafe fn`'s caller passes a live string
    // body.
    let owner = unsafe { &*s.cast::<u8>().sub(STRING_BODY_OFFSET).cast::<StringOwner>() };
    (owner.abi_version == STRING_OWNER_VERSION
        && owner.kind == STRING_OWNER_KIND
        && matches!(
            owner.destructor,
            STRING_DTOR_HEAP
                | STRING_DTOR_REGION
                | STRING_DTOR_REGION_HEAP
                | STRING_DTOR_STATIC
                | STRING_DTOR_SLAB
        ))
    .then_some(owner)
}

#[inline]
fn managed_string_owner(s: *const c_char) -> Option<&'static StringOwner> {
    str_owner(s).filter(|owner| matches!(owner.destructor, STRING_DTOR_HEAP | STRING_DTOR_SLAB))
}

#[inline]
unsafe fn typed_managed_string_owner(s: *const c_char) -> Option<&'static StringOwner> {
    if s.is_null() || !has_typed_body_shape(s) {
        return None;
    }
    // SAFETY: `s` is non-null with a body's shape (checked above), and this `unsafe fn`'s caller
    // passes a live string body, so its owner precedes it.
    let owner = unsafe { s.cast::<u8>().sub(STRING_BODY_OFFSET).cast::<StringOwner>() };
    // SAFETY: `owner` addresses the owner's first eight bytes, read above as fields.
    let head = unsafe { owner.cast::<u64>().read_unaligned() };
    // SAFETY: the head names a runtime owner, which lives as long as its string.
    (head == OWNER_HEAD_HEAP || head == OWNER_HEAD_SLAB).then(|| unsafe { &*owner })
}

/// Byte length of a NUL-terminated buffer.
///
/// HOST-CSTRING: this is the `strlen` fallback that [`typed_str_len`] uses for
/// pointers with no Gossamer length header.
pub(crate) unsafe fn c_str_len(s: *const c_char) -> usize {
    if s.is_null() {
        return 0;
    }
    // SAFETY: `s` is non-null (checked above) and, per this `unsafe fn`'s caller, a
    // NUL-terminated string.
    unsafe { CStr::from_ptr(s).to_bytes().len() }
}

/// Returns the byte length of a compiler-typed Gossamer string.
///
/// Heap builders, static literals, and region strings carry a length header;
/// reading it rather than scanning for a NUL is what lets a `String` hold
/// interior NUL bytes. The body shape selects the carrier before the header
/// read, so a foreign C string - one a runtime shim received from a host API -
/// takes the `strlen` fallback without any backwards probe. A heap allocation
/// is at least 8-byte aligned, so its address never has a body's shape. A
/// foreign pointer with no alignment promise (a `c"..."` literal, an interior
/// pointer) can have that shape; where the runtime can enumerate its bodies
/// such a pointer is recognised and scanned, and elsewhere it must not reach
/// this reader.
#[inline]
pub(crate) unsafe fn typed_str_len(s: *const c_char) -> usize {
    if s.is_null() {
        return 0;
    }
    if !has_typed_body_shape(s) {
        // SAFETY: this `unsafe fn`'s caller passes `s` live; non-null, checked above.
        return unsafe { c_str_len(s) };
    }
    // SAFETY: `s` is non-null (checked above), and this `unsafe fn`'s caller passes a live string
    // body.
    let tag = unsafe { *s.cast::<u8>().sub(1) };
    if matches!(tag, STR_BUILDER_TAG | STR_STATIC_TAG | STR_REGION_TAG) {
        // SAFETY: a typed body (tag checked above) carries its length in the four bytes before
        // the tag.
        let p = unsafe { s.cast::<u8>().sub(5) };
        // SAFETY: `p` addresses those four length bytes.
        return u32::from_le_bytes(unsafe { [*p, *p.add(1), *p.add(2), *p.add(3)] }) as usize;
    }
    // SAFETY: this `unsafe fn`'s caller passes `s` live; non-null, checked above.
    unsafe { c_str_len(s) }
}

/// Borrows bytes from a compiler-typed Gossamer string. See
/// [`typed_str_len`] for the header contract.
#[inline]
pub(crate) unsafe fn typed_str_bytes<'a>(s: *const c_char) -> &'a [u8] {
    if s.is_null() {
        return &[];
    }
    // SAFETY: this `unsafe fn`'s caller passes `s` live; non-null, checked above.
    let len = unsafe { typed_str_len(s) };
    // SAFETY: `s` is a live string body whose first `len` bytes are its content.
    unsafe { std::slice::from_raw_parts(s.cast::<u8>(), len) }
}

/// Borrows the content bytes of a Gossamer `String` argument arriving over the
/// C ABI.
///
/// A Gossamer string carries an explicit length and may contain interior NUL
/// bytes, so every shim whose parameter is a language `String` reads it through
/// the length header. `CStr::from_ptr` is reserved for the few parameters that
/// are genuinely host C strings (an `environ` entry, an OS callback argument).
///
///
/// # Safety
///
/// `s` is null or points at a Gossamer string body, or at an 8-byte-aligned
/// NUL-terminated host buffer when it carries no length header. The returned slice
/// borrows `s`; the caller keeps `s` alive for the borrow.
#[inline]
pub(crate) unsafe fn gos_str_arg_bytes<'a>(s: *const c_char) -> &'a [u8] {
    // SAFETY: this `unsafe fn`'s caller passes `s` live or null, which `typed_str_bytes` accepts.
    unsafe { typed_str_bytes(s) }
}

/// Borrows a Gossamer `String` argument as UTF-8 text, yielding the empty
/// string when the bytes are not valid UTF-8.
///
///
/// # Safety
///
/// See [`gos_str_arg_bytes`].
#[inline]
pub(crate) unsafe fn gos_str_arg_text<'a>(s: *const c_char) -> &'a str {
    // SAFETY: this `unsafe fn`'s caller passes `s` live or null, which `typed_str_text` accepts.
    unsafe { typed_str_text(s) }
}

/// Borrows a Gossamer `String` argument as UTF-8 text, replacing invalid
/// sequences with `U+FFFD`.
///
///
/// # Safety
///
/// See [`gos_str_arg_bytes`].
#[inline]
pub(crate) unsafe fn gos_str_arg_lossy<'a>(s: *const c_char) -> std::borrow::Cow<'a, str> {
    // SAFETY: this `unsafe fn`'s caller passes `s` live or null, which `gos_str_arg_bytes`
    // accepts.
    let bytes = unsafe { gos_str_arg_bytes(s) };
    // SAFETY: this `unsafe fn`'s caller passes `s` null or live, which `typed_str_known_utf8`
    // accepts.
    if unsafe { typed_str_known_utf8(s) } {
        // SAFETY: an index footer other than `u32::MAX` is written only for
        // content validated, or built from validated pieces, as UTF-8.
        return std::borrow::Cow::Borrowed(unsafe { std::str::from_utf8_unchecked(bytes) });
    }
    String::from_utf8_lossy(bytes)
}

/// Copies a Gossamer `String` argument into an owned `String`, replacing
/// invalid sequences with `U+FFFD`.
///
///
/// # Safety
///
/// See [`gos_str_arg_bytes`].
#[inline]
pub(crate) unsafe fn gos_str_arg_string(s: *const c_char) -> String {
    // SAFETY: this `unsafe fn`'s caller passes `s` live or null, which `gos_str_arg_lossy`
    // accepts.
    unsafe { gos_str_arg_lossy(s) }.into_owned()
}

/// Byte length of a Gossamer `String` argument arriving over the C ABI.
///
///
/// # Safety
///
/// See [`gos_str_arg_bytes`].
#[inline]
pub(crate) unsafe fn gos_str_arg_len(s: *const c_char) -> usize {
    // SAFETY: this `unsafe fn`'s caller passes `s` live or null, which `typed_str_len` accepts.
    unsafe { typed_str_len(s) }
}

#[inline]
pub(crate) unsafe fn typed_str_text<'a>(s: *const c_char) -> &'a str {
    // SAFETY: this `unsafe fn`'s caller passes `s` live or null, which `typed_str_bytes` accepts.
    let bytes = unsafe { typed_str_bytes(s) };
    // SAFETY: this `unsafe fn`'s caller passes `s` null or live, which `typed_str_known_utf8`
    // accepts.
    if unsafe { typed_str_known_utf8(s) } {
        // SAFETY: an index footer other than `u32::MAX` is written only for
        // content that was validated, or built from validated pieces, as
        // UTF-8 (see `rebuild_str_index` and `extend_str_index`).
        return unsafe { std::str::from_utf8_unchecked(bytes) };
    }
    std::str::from_utf8(bytes).unwrap_or("")
}

/// Whether `s` carries a character index, which is written only for content
/// known to be UTF-8.
///
///
/// # Safety
///
/// `s` is null or a Gossamer string body.
#[inline]
pub(crate) unsafe fn typed_str_known_utf8(s: *const c_char) -> bool {
    // SAFETY: this `unsafe fn`'s caller passes `s` live or null, which `typed_str_cap` accepts.
    let Some(cap) = (unsafe { typed_str_cap(s) }) else {
        return false;
    };
    // SAFETY: the string's capacity is `cap` (read above), so its index footer follows the `cap +
    // 1` content bytes inside the allocation.
    let footer = unsafe { s.cast::<u8>().add(cap + 1).cast::<u32>() };
    // SAFETY: `footer` addresses the footer's first word.
    (unsafe { footer.read_unaligned() }) != u32::MAX
}

/// Number of bytes in the UTF-8 scalar a leading byte begins.
///
/// A malformed leading byte answers one, so a walk over invalid content still
/// advances and terminates.
const fn utf8_encoded_len(lead: u8) -> usize {
    match lead {
        0x00..=0x7F => 1,
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF7 => 4,
        _ => 1,
    }
}

/// Decodes the UTF-8 scalar starting at `at`, reading no more than the four
/// bytes one scalar can occupy.
///
/// Validating a whole buffer to read one character makes any scan of it
/// quadratic, so the window is bounded by the longest encoding rather than by
/// the content's length. `at` is a character boundary, so the scalar it starts
/// is complete inside the window even when the window's own tail is not.
fn utf8_scalar_at(bytes: &[u8], at: usize) -> Option<char> {
    let end = at.saturating_add(4).min(bytes.len());
    let window = bytes.get(at..end)?;
    match std::str::from_utf8(window) {
        Ok(text) => text.chars().next(),
        Err(err) => std::str::from_utf8(window.get(..err.valid_up_to())?)
            .ok()?
            .chars()
            .next(),
    }
}

/// Byte offset of the next character boundary at or after `at`.
///
/// Reads only the byte at each candidate offset: a UTF-8 continuation byte is
/// `10xxxxxx`, and every other byte starts a scalar.
fn utf8_boundary_at_or_after(bytes: &[u8], mut at: usize) -> Option<usize> {
    if at > bytes.len() {
        return None;
    }
    while at < bytes.len() && (bytes[at] & 0xC0) == 0x80 {
        at += 1;
    }
    Some(at)
}

/// Byte offset of character `index`, walking scalars from `from_byte`.
///
/// Each step reads one leading byte, so a caller that starts from a nearby
/// index block pays that block's stride rather than the content's length.
fn utf8_offset_of_char(bytes: &[u8], from_byte: usize, steps: usize) -> Option<usize> {
    let mut at = from_byte;
    for _ in 0..steps {
        if at >= bytes.len() {
            return None;
        }
        at += utf8_encoded_len(bytes[at]);
    }
    (at <= bytes.len()).then_some(at)
}

#[inline]
unsafe fn typed_str_char_len(s: *const c_char) -> usize {
    // SAFETY: this `unsafe fn`'s caller passes `s` live or null, which `typed_str_cap` accepts.
    if let Some(cap) = unsafe { typed_str_cap(s) } {
        // SAFETY: `s` is a live string body whose capacity is `cap` (read above).
        let char_len = unsafe { settled_index(s, cap) };
        if char_len == STR_INDEX_ASCII {
            // SAFETY: this `unsafe fn`'s caller passes `s` live or null, which `typed_str_bytes`
            // accepts.
            return unsafe { typed_str_bytes(s) }.len();
        }
        return if char_len == u32::MAX {
            0
        } else {
            char_len as usize
        };
    }
    // SAFETY: this `unsafe fn`'s caller passes `s` live or null, which `typed_str_text` accepts.
    unsafe { typed_str_text(s) }.chars().count()
}

#[inline]
unsafe fn typed_str_char_boundary(s: *const c_char, index: usize) -> Option<usize> {
    // SAFETY: this `unsafe fn`'s caller passes `s` live or null, which `typed_str_cap` accepts.
    if let Some(cap) = unsafe { typed_str_cap(s) } {
        // SAFETY: the string's capacity is `cap` (read above), so its index footer follows the
        // `cap + 1` content bytes inside the allocation.
        let footer = unsafe { s.cast::<u8>().add(cap + 1).cast::<u32>() };
        // SAFETY: as above.
        let raw_char_len = unsafe { settled_index(s, cap) };
        if raw_char_len == STR_INDEX_ASCII {
            // SAFETY: this `unsafe fn`'s caller passes `s` live or null, which `typed_str_bytes`
            // accepts.
            let len = unsafe { typed_str_bytes(s) }.len();
            return (index <= len).then_some(index);
        }
        let char_len = raw_char_len as usize;
        if char_len == u32::MAX as usize {
            return None;
        }
        // SAFETY: this `unsafe fn`'s caller passes `s` live or null, which `typed_str_bytes`
        // accepts.
        let bytes = unsafe { typed_str_bytes(s) };
        if index > char_len {
            return None;
        }
        if index == char_len {
            return Some(bytes.len());
        }
        let block = index / STR_INDEX_STRIDE;
        let block_char = block * STR_INDEX_STRIDE;
        // SAFETY: a UTF-8 index holds one word per stride block after its first word, and `block`
        // is below the block count for `index`.
        let byte = unsafe { footer.add(1 + block).read_unaligned() } as usize;
        return utf8_offset_of_char(bytes, byte, index - block_char);
    }
    // No index to start from, so the walk is the content's own. A string
    // reaching here is a foreign C pointer, which no Gossamer value names.
    // SAFETY: this `unsafe fn`'s caller passes `s` live or null, which `typed_str_bytes` accepts.
    let bytes = unsafe { typed_str_bytes(s) };
    if index == 0 {
        return Some(0);
    }
    utf8_offset_of_char(bytes, 0, index)
}

#[inline]
unsafe fn typed_str_next_char_boundary(s: *const c_char, index: usize) -> Option<usize> {
    // SAFETY: this `unsafe fn`'s caller passes `s` live or null, which `typed_str_bytes` accepts.
    utf8_boundary_at_or_after(unsafe { typed_str_bytes(s) }, index)
}

/// Tests the private builder tag on a compiler-typed string.
///
///
/// # Safety
///
/// `s` comes from a slot the compiler typed as `String`, so it carries
/// the owner prefix every runtime string allocator writes. Region- and
/// static-backed strings fail the heap-destructor filter and route to the
/// copying path, exactly as the registry-backed probe does.
#[inline]
unsafe fn is_typed_builder(s: *const c_char) -> bool {
    // SAFETY: this `unsafe fn`'s caller passes `s` live or null, which
    // `typed_managed_string_owner` accepts.
    unsafe { typed_managed_string_owner(s) }.is_some()
        && unsafe { *s.cast::<u8>().sub(1) == STR_BUILDER_TAG }
}

/// Tag for growable strings allocated by `alloc_growable`.
/// Layout: `[cap:u32 LE][len:u32 LE][tag=0xAB][content(cap bytes)][NUL]`
/// `ptr` is 9 bytes past the start of the allocation (at `content[0]`).
/// `ptr[-1]` = tag, `ptr[-5..-1]` = len (u32 LE), `ptr[-9..-5]` = cap (u32 LE).
/// Total allocation: cap + 10 bytes.
const STR_BUILDER_TAG: u8 = gossamer_abi::string_layout::TAG_BUILDER;

/// High bit of a `STR_BUILDER` string's `rc:u32` field, set once the string
/// has escaped to another goroutine (`gos_rt_rc_mark_shared`). When set,
/// `gos_rt_str_retain` / `gos_rt_str_free` adjust the count with atomic
/// read-modify-write instead of the non-atomic fast path, so concurrent
/// clone/drop across goroutines cannot tear the count (the same biased-RC
/// protocol `RcHeader` objects use via their `SHARED_BIT`). The live count is
/// the low 31 bits; a string never reaches 2^31 references, so the bit never
/// collides with a real count.
pub(crate) const STR_SHARED: u32 = 1 << 31;

/// With [`STR_SHARED`] set, counts at or above this are pinned ([`str_pin`]).
const STR_PINNED_MIN: u32 = 1 << 30;

/// The count given to a pinned string. A retain or release already in progress
/// may still change it by one, so it sits well inside the pinned range.
const STR_PINNED: u32 = STR_PINNED_MIN | 1 << 29;

/// Tag for static string literals emitted into compiler-owned rodata.
/// `is_gos_string` uses this only on values already known by typed runtime RC
/// metadata to be Gossamer values; public raw-string entry points never probe
/// this prefix.
const STR_STATIC_TAG: u8 = gossamer_abi::string_layout::TAG_STATIC;

/// Tag for growable strings whose backing bytes live in an arena region.
/// Same `[cap][len][tag][content][NUL]` layout as `STR_BUILDER_TAG` (so
/// length reads and in-place append work identically), but the bytes are
/// freed wholesale at `arena_pop`, so `gos_rt_str_free` skips them.
const STR_REGION_TAG: u8 = gossamer_abi::string_layout::TAG_REGION;
const STR_INDEX_STRIDE: usize = gossamer_abi::string_layout::INDEX_STRIDE;
/// Character-count sentinel meaning "every byte is one character", i.e. the
/// content is ASCII. A character index then equals its byte offset, so the
/// per-block offsets are the identity and are neither written nor read. This
/// keeps the common case off the O(len) `char_indices` walk that building the
/// index otherwise costs on every allocation and every append.
pub(crate) const STR_INDEX_ASCII: u32 = gossamer_abi::string_layout::INDEX_ASCII;

/// Character-count sentinel meaning the content is UTF-8 whose index has not
/// been built: see [`index_when_read`].
const STR_INDEX_DEFERRED: u32 = gossamer_abi::string_layout::INDEX_DEFERRED;

/// Content at least this long is indexed by the first read that needs the
/// index. Much text that long is read, compared, or sent by its bytes alone,
/// and the index is a pass over all of it.
const DEFERRED_INDEX_BYTES: usize = 256;

#[inline]
const fn str_index_slots(cap: usize) -> usize {
    cap / STR_INDEX_STRIDE + 2
}

#[inline]
const fn str_index_bytes(cap: usize) -> usize {
    str_index_slots(cap) * std::mem::size_of::<u32>()
}

#[inline]
unsafe fn rebuild_str_index(s: *mut c_char, len: usize, cap: usize) {
    // SAFETY: this `unsafe fn`'s caller passes `s` a string body of `len` content bytes and
    // capacity `cap`.
    let bytes = unsafe { std::slice::from_raw_parts(s.cast::<u8>(), len) };
    // SAFETY: the index footer follows the `cap + 1` content bytes inside the allocation.
    let footer = unsafe { s.cast::<u8>().add(cap + 1).cast::<u32>() };
    // The ASCII test is a vectorised scan, where validation walks sequences.
    if is_ascii_text(bytes) {
        // SAFETY: `footer` addresses the footer's first word.
        unsafe { footer.write_unaligned(STR_INDEX_ASCII) };
    } else if std::str::from_utf8(bytes).is_err() {
        // SAFETY: `footer` addresses the footer's first word.
        unsafe { footer.write_unaligned(u32::MAX) };
    } else {
        // SAFETY: `bytes` is UTF-8 (checked above), and `footer` is its body's index.
        unsafe { index_when_read(bytes, footer) };
    }
}

/// `bytes.is_ascii()`, answered for up to 16 bytes from two loads that
/// overlap in the middle: most strings a program builds are that short, and
/// the general scan reads them a byte at a time.
#[inline]
fn is_ascii_text(bytes: &[u8]) -> bool {
    const HIGH_BITS: u64 = 0x8080_8080_8080_8080;
    if bytes.len() > 16 {
        return bytes.is_ascii();
    }
    let merged = if let (Some(head), Some(tail)) = (bytes.first_chunk::<8>(), bytes.last_chunk()) {
        u64::from_ne_bytes(*head) | u64::from_ne_bytes(*tail)
    } else if let (Some(head), Some(tail)) = (bytes.first_chunk::<4>(), bytes.last_chunk()) {
        u64::from(u32::from_ne_bytes(*head) | u32::from_ne_bytes(*tail))
    } else if let (Some(first), Some(last)) = (bytes.first(), bytes.last()) {
        u64::from(first | bytes[bytes.len() / 2] | last)
    } else {
        0
    };
    merged & HIGH_BITS == 0
}

/// Writes the character index of content known to be UTF-8.
///
/// Every character starts at a byte that is not a continuation byte, so the
/// index reads leading bytes rather than decoding each scalar.
///
/// # Safety
///
/// `s` is a string body with `cap` bytes of content capacity whose
/// first `len` bytes are UTF-8.
#[inline]
unsafe fn index_utf8_content(s: *mut c_char, len: usize, cap: usize) {
    // SAFETY: this `unsafe fn`'s caller passes `s` a string body of `len` content bytes and
    // capacity `cap`.
    let bytes = unsafe { std::slice::from_raw_parts(s.cast::<u8>(), len) };
    // SAFETY: the index footer follows the `cap + 1` content bytes inside the allocation.
    let footer = unsafe { s.cast::<u8>().add(cap + 1).cast::<u32>() };
    if is_ascii_text(bytes) {
        // SAFETY: `footer` addresses the footer's first word.
        unsafe { footer.write_unaligned(STR_INDEX_ASCII) };
    } else {
        // SAFETY: `bytes` is UTF-8 (this `unsafe fn`'s caller), and `footer` is its body's index.
        unsafe { index_when_read(bytes, footer) };
    }
}

/// Builds the index of `s` if that was left to its first read, before another
/// goroutine can read the string too.
///
/// # Safety
///
/// `s` is null or a live string body that only this goroutine reaches.
pub(crate) unsafe fn settle_before_sharing(s: *const c_char) {
    // SAFETY: this function's contract.
    unsafe {
        if let Some(cap) = typed_str_cap(s) {
            settled_index(s, cap);
        }
    }
}

/// Writes the character index of UTF-8 `bytes` that are not all ASCII, or
/// leaves a long one to [`settled_index`].
///
/// # Safety
///
/// As [`index_wide_content`].
#[inline]
unsafe fn index_when_read(bytes: &[u8], footer: *mut u32) {
    // SAFETY: this function's contract.
    unsafe {
        if bytes.len() < DEFERRED_INDEX_BYTES {
            index_wide_content(bytes, footer);
        } else {
            footer.write_unaligned(STR_INDEX_DEFERRED);
        }
    }
}

/// The first word of the index of the string body `s`, its index built now if
/// that was left to the first read.
///
/// A string's index is only deferred while one goroutine can reach it:
/// [`gos_rt_str_mark_shared`] settles it before another one can.
///
/// # Safety
///
/// `s` is a live string body of capacity `cap`.
#[inline]
unsafe fn settled_index(s: *const c_char, cap: usize) -> u32 {
    // SAFETY: the index footer follows the `cap + 1` content bytes inside the allocation.
    unsafe {
        let footer = s.cast::<u8>().add(cap + 1).cast::<u32>();
        let first = footer.read_unaligned();
        if first != STR_INDEX_DEFERRED {
            return first;
        }
        index_wide_content(typed_str_bytes(s), footer.cast_mut());
        footer.read_unaligned()
    }
}

/// Writes the character index of UTF-8 `bytes` that are not all ASCII.
///
/// # Safety
///
/// `footer` addresses the character index of a string body whose capacity is
/// at least `bytes.len()`.
// Out of line so that ASCII text keeps no registers for the walk.
#[inline(never)]
unsafe fn index_wide_content(bytes: &[u8], footer: *mut u32) {
    let len = bytes.len();
    let mut chars = 0usize;
    let mut offset = 0usize;
    let words = bytes.chunks_exact(8);
    let rest_at = len - words.remainder().len();
    for word in words {
        let starts = utf8_char_starts(word);
        // Each start is the top bit of its byte, so the multiply sums them into the top byte.
        let leads = ((starts >> 7).wrapping_mul(0x0101_0101_0101_0101) >> 56) as usize;
        let in_block = chars % STR_INDEX_STRIDE;
        // How many characters this word starts before the one that starts a block. A word
        // holds fewer characters than a block, so it starts at most one.
        let before = (STR_INDEX_STRIDE - in_block) % STR_INDEX_STRIDE;
        if before < leads {
            let mut rest = starts;
            for _ in 0..before {
                rest &= rest - 1;
            }
            let at = (rest.trailing_zeros() / 8) as usize;
            // SAFETY: `footer` addresses an index sized for the string's capacity, whose block
            // for the character `before` past `chars` exists.
            unsafe {
                footer
                    .add(1 + (chars + before) / STR_INDEX_STRIDE)
                    .write_unaligned((offset + at) as u32);
            }
        }
        chars += leads;
        offset += 8;
    }
    for (at, &byte) in bytes[rest_at..].iter().enumerate() {
        // SAFETY: `footer` addresses an index sized for the string's capacity, which covers every
        // char start.
        chars = unsafe { index_char_start(footer, chars, rest_at + at, byte) };
    }
    // SAFETY: `footer` addresses the footer's first word.
    unsafe { footer.write_unaligned(chars as u32) };
}

/// The bytes of the eight in `word` that start a character, as the top bit of
/// each such byte, the first byte lowest: those whose top two bits are not
/// `10`.
#[inline]
fn utf8_char_starts(word: &[u8]) -> u64 {
    let mut raw = [0u8; 8];
    raw.copy_from_slice(word);
    let x = u64::from_le_bytes(raw);
    // Bit 7 set and bit 6 clear, per byte, marks a continuation: shifting left by one moves
    // each byte's bit 6 into its bit 7 position.
    !(x & !(x << 1)) & 0x8080_8080_8080_8080
}

/// Counts `byte`, at `offset`, toward the character index: a character that
/// starts a block records the block's byte offset. Answers the new count.
///
///
/// # Safety
///
/// `footer` is the index footer of a string with room for the entry
/// of the block `chars` falls in.
#[inline]
unsafe fn index_char_start(footer: *mut u32, chars: usize, offset: usize, byte: u8) -> usize {
    if byte & 0xC0 == 0x80 {
        return chars;
    }
    if chars.is_multiple_of(STR_INDEX_STRIDE) {
        // SAFETY: this `unsafe fn`'s caller passes `footer` an index sized for the string's
        // capacity, whose block for `chars` exists.
        unsafe {
            footer
                .add(1 + chars / STR_INDEX_STRIDE)
                .write_unaligned(offset as u32);
        }
    }
    chars + 1
}

/// Extends the footer character index after an in-place append. The previous
/// implementation rebuilt it from byte zero on every append, making otherwise
/// amortized string builders quadratic.
#[inline]
unsafe fn extend_str_index(s: *mut c_char, old_len: usize, added: &[u8], cap: usize) {
    // SAFETY: this `unsafe fn`'s caller passes `s` a body of capacity `cap`, whose index footer
    // follows its content.
    let footer = unsafe { s.cast::<u8>().add(cap + 1).cast::<u32>() };
    // SAFETY: `footer` addresses the footer's first word.
    let old_chars = unsafe { footer.read_unaligned() };
    if old_chars == u32::MAX {
        // SAFETY: this `unsafe fn`'s caller passes `s` a body of capacity `cap` holding `old_len
        // + added.len()` content bytes.
        unsafe { rebuild_str_index(s, old_len + added.len(), cap) };
        return;
    }
    if old_chars == STR_INDEX_DEFERRED {
        if std::str::from_utf8(added).is_err() {
            // SAFETY: `footer` addresses the footer's first word.
            unsafe { footer.write_unaligned(u32::MAX) };
        }
        return;
    }
    if old_chars == STR_INDEX_ASCII {
        // Appending ASCII to ASCII keeps the identity index; anything else
        // needs real offsets for the whole content.
        if added.is_ascii() {
            return;
        }
        // SAFETY: this `unsafe fn`'s caller passes `s` a body of capacity `cap` holding `old_len
        // + added.len()` content bytes.
        unsafe { rebuild_str_index(s, old_len + added.len(), cap) };
        return;
    }
    let Ok(text) = std::str::from_utf8(added) else {
        // SAFETY: `footer` addresses the footer's first word.
        unsafe { footer.write_unaligned(u32::MAX) };
        return;
    };
    let mut added_chars = 0usize;
    for (byte_offset, _) in text.char_indices() {
        let char_index = old_chars as usize + added_chars;
        if char_index.is_multiple_of(STR_INDEX_STRIDE) {
            // SAFETY: the index is sized for the capacity, so the block for `char_index` exists.
            unsafe {
                footer
                    .add(1 + char_index / STR_INDEX_STRIDE)
                    .write_unaligned((old_len + byte_offset) as u32);
            }
        }
        added_chars += 1;
    }
    // SAFETY: `footer` addresses the footer's first word.
    unsafe { footer.write_unaligned(old_chars.saturating_add(added_chars as u32)) };
}

#[inline]
pub(crate) unsafe fn typed_str_cap(s: *const c_char) -> Option<usize> {
    if s.is_null() || !has_typed_body_shape(s) {
        return None;
    }
    // SAFETY: `s` is non-null (checked above), and this `unsafe fn`'s caller passes a live string
    // body.
    let tag = unsafe { *s.cast::<u8>().sub(1) };
    if !matches!(tag, STR_BUILDER_TAG | STR_STATIC_TAG | STR_REGION_TAG) {
        return None;
    }
    // SAFETY: a typed body (tag checked above) carries its capacity nine bytes before the body.
    let p = unsafe { s.cast::<u8>().sub(9) };
    // SAFETY: `p` addresses those four capacity bytes.
    Some(u32::from_le_bytes(unsafe { [*p, *p.add(1), *p.add(2), *p.add(3)] }) as usize)
}

/// Whether `s` carries a character index that records its content as ASCII.
///
///
/// # Safety
///
/// `s` is null or a Gossamer string body.
#[inline]
unsafe fn typed_str_is_ascii(s: *const c_char) -> bool {
    // SAFETY: this `unsafe fn`'s caller passes `s` live or null, which `typed_str_cap` accepts.
    let Some(cap) = (unsafe { typed_str_cap(s) }) else {
        return false;
    };
    // SAFETY: the string's capacity is `cap` (read above), so its index footer follows the `cap +
    // 1` content bytes inside the allocation.
    let footer = unsafe { s.cast::<u8>().add(cap + 1).cast::<u32>() };
    // SAFETY: `footer` addresses the footer's first word.
    (unsafe { footer.read_unaligned() }) == STR_INDEX_ASCII
}

#[inline]
fn is_managed_string(s: *const c_char) -> bool {
    // SAFETY: a managed string (checked first) is a typed body whose tag byte precedes it.
    managed_string_owner(s).is_some() && unsafe { *s.cast::<u8>().sub(1) == STR_BUILDER_TAG }
}

/// Copies `n` non-overlapping bytes from `src` to `dst`, keeping short copies
/// inline with overlapping fixed-width loads/stores instead of calling the
/// platform `memcpy`. The static-musl release link resolves `memcpy` to musl's
/// scalar routine, whose per-call overhead dominates the short copies that k-mer
/// keys and small-string content produce (glibc hides this with a SIMD ifunc;
/// musl does not). Large copies fall through to `memcpy`, where throughput
/// dominates and the call is amortised. This mirrors how the Go runtime's
/// `memmove` and optimised libc `memcpy`s special-case small sizes.
///
///
/// # Safety
///
/// `src` is readable and `dst` writable for `n` bytes, and the two
/// ranges do not overlap.
#[inline]
pub(crate) unsafe fn copy_small_bytes(src: *const u8, dst: *mut u8, n: usize) {
    // SAFETY: this `unsafe fn`'s caller passes `src` and `dst` each addressing `n` bytes, not
    // overlapping.
    unsafe {
        if n >= 32 {
            std::ptr::copy_nonoverlapping(src, dst, n);
        } else if n >= 16 {
            let a0 = (src as *const u64).read_unaligned();
            let a1 = (src.add(8) as *const u64).read_unaligned();
            let b0 = (src.add(n - 16) as *const u64).read_unaligned();
            let b1 = (src.add(n - 8) as *const u64).read_unaligned();
            (dst as *mut u64).write_unaligned(a0);
            (dst.add(8) as *mut u64).write_unaligned(a1);
            (dst.add(n - 16) as *mut u64).write_unaligned(b0);
            (dst.add(n - 8) as *mut u64).write_unaligned(b1);
        } else if n >= 8 {
            let a = (src as *const u64).read_unaligned();
            let b = (src.add(n - 8) as *const u64).read_unaligned();
            (dst as *mut u64).write_unaligned(a);
            (dst.add(n - 8) as *mut u64).write_unaligned(b);
        } else if n >= 4 {
            let a = (src as *const u32).read_unaligned();
            let b = (src.add(n - 4) as *const u32).read_unaligned();
            (dst as *mut u32).write_unaligned(a);
            (dst.add(n - 4) as *mut u32).write_unaligned(b);
        } else if n >= 2 {
            let a = (src as *const u16).read_unaligned();
            let b = (src.add(n - 2) as *const u16).read_unaligned();
            (dst as *mut u16).write_unaligned(a);
            (dst.add(n - 2) as *mut u16).write_unaligned(b);
        } else if n == 1 {
            *dst = *src;
        }
    }
}

/// Compares two byte slices without a libc call for short inputs.
///
/// The static-musl release link resolves `memcmp` to musl's scalar byte loop,
/// and a hash table compares its candidate key on every probe that hits, so a
/// map of short keys pays that loop per lookup (glibc hides the same cost
/// behind a SIMD ifunc; musl does not). Short slices are compared here as a
/// few overlapping fixed-width loads, the same shape [`copy_small_bytes`]
/// uses for the copy side, and longer ones walk 32-byte blocks of the same.
/// The standard comparison is what a growing dictionary key reached, at about
/// six hundred instructions per compare.
#[inline]
pub(crate) fn bytes_eq(a: &[u8], b: &[u8]) -> bool {
    let n = a.len();
    if n != b.len() {
        return false;
    }
    let (pa, pb) = (a.as_ptr(), b.as_ptr());
    if n >= 32 {
        // SAFETY: every read is inside `0..n`, which both slices hold: the
        // loop stops with 32 bytes still ahead of `i`, and the final block
        // starts at `n - 32`, overlapping the one before it where the length
        // is not a whole number of blocks.
        unsafe {
            let mut i = 0usize;
            while i + 32 <= n {
                if load64(pa.add(i)) != load64(pb.add(i))
                    || load64(pa.add(i + 8)) != load64(pb.add(i + 8))
                    || load64(pa.add(i + 16)) != load64(pb.add(i + 16))
                    || load64(pa.add(i + 24)) != load64(pb.add(i + 24))
                {
                    return false;
                }
                i += 32;
            }
            let tail = n - 32;
            return load64(pa.add(tail)) == load64(pb.add(tail))
                && load64(pa.add(tail + 8)) == load64(pb.add(tail + 8))
                && load64(pa.add(tail + 16)) == load64(pb.add(tail + 16))
                && load64(pa.add(tail + 24)) == load64(pb.add(tail + 24));
        }
    }
    // SAFETY: every read below is bounded by `n`, which both slices hold, and
    // the trailing reads start at `n - width` so they stay inside the same
    // range. Unaligned reads are explicit.
    unsafe {
        if n >= 16 {
            load64(pa) == load64(pb)
                && load64(pa.add(8)) == load64(pb.add(8))
                && load64(pa.add(n - 16)) == load64(pb.add(n - 16))
                && load64(pa.add(n - 8)) == load64(pb.add(n - 8))
        } else if n >= 8 {
            load64(pa) == load64(pb) && load64(pa.add(n - 8)) == load64(pb.add(n - 8))
        } else if n >= 4 {
            load32(pa) == load32(pb) && load32(pa.add(n - 4)) == load32(pb.add(n - 4))
        } else if n >= 2 {
            load16(pa) == load16(pb) && load16(pa.add(n - 2)) == load16(pb.add(n - 2))
        } else if n == 1 {
            *pa == *pb
        } else {
            true
        }
    }
}

/// # Safety
///
/// `p` is readable for 8 bytes.
#[inline]
unsafe fn load64(p: *const u8) -> u64 {
    // SAFETY: this `unsafe fn`'s caller passes `p` addressing eight readable bytes.
    unsafe { p.cast::<u64>().read_unaligned() }
}

/// # Safety
///
/// `p` is readable for 4 bytes.
#[inline]
unsafe fn load32(p: *const u8) -> u32 {
    // SAFETY: this `unsafe fn`'s caller passes `p` addressing four readable bytes.
    unsafe { p.cast::<u32>().read_unaligned() }
}

/// # Safety
///
/// `p` is readable for 2 bytes.
#[inline]
unsafe fn load16(p: *const u8) -> u16 {
    // SAFETY: this `unsafe fn`'s caller passes `p` addressing two readable bytes.
    unsafe { p.cast::<u16>().read_unaligned() }
}

/// Copies a string part into a newly allocated builder, tolerating allocator
/// address reuse that places the destination over stale source storage.
#[inline]
unsafe fn copy_builder_part(src: *const u8, dst: *mut u8, n: usize) {
    let src_addr = src as usize;
    let dst_addr = dst as usize;
    let overlaps =
        n != 0 && src_addr < dst_addr.saturating_add(n) && dst_addr < src_addr.saturating_add(n);
    if overlaps {
        // SAFETY: the caller provides readable/writable ranges of `n` bytes;
        // `copy` explicitly permits overlap (memmove semantics).
        unsafe { std::ptr::copy(src, dst, n) };
    } else {
        // SAFETY: the range check above proves the caller's valid ranges do
        // not overlap, satisfying `copy_small_bytes`' stronger contract.
        unsafe { copy_small_bytes(src, dst, n) };
    }
}

/// Allocates an owned `Box<[u8]>` holding `src`'s bytes via the inline
/// small-copy path, so short keys avoid a libc `memcpy` call (see
/// [`copy_small_bytes`]). Used by the string-keyed map insert paths, where a
/// k-mer key is copied into the map's own storage on a miss.
#[inline]
pub(crate) fn boxed_bytes(src: &[u8]) -> Box<[u8]> {
    let mut b: Box<[std::mem::MaybeUninit<u8>]> = Box::new_uninit_slice(src.len());
    // SAFETY: `b` has `src.len()` writable bytes, all written by the copy below;
    // `src` and the fresh `b` are distinct allocations, so they do not overlap.
    unsafe {
        copy_small_bytes(src.as_ptr(), b.as_mut_ptr().cast::<u8>(), src.len());
        b.assume_init()
    }
}

/// Allocates a growable string with `cap` bytes of content capacity.
/// `parts` are concatenated into the initial content (total must be <= cap).
/// Returns a pointer to `content[0]`; the 9-byte header lives just before it.
fn alloc_growable(parts: &[&[u8]], cap: usize) -> *mut c_char {
    alloc_growable_forced(parts, cap, false)
}

/// Storage for a string body.
///
/// The Rust global-allocator facade routes a request through mimalloc's
/// aligned entry, which pads it by 8 to 16 bytes and takes the aligned free
/// path on the way back. Plain `mi_malloc` returns the bin the size asks for
/// and guarantees 16-byte alignment, which covers the 8 this layout wants.
/// The sanitizer and wasm builds keep the facade, where the global allocator
/// is the system one and mixing would free across allocators.
///
/// A body large enough to be mapped comes from the global allocator, which
/// gives a block that size a mapping of its own: the capacity it has not
/// filled costs no memory, and it grows in place (see
/// [`grow_large_builder`]).
#[inline]
fn string_body_alloc(layout: Layout) -> *mut u8 {
    // A body the system can never back is refused like an allocation that
    // failed, rather than mapped lazily by an allocator that overcommits.
    if crate::memory_limit::exceeds_commit_limit(layout.size() as u128) {
        return std::ptr::null_mut();
    }
    #[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
    {
        if !crate::c_abi::vec::mapped::is_mapped(layout.size()) {
            // SAFETY: `mi_malloc` accepts any size and answers null on failure.
            return unsafe { libmimalloc_sys::mi_malloc(layout.size()).cast() };
        }
        large_string_body_alloc(layout)
    }
    #[cfg(any(tsan, miri, fuzzing, target_arch = "wasm32"))]
    // SAFETY: `layout` has a non-zero size (a string's header and terminator at least).
    unsafe {
        alloc(layout)
    }
}

/// [`string_body_alloc`] for a body large enough to be mapped, out of line so
/// the small-body path stays short.
#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
#[cold]
#[inline(never)]
fn large_string_body_alloc(layout: Layout) -> *mut u8 {
    // SAFETY: `layout` has a non-zero size (a string's header and terminator at least).
    unsafe { alloc(layout) }
}

/// Companion to [`string_body_alloc`].
#[inline]
unsafe fn string_body_free(base: *mut u8, layout: Layout) {
    #[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
    {
        if !crate::c_abi::vec::mapped::is_mapped(layout.size()) {
            // SAFETY: this `unsafe fn`'s caller passes `base` a string allocation that nothing
            // uses afterwards.
            unsafe { libmimalloc_sys::mi_free(base.cast()) };
            return;
        }
        // SAFETY: forwarded from this function's caller.
        unsafe { large_string_body_free(base, layout) }
    }
    #[cfg(any(tsan, miri, fuzzing, target_arch = "wasm32"))]
    // SAFETY: this `unsafe fn`'s caller passes `base` as a block of `layout`, not freed before.
    unsafe {
        dealloc(base, layout)
    }
}

/// [`string_body_free`] for a body large enough to be mapped, out of line so
/// the small-body path stays short.
///
/// # Safety
///
/// As [`string_body_free`].
#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
#[cold]
#[inline(never)]
unsafe fn large_string_body_free(base: *mut u8, layout: Layout) {
    // SAFETY: the caller passes `base` as a block of `layout`'s size class, not freed before;
    // the global allocator tells its own mappings from mimalloc's blocks.
    unsafe { dealloc(base, layout) };
}

/// Appends `parts` to the solely held heap builder `acc` by reallocating its
/// body to `new_cap`, or answers `None` when the body is not one the global
/// allocator grows in place.
///
/// A body of a mapped size grows as a mapping: its content and pages stay,
/// and the capacity the appends have not reached is never touched, so a
/// document built by appending holds about its own length rather than the old
/// and new buffers of each doubling.
///
/// # Safety
///
/// `acc` is a live builder body of capacity `cap` holding `len_a` content
/// bytes, with a reference count of one that this call consumes, and
/// `len_a` plus the parts' length exceeds `cap` and fits in `new_cap`.
unsafe fn grow_large_builder(
    acc: *const c_char,
    len_a: usize,
    cap: usize,
    parts: &[&[u8]],
    new_cap: usize,
) -> Option<*mut c_char> {
    let old_total = STRING_BODY_OFFSET + cap + 1 + str_index_bytes(cap);
    let base = acc.cast::<u8>().cast_mut().wrapping_sub(STRING_BODY_OFFSET);
    if !crate::c_abi::vec::mapped::is_mapped(old_total) || new_cap > u32::MAX as usize {
        return None;
    }
    // SAFETY: a builder body's owner sits `STRING_BODY_OFFSET` below it.
    if unsafe { (*base.cast::<StringOwner>()).destructor } != STRING_DTOR_HEAP {
        return None;
    }
    let added: usize = parts.iter().map(|p| p.len()).sum();
    let new_total = STRING_BODY_OFFSET + new_cap + 1 + str_index_bytes(new_cap);
    if crate::memory_limit::exceeds_commit_limit(new_total as u128) {
        return None;
    }
    // SAFETY: the body is a global-allocator block of `old_total` bytes, at
    // the alignment every string body has, held only by this call.
    let base = unsafe {
        realloc(
            base,
            Layout::from_size_align_unchecked(old_total, 8),
            new_total,
        )
    };
    if base.is_null() {
        return None;
    }
    unregister_heap_string_body(acc);
    // SAFETY: `base` now holds `new_total` bytes whose first `old_total` are
    // the body as it was: the index footer moves to where the new capacity
    // puts it before the appended content covers its old place.
    unsafe {
        let content = base.add(STRING_BODY_OFFSET);
        std::ptr::copy(
            content.add(cap + 1),
            content.add(new_cap + 1),
            str_index_bytes(cap),
        );
        let mut at = len_a;
        for part in parts {
            std::ptr::copy_nonoverlapping(part.as_ptr(), content.add(at), part.len());
            at += part.len();
        }
        *content.add(at) = 0;
        let hdr = base.add(STRING_OWNER_BYTES);
        std::ptr::copy_nonoverlapping((new_cap as u32).to_le_bytes().as_ptr(), hdr.add(4), 4);
        std::ptr::copy_nonoverlapping((at as u32).to_le_bytes().as_ptr(), hdr.add(8), 4);
        let body = content.cast::<c_char>();
        (*base.cast::<StringOwner>()).check = owner_check(body);
        register_heap_string_body(body);
        extend_str_index(
            body,
            len_a,
            std::slice::from_raw_parts(content.add(len_a), added),
            new_cap,
        );
        Some(body)
    }
}

/// Allocates a growable string, promoting it to the heap when `force_heap` is
/// set or any non-empty input slice points into region storage.
fn alloc_growable_forced(parts: &[&[u8]], cap: usize, force_heap: bool) -> *mut c_char {
    let content_len: usize = parts.iter().map(|p| p.len()).sum();
    // A region-backed source can escape the compiler-generated arena scope
    // that created it. If the destination were allocated in the next active
    // region, slab recycling could place it over its own source bytes. Promote
    // copies of region storage to the heap before allocating the destination.
    let force_heap = force_heap
        || parts
            .iter()
            .any(|part| crate::c_abi::rc::in_region_arena(part.as_ptr()));
    alloc_growable_with_fill(content_len, cap, force_heap, |out| {
        let mut off = 0;
        for p in parts {
            // SAFETY: `alloc_growable_with_fill` passes `cap` writable content
            // bytes and `cap >= content_len`; this loop writes each input part
            // exactly once into the first `content_len` bytes.
            unsafe {
                copy_builder_part(p.as_ptr(), out.add(off), p.len());
            }
            off += p.len();
        }
    })
}

/// What an allocation already knows about the content it is filled with,
/// which decides how much of it the character index has to read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum KnownText {
    /// Every byte is ASCII.
    Ascii,
    /// The bytes are UTF-8.
    Utf8,
    /// Nothing is known; the bytes are validated.
    Unchecked,
}

/// Allocates a growable runtime string and lets `fill` initialise exactly the
/// first `content_len` bytes of the content region.
pub(crate) fn alloc_growable_with_fill<F>(
    content_len: usize,
    cap: usize,
    force_heap: bool,
    fill: F,
) -> *mut c_char
where
    F: FnOnce(*mut u8),
{
    alloc_growable_filled(content_len, cap, force_heap, KnownText::Unchecked, fill)
}

/// Bytes a buffer that becomes a string body keeps in front of its content,
/// for [`string_from_prefixed`] to write the header into.
pub(crate) const BODY_PREFIX_BYTES: usize = STRING_BODY_OFFSET;

/// The block size a string of `content_len` bytes made by
/// [`string_from_prefixed`] takes, so a buffer sized to it is adopted in
/// place rather than grown.
pub(crate) const fn prefixed_block_len(content_len: usize) -> usize {
    STRING_BODY_OFFSET + content_len + 1 + str_index_bytes(content_len)
}

/// The string whose content is `buf[BODY_PREFIX_BYTES..]`, made
/// from `buf`'s own block when a string can own it, so the content is not
/// copied; otherwise a copy of the content.
///
/// A string's block is the allocator's own, and inside an arena region a
/// fresh string belongs to the region, so those cases copy.
pub(crate) fn string_from_prefixed(buf: Vec<u8>) -> *mut c_char {
    known_from_prefixed(buf, KnownText::Unchecked)
}

/// [`string_from_prefixed`] for content the caller knows is UTF-8.
///
/// # Safety
/// `buf[BODY_PREFIX_BYTES..]` is UTF-8.
pub(crate) unsafe fn utf8_string_from_prefixed(buf: Vec<u8>) -> *mut c_char {
    known_from_prefixed(buf, KnownText::Utf8)
}

/// [`string_from_prefixed`] for content that must be UTF-8, or the buffer back
/// when it is not. The content is read once for both the check and what its
/// character index needs to know.
pub(crate) fn text_from_prefixed(buf: Vec<u8>) -> Result<*mut c_char, Vec<u8>> {
    let content = &buf[BODY_PREFIX_BYTES..];
    let known = if is_ascii_text(content) {
        KnownText::Ascii
    } else if std::str::from_utf8(content).is_ok() {
        KnownText::Utf8
    } else {
        return Err(buf);
    };
    Ok(known_from_prefixed(buf, known))
}

/// [`string_from_prefixed`] for content `known` describes.
fn known_from_prefixed(buf: Vec<u8>, known: KnownText) -> *mut c_char {
    debug_assert!(buf.len() >= BODY_PREFIX_BYTES);
    #[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
    if !crate::c_abi::rc::region_is_active() && u32::try_from(buf.len()).is_ok() {
        return adopt_prefixed(buf, known);
    }
    let _ = known;
    alloc_cstring(&buf[BODY_PREFIX_BYTES..])
}

/// [`string_from_prefixed`] for a buffer whose block the string takes over.
#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
fn adopt_prefixed(mut buf: Vec<u8>, known: KnownText) -> *mut c_char {
    let content_len = buf.len() - BODY_PREFIX_BYTES;
    let cap = content_len;
    let total = STRING_BODY_OFFSET + cap + 1 + str_index_bytes(cap);
    buf.reserve_exact(total - buf.len());
    // A buffer sized for a larger document gives back what this one does
    // not use; the allocator keeps the block in place when little is.
    buf.shrink_to(total);
    crate::c_abi::ledger::benchmark_allocation(total);
    let mut buf = std::mem::ManuallyDrop::new(buf);
    // A word-aligned `Vec<u8>` block comes from `mi_malloc`, as a string
    // body's does, so the string's free returns it to the same allocator.
    // SAFETY: the block holds at least `total` bytes with the content in
    // place after the prefix, and the string takes it over whole.
    unsafe {
        init_string_body(
            buf.as_mut_ptr(),
            content_len,
            cap,
            STR_BUILDER_TAG,
            false,
            true,
            known,
        )
    }
}

/// Allocates a string of `len` ASCII bytes that `fill` writes in full.
/// `force_heap` keeps the string out of the open region, as a copy of
/// region-backed bytes must be.
pub(crate) fn alloc_ascii_with_fill<F>(len: usize, force_heap: bool, fill: F) -> *mut c_char
where
    F: FnOnce(*mut u8),
{
    alloc_growable_filled(len, len, force_heap, KnownText::Ascii, fill)
}

/// A runtime string holding `text`. Valid UTF-8 needs no second check, so
/// ASCII text takes the ASCII path, one byte of it the shared static string,
/// and other text builds its character index without validating it.
pub(crate) fn alloc_text_cstring(text: &str) -> *mut c_char {
    let bytes = text.as_bytes();
    if bytes.is_ascii() {
        return alloc_ascii_cstring(bytes);
    }
    let force_heap = crate::c_abi::rc::in_region_arena(bytes.as_ptr());
    alloc_growable_filled(
        bytes.len(),
        bytes.len(),
        force_heap,
        KnownText::Utf8,
        |out| unsafe {
            // SAFETY: the allocation passes `bytes.len()` writable content bytes.
            copy_builder_part(bytes.as_ptr(), out, bytes.len());
        },
    )
}

/// Copies `bytes`, which the caller has proven ASCII, into a fresh string.
/// Knowing the content is ASCII lets the character index be written as the
/// identity instead of rescanning the bytes just copied.
pub(crate) fn alloc_ascii_cstring(bytes: &[u8]) -> *mut c_char {
    debug_assert!(
        bytes.is_ascii(),
        "alloc_ascii_cstring: content is not ASCII"
    );
    match bytes {
        [] => return empty_string(),
        [byte] => {
            if let Some(literal) = ascii_string(*byte) {
                return literal;
            }
        }
        _ => {}
    }
    let force_heap = crate::c_abi::rc::in_region_arena(bytes.as_ptr());
    alloc_growable_filled(
        bytes.len(),
        bytes.len(),
        force_heap,
        KnownText::Ascii,
        |out| unsafe {
            // SAFETY: the allocation passes `bytes.len()` writable content bytes.
            copy_builder_part(bytes.as_ptr(), out, bytes.len());
        },
    )
}

/// Copies `bytes`, a slice of the string `source`, into a fresh string. A slice
/// of ASCII text is ASCII, so when `source`'s index says it is the copy takes
/// that index instead of scanning the bytes it was just written.
///
/// # Safety
///
/// `source` is null or a Gossamer string body, and `bytes` holds text copied
/// from within its content.
#[inline]
pub(crate) unsafe fn alloc_slice_cstring(source: *const c_char, bytes: &[u8]) -> *mut c_char {
    // One ASCII byte is valid text whatever the source holds, so it is the
    // static string for that byte.
    if let [byte] = bytes
        && let Some(literal) = ascii_string(*byte)
    {
        return literal;
    }
    // SAFETY: this `unsafe fn`'s caller passes `source` null or live, which the probe accepts.
    if unsafe { typed_str_is_ascii(source) } {
        return alloc_ascii_cstring(bytes);
    }
    // SAFETY: this `unsafe fn`'s caller passes `source` null or live, which the probe accepts.
    if unsafe { typed_str_known_utf8(source) } && utf8_slice_is_whole(bytes) {
        let force_heap = crate::c_abi::rc::in_region_arena(bytes.as_ptr());
        return alloc_growable_filled(
            bytes.len(),
            bytes.len(),
            force_heap,
            KnownText::Utf8,
            |out| unsafe {
                // SAFETY: the allocation passes `bytes.len()` writable content
                // bytes.
                copy_builder_part(bytes.as_ptr(), out, bytes.len());
            },
        );
    }
    alloc_cstring(bytes)
}

/// The live-piece count and size of a slab, at the front of its allocation.
#[repr(C)]
struct SlabHeader {
    live: AtomicU32,
    total: usize,
}

const SLAB_HEADER_BYTES: usize = std::mem::size_of::<SlabHeader>();
const _: () = assert!(SLAB_HEADER_BYTES.is_multiple_of(8));

/// The bytes a slab piece of `len` content bytes takes: a builder with no
/// spare capacity, then the four-byte distance back to its slab, rounded so
/// the next piece starts on the 8-byte alignment every body's shape assumes.
const fn slab_piece_bytes(len: usize) -> usize {
    (STRING_BODY_OFFSET + len + 1 + str_index_bytes(len) + 4 + 7) & !7
}

/// Copies `pieces`, windows of the string `source`, into fresh strings, and
/// answers them in order.
///
/// Two or more pieces of text known to be UTF-8 share one allocation: each is
/// an ordinary builder with no spare capacity, so every reader and the inline
/// fast paths see a heap string, and an append, which never fits, copies the
/// piece out. The allocation is freed with its last piece. Anything else is
/// copied piece by piece.
///
/// # Safety
///
/// `source` is null or a Gossamer string body, and each piece is text copied
/// from within its content.
pub(crate) unsafe fn alloc_slice_pieces(source: *const c_char, pieces: &[&str]) -> Vec<i64> {
    let one_by_one = |pieces: &[&str]| {
        pieces
            .iter()
            // SAFETY: as this function's caller promises.
            .map(|piece| unsafe { alloc_slice_cstring(source, piece.as_bytes()) } as i64)
            .collect::<Vec<i64>>()
    };
    // SAFETY: this `unsafe fn`'s caller passes `source` null or live, which the probes accept.
    let ascii = unsafe { typed_str_is_ascii(source) };
    // SAFETY: as above.
    let utf8 = ascii || unsafe { typed_str_known_utf8(source) };
    if pieces.len() < 2
        || !utf8
        || crate::c_abi::rc::region_is_active()
        || (!ascii
            && !pieces
                .iter()
                .all(|piece| utf8_slice_is_whole(piece.as_bytes())))
    {
        return one_by_one(pieces);
    }
    let total = SLAB_HEADER_BYTES
        + pieces
            .iter()
            .map(|piece| slab_piece_bytes(piece.len()))
            .sum::<usize>();
    if total > u32::MAX as usize {
        return one_by_one(pieces);
    }
    let layout = Layout::from_size_align(total, 8).expect("slab layout is valid");
    let base = string_body_alloc(layout);
    if base.is_null() {
        crate::c_abi::panic::out_of_memory(layout.size());
    }
    crate::c_abi::ledger::benchmark_allocation(total);
    let mut out = Vec::with_capacity(pieces.len());
    // SAFETY: `base` holds `total` writable bytes: the header, then each piece's
    // `slab_piece_bytes`, written in turn.
    unsafe {
        base.cast::<SlabHeader>().write(SlabHeader {
            live: AtomicU32::new(u32::try_from(pieces.len()).unwrap_or(u32::MAX)),
            total,
        });
        let mut at = SLAB_HEADER_BYTES;
        for piece in pieces {
            let len = piece.len();
            let content = base.add(at + STRING_BODY_OFFSET);
            base.add(at).cast::<StringOwner>().write(StringOwner {
                abi_version: STRING_OWNER_VERSION,
                kind: STRING_OWNER_KIND,
                destructor: STRING_DTOR_SLAB,
                check: owner_check(content.cast::<c_char>()),
            });
            let hdr = base.add(at + STRING_OWNER_BYTES);
            std::ptr::copy_nonoverlapping(1u32.to_le_bytes().as_ptr(), hdr, 4);
            std::ptr::copy_nonoverlapping((len as u32).to_le_bytes().as_ptr(), hdr.add(4), 4);
            std::ptr::copy_nonoverlapping((len as u32).to_le_bytes().as_ptr(), hdr.add(8), 4);
            *hdr.add(12) = STR_BUILDER_TAG;
            copy_builder_part(piece.as_ptr(), content, len);
            *content.add(len) = 0;
            if ascii {
                content
                    .add(len + 1)
                    .cast::<u32>()
                    .write_unaligned(STR_INDEX_ASCII);
            } else {
                index_utf8_content(content.cast::<c_char>(), len, len);
            }
            // `at` fits in a `u32`: the whole slab does, checked above.
            content
                .add(len + 1 + str_index_bytes(len))
                .cast::<u32>()
                .write_unaligned(at as u32);
            register_heap_string_body(content.cast::<c_char>());
            crate::c_abi::ledger::str_inc();
            out.push(content as i64);
            at += slab_piece_bytes(len);
        }
    }
    out
}

/// Gives back one piece of a slab, freeing the slab with its last piece.
///
/// # Safety
///
/// `body` is a slab piece of capacity `cap` whose last strong reference this is.
unsafe fn release_slab_piece(body: *mut c_char, cap: usize) {
    // SAFETY: the piece's back-distance follows its index footer, inside the slab.
    unsafe {
        let back = body
            .cast::<u8>()
            .add(cap + 1 + str_index_bytes(cap))
            .cast::<u32>()
            .read_unaligned() as usize;
        let slab = body.cast::<u8>().sub(STRING_BODY_OFFSET + back);
        let header = &*slab.cast::<SlabHeader>();
        if header.live.fetch_sub(1, Ordering::AcqRel) == 1 {
            // The slab was allocated with this layout, its total capped at `u32::MAX`.
            let layout = Layout::from_size_align_unchecked(header.total, 8);
            string_body_free(slab, layout);
        }
    }
}

/// Whether a run of bytes cut out of UTF-8 text is itself UTF-8: it starts
/// on a character and its last character is complete. Everything between
/// was already UTF-8, so the two ends are all the cut can have broken.
fn utf8_slice_is_whole(bytes: &[u8]) -> bool {
    let Some(&first) = bytes.first() else {
        return true;
    };
    if first & 0xC0 == 0x80 {
        return false;
    }
    let tail = bytes.len().saturating_sub(4);
    let Some(lead) = (tail..bytes.len())
        .rev()
        .find(|&at| bytes[at] & 0xC0 != 0x80)
    else {
        return false;
    };
    lead + utf8_encoded_len(bytes[lead]) == bytes.len()
}

/// [`alloc_growable_with_fill`], told what is known about the filled content.
fn alloc_growable_filled<F>(
    content_len: usize,
    cap: usize,
    force_heap: bool,
    known: KnownText,
    fill: F,
) -> *mut c_char
where
    F: FnOnce(*mut u8),
{
    debug_assert!(
        cap >= content_len,
        "alloc_growable_with_fill: cap < content length"
    );
    // The builder header stores length and capacity as `u32` (offsets
    // `ptr[-5]` / `ptr[-9]`). A value past `u32::MAX` cannot be represented,
    // so refuse it here rather than truncate and later index the buffer with a
    // wrapped length. A single string this large is not a real workload; treat
    // it like the allocation failure it effectively is (aborting, matching the
    // OOM discipline of the `Box::new_uninit_slice` path below) instead of
    // corrupting the heap. This is on the string-append hot path, so the check
    // is two comparisons and no allocation.
    if cap > u32::MAX as usize || content_len > u32::MAX as usize {
        eprintln!(
            "gossamer: string length {content_len} exceeds the 4 GiB builder-header limit; aborting"
        );
        std::process::abort();
    }
    // owner(16) + rc(4) + cap(4) + len(4) + tag(1) + content(cap) + NUL(1).
    // Refcount at the FRONT keeps cap(-9)/len(-5)/tag(-1) offsets unchanged.
    let total = STRING_BODY_OFFSET + cap + 1 + str_index_bytes(cap);
    crate::c_abi::ledger::benchmark_allocation(total);
    // Inside an arena region, allocate fresh builders from the region. A copy
    // whose source is already region-backed must be promoted to the heap so a
    // recycled slab cannot place the destination over its own source bytes.
    let region_base = if force_heap {
        std::ptr::null_mut()
    } else {
        crate::c_abi::rc::region_alloc_bytes(total)
    };
    // A promotion is a heap allocation the open region still owns: the slab
    // sweep at pop cannot reclaim it, so the region records it and frees it
    // there instead.
    let promoted = force_heap && crate::c_abi::rc::region_is_active();
    let (base, tag, zero_tail) = if region_base.is_null() {
        let layout = Layout::from_size_align(total, 8).expect("string layout is valid");
        // `layout` has non-zero size and a power-of-two alignment. The
        // matching `dealloc` below reconstructs the exact same layout.
        let base = string_body_alloc(layout);
        if base.is_null() {
            crate::c_abi::panic::out_of_memory(layout.size());
        }
        (base, STR_BUILDER_TAG, true)
    } else {
        (region_base, STR_REGION_TAG, false)
    };
    // SAFETY: `base` points to `total` writable bytes. Header fields and the
    // trailing zero region are initialised here; `fill` initialises the content
    // prefix promised by its caller.
    unsafe {
        let content = base.add(STRING_BODY_OFFSET);
        fill(content);
        init_string_body(base, content_len, cap, tag, promoted, zero_tail, known)
    }
}

/// Writes the header, terminator, and character index of a string body whose
/// allocation starts at `base` and whose `content_len` bytes of content are
/// already in place, and registers it; answers the body.
///
/// # Safety
///
/// `base` addresses `STRING_BODY_OFFSET + cap + 1 + str_index_bytes(cap)`
/// writable bytes allocated as `tag` and `promoted` say, holding `content_len
/// <= cap` content bytes from `STRING_BODY_OFFSET` on.
#[inline]
unsafe fn init_string_body(
    base: *mut u8,
    content_len: usize,
    cap: usize,
    tag: u8,
    promoted: bool,
    zero_tail: bool,
    known: KnownText,
) -> *mut c_char {
    // SAFETY: the caller's contract.
    unsafe {
        let content = base.add(STRING_BODY_OFFSET);
        let owner = base.cast::<StringOwner>();
        owner.write(StringOwner {
            abi_version: STRING_OWNER_VERSION,
            kind: STRING_OWNER_KIND,
            destructor: if tag == STR_REGION_TAG {
                STRING_DTOR_REGION
            } else if promoted {
                STRING_DTOR_REGION_HEAP
            } else {
                STRING_DTOR_HEAP
            },
            check: owner_check(content.cast::<c_char>()),
        });
        let hdr = base.add(STRING_OWNER_BYTES);
        std::ptr::copy_nonoverlapping(1u32.to_le_bytes().as_ptr(), hdr, 4);
        std::ptr::copy_nonoverlapping((cap as u32).to_le_bytes().as_ptr(), hdr.add(4), 4);
        std::ptr::copy_nonoverlapping((content_len as u32).to_le_bytes().as_ptr(), hdr.add(8), 4);
        *hdr.add(12) = tag;
        if zero_tail {
            // Region allocations arrive zeroed. A heap allocation needs only
            // its terminator: the header's length is what says how much of
            // the content is text, the index footer is written in full below,
            // and spare capacity is written by the append that claims it. A
            // builder reserved for a large document would otherwise be
            // cleared once at its full size and again as it fills.
            *content.add(content_len) = 0;
        }
        // Empty content is ASCII, which is the index a reserved builder starts
        // from before its first append.
        match known {
            KnownText::Ascii => content
                .add(cap + 1)
                .cast::<u32>()
                .write_unaligned(STR_INDEX_ASCII),
            // Empty content is ASCII, and `index_utf8_content` says so.
            KnownText::Utf8 => index_utf8_content(content.cast::<c_char>(), content_len, cap),
            KnownText::Unchecked if content_len == 0 => content
                .add(cap + 1)
                .cast::<u32>()
                .write_unaligned(STR_INDEX_ASCII),
            KnownText::Unchecked => {
                rebuild_str_index(content.cast::<c_char>(), content_len, cap);
            }
        }
        if tag != STR_REGION_TAG {
            register_heap_string_body(content.cast::<c_char>());
            crate::c_abi::ledger::str_inc();
            if promoted {
                crate::c_abi::rc::region_track_promoted(content.cast::<c_char>());
            }
        }
        content.cast::<c_char>()
    }
}

/// Frees a promoted heap string at the pop of the region that owns it.
///
/// Retain and release never reach a promoted string, so its reference count is
/// not consulted here: the region is its one owner, and pop is its one free.
///
///
/// # Safety
///
/// `body` was recorded by `region_track_promoted` while this region was
/// open, and is freed exactly once, here.
pub(crate) unsafe fn free_promoted_string(body: *mut c_char) {
    if body.is_null() {
        return;
    }
    // SAFETY: this `unsafe fn`'s caller passes `body` a promoted string, whose legacy header
    // precedes it.
    let hdr = unsafe { body.cast::<u8>().sub(STRING_LEGACY_HEADER_BYTES) };
    // SAFETY: `hdr` addresses the 13-byte legacy header.
    let cap = u32::from_le_bytes(unsafe { [*hdr.add(4), *hdr.add(5), *hdr.add(6), *hdr.add(7)] })
        as usize;
    let total = STRING_BODY_OFFSET + cap + 1 + str_index_bytes(cap);
    let layout = Layout::from_size_align(total, 8).expect("string layout is valid");
    unregister_heap_string_body(body);
    // SAFETY: the allocation base is `STRING_BODY_OFFSET` below the body, and
    // `layout` reconstructs the one `alloc_growable_with_fill` used.
    unsafe { string_body_free(body.cast::<u8>().sub(STRING_BODY_OFFSET), layout) };
    crate::c_abi::ledger::str_dec();
}

/// Reclaims a live heap c-string previously returned by [`alloc_cstring`].
/// The cleanup pass emits a call to this helper at every
/// body return for a non-escaping String produced by a known
/// String allocator (e.g. `gos_rt_stream_read_to_string`); the
/// escape analyser's non-capturing-callee whitelist ensures only
/// owning bindings reach this path so the drop never observes an
/// aliased pointer.
///
///
/// # Safety
///
/// Caller guarantees that `s` remains a valid C string for this call
/// and that it owns one live runtime reference. Foreign, static, and
/// region-backed strings are ignored without probing a private prefix. As with
/// every raw-pointer ABI, a stale pointer whose address has been reused cannot
/// be distinguished without a generation-bearing carrier type.
// Nothing on any path here panics, so it needs no unwind guard.
#[allow(
    clippy::inline_always,
    reason = "the release every string drop calls: out of line, a release that only lowers a count would pay the frame the free path needs"
)]
#[inline(always)]
unsafe fn str_free_impl(s: *mut c_char, typed: bool) {
    // Region storage is reclaimed by its region's pop, which may already
    // have run: the address alone decides, before any header is read.
    if s.is_null() || crate::c_abi::rc::in_region_arena(s.cast()) {
        return;
    }
    let is_managed = if typed {
        // SAFETY: this `unsafe fn`'s caller passes `s` live; non-null, checked above.
        unsafe { typed_managed_string_owner(s) }.is_some()
    } else {
        is_managed_string(s)
    };
    if !is_managed {
        return;
    }
    crate::c_abi::ledger::benchmark_arc_release();
    // Refcounted carrier: [owner][rc:u32][cap:u32][len:u32][tag][content][NUL].
    // Carrier validation above establishes that the legacy suffix belongs
    // to a live runtime allocation.
    // SAFETY: the carrier check above found a live runtime string, whose 13-byte header
    // precedes the body.
    let hdr = unsafe { s.cast::<u8>().sub(13) };
    // SAFETY: `hdr` addresses the header's count word.
    let rc = unsafe { str_count(hdr) };
    if rc & STR_SHARED != 0 {
        if rc & !STR_SHARED >= STR_PINNED_MIN {
            return;
        }
        // SAFETY: `hdr` is the allocation-aligned count word, only ever accessed atomically
        // once shared.
        let cell = unsafe { AtomicU32::from_ptr(hdr.cast::<u32>()) };
        let prev = cell.fetch_sub(1, Ordering::Release);
        if prev & !STR_SHARED != 1 {
            return;
        }
        // An acquire load of the count pairs with every other release's
        // `Release` decrement, as `fence(Acquire)` would, in a form race
        // detectors follow.
        cell.load(Ordering::Acquire);
    } else if rc > 1 {
        // SAFETY: the string is thread-local, so no other thread writes its count.
        unsafe {
            std::ptr::copy_nonoverlapping((rc - 1).to_le_bytes().as_ptr(), hdr, 4);
        }
        return;
    }
    // SAFETY: the carrier check above found a live runtime string, and the count logic
    // above gave up its last strong reference.
    unsafe { free_string_body(s) };
}

/// Frees a managed string whose last strong reference was just given up.
///
/// # Safety
///
/// `s` is a live heap or slab string body with no other strong reference.
#[inline(never)]
unsafe fn free_string_body(s: *mut c_char) {
    // SAFETY: the caller passes a live runtime string, whose 13-byte header precedes the body.
    let hdr = unsafe { s.cast::<u8>().sub(13) };
    let cap =
        // SAFETY: `hdr` addresses the header's capacity bytes.
        u32::from_le_bytes(unsafe { [*hdr.add(4), *hdr.add(5), *hdr.add(6), *hdr.add(7)] })
            as usize;
    unregister_heap_string_body(s);
    // SAFETY: a live runtime string's owner sits `STRING_BODY_OFFSET` below the body.
    let owner = unsafe { &*s.cast::<u8>().sub(STRING_BODY_OFFSET).cast::<StringOwner>() };
    if owner.destructor == STRING_DTOR_SLAB {
        // SAFETY: a slab piece of capacity `cap`, and this is its last strong reference.
        unsafe { release_slab_piece(s, cap) };
    } else {
        let total = STRING_BODY_OFFSET + cap + 1 + str_index_bytes(cap);
        // SAFETY: 8 is a power of two, and a `u32` capacity plus the fixed header and index
        // words is far below `isize::MAX`. Builder allocation used this exact layout, and this is
        // the last strong reference. The carrier owns the allocation base; `hdr` is only its
        // legacy suffix.
        unsafe {
            let layout = Layout::from_size_align_unchecked(total, 8);
            string_body_free(s.cast::<u8>().sub(STRING_BODY_OFFSET), layout);
        }
    }
    crate::c_abi::ledger::str_dec();
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_free(s: *mut c_char) {
    // SAFETY: `s` is this shim's string argument, null or a share it gives back (C-ABI contract).
    unsafe { str_free_impl(s, false) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_free_typed(s: *mut c_char) {
    // SAFETY: `s` is this shim's string argument, null or a share it gives back (C-ABI contract).
    unsafe { str_free_impl(s, true) };
}

/// Gives up the one reference a consuming call was handed.
///
/// A container that copies a string key out of its argument owns exactly one
/// reference to it: a caller passing a temporary hands over the only one it
/// had, and a caller passing `k.clone()` retains one at the call site for
/// this. Either way the reference to drop is one, so this is a plain
/// release: the count carries the rest, and any other live holder keeps the
/// value alive.
unsafe fn consume_moved_string_impl(s: *mut c_char, typed: bool) {
    // SAFETY: this `unsafe fn`'s caller passes `s` null or a share it gives back.
    unsafe { str_free_impl(s, typed) };
}

pub(crate) unsafe fn consume_moved_string(s: *mut c_char) {
    // SAFETY: this `unsafe fn`'s caller passes `s` null or a moved share it gives back.
    unsafe { consume_moved_string_impl(s, false) };
}

pub(crate) unsafe fn consume_moved_string_typed(s: *mut c_char) {
    // SAFETY: this `unsafe fn`'s caller passes `s` null or a moved share it gives back.
    unsafe { consume_moved_string_impl(s, true) };
}

/// True when `s` is a string value inside a compiler-typed Gossamer object.
///
///
/// # Safety
///
/// Unlike public raw C-string entry points, this internal RC dispatch
/// helper may only receive a pointer whose surrounding typed metadata already
/// establishes it as a valid Gossamer value. Static and region strings have no
/// registry entry, so their compiler-owned tag is read here to route cleanup
/// away from the RC header path. Do not use this to validate a foreign pointer.
#[inline]
pub unsafe fn is_gos_string(s: *const c_char) -> bool {
    // SAFETY: this `unsafe fn`'s caller passes `s` live or null, which `typed_str_owner` accepts.
    unsafe { typed_str_owner(s).is_some() }
}

/// The count word of a managed string's header at `hdr`.
///
/// # Safety
///
/// `hdr` is the 4-aligned start of a live managed string's header.
unsafe fn str_count(hdr: *const u8) -> u32 {
    // Another thread may update the word of a shared string at the same time,
    // so it is read atomically; a relaxed load is a plain load on every target.
    // SAFETY: the caller passes the aligned count word of a live string.
    unsafe { AtomicU32::from_ptr(hdr.cast_mut().cast::<u32>()) }.load(Ordering::Relaxed)
}

unsafe fn str_retain_impl(s: *const c_char, typed: bool) {
    let is_managed = if typed {
        // SAFETY: this `unsafe fn`'s caller passes `s` live or null, which
        // `typed_managed_string_owner` accepts.
        unsafe { typed_managed_string_owner(s) }.is_some()
    } else {
        is_managed_string(s)
    };
    if !is_managed {
        return;
    }
    crate::c_abi::ledger::benchmark_arc_retain();
    // SAFETY: `s` is a managed string (checked above), whose 13-byte header precedes the body.
    let hdr = unsafe { s.cast::<u8>().sub(13) };
    // SAFETY: `hdr` addresses the header's count word.
    let rc = unsafe { str_count(hdr) };
    if rc & STR_SHARED != 0 {
        if rc & !STR_SHARED >= STR_PINNED_MIN {
            return;
        }
        // Goroutine-shared: atomic increment of the low-31-bit count. `hdr` is
        // the allocation base (allocator-aligned >= 4), so the cast is sound;
        // the count cannot reach the shared bit, so `fetch_add` preserves it.
        // SAFETY: `hdr` is the allocation-aligned count word, only ever accessed atomically once
        // shared.
        let cell = unsafe { AtomicU32::from_ptr(hdr.cast_mut().cast::<u32>()) };
        cell.fetch_add(1, Ordering::Relaxed);
        return;
    }
    // SAFETY: the string is thread-local, so no other thread writes its count.
    unsafe {
        std::ptr::copy_nonoverlapping(
            rc.saturating_add(1).to_le_bytes().as_ptr(),
            hdr.cast_mut(),
            4,
        );
    }
}

/// Increment a heap (`STR_BUILDER_TAG`) string's refcount; no-op otherwise.
pub(crate) unsafe fn gos_rt_str_retain(s: *const c_char) {
    // SAFETY: this `unsafe fn`'s caller passes `s` null or live, which the retain accepts.
    unsafe { str_retain_impl(s, false) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_retain_typed(s: *const c_char) {
    // SAFETY: `s` is this shim's string argument, null or live (C-ABI contract).
    unsafe { str_retain_impl(s, true) };
}

/// `s.clone()` for a `String`: a second share of the same text.
///
/// A `String` is immutable in place - an append that has to grow builds a
/// new one - so a clone does not have to copy the bytes to behave like a
/// separate value. What it does have to do is take a share of its own:
/// answering the argument unchanged, as this once did by lowering to
/// nothing at all, hands a consuming callee the caller's only share, and
/// the caller's binding is freed while it is still holding it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_clone(s: *const c_char) -> *const c_char {
    ffi_entry!({
        // SAFETY: `s` is this shim's string argument, null or live (C-ABI contract).
        unsafe { str_retain_impl(s, true) };
        s
    })
}

/// Marks a `STR_BUILDER` string as goroutine-shared so subsequent
/// retain/release use atomic counting. No-op for other string kinds (static /
/// region / fixed `STR_ALLOC` strings carry no refcount). Called from
/// `gos_rt_rc_mark_shared` when a string escapes to another goroutine.
///
/// Every caller holds a typed string body, a runtime string or a literal and
/// never a foreign pointer, so its kind is read from its own header rather
/// than looked up in the allocator's region map.
///
/// # Safety
///
/// `s` is null or a live string body.
pub(crate) unsafe fn gos_rt_str_mark_shared(s: *const c_char) {
    // SAFETY: `s` is null or a live string body (this `unsafe fn`'s contract).
    unsafe { settle_before_sharing(s) };
    // SAFETY: `s` is null or a live string body (this `unsafe fn`'s contract).
    let managed = unsafe { typed_managed_string_owner(s) }.is_some()
        // SAFETY: a managed string's tag byte precedes its body.
        && unsafe { *s.cast::<u8>().sub(1) == STR_BUILDER_TAG };
    if managed {
        // SAFETY: `s` is a managed string (checked above).
        unsafe { mark_managed_string_shared(s) };
    }
}

/// A string holding `bytes` that holds `shares` references, counted without
/// atomics. The count is set before any other holder can see the string.
// Only the HTTP client, which wasm builds leave out, keeps such a string.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn alloc_counted_cstring(bytes: &[u8], shares: u32) -> *mut c_char {
    let s = alloc_cstring(bytes);
    // SAFETY: `s` is null or the live string just allocated.
    let managed = unsafe { typed_managed_string_owner(s) }.is_some()
        // SAFETY: a managed string's tag byte precedes its body.
        && unsafe { *s.cast::<u8>().sub(1) == STR_BUILDER_TAG };
    if managed {
        // SAFETY: a managed string's 13-byte header precedes its body and starts with its count
        // word, which no other holder can reach yet.
        unsafe {
            s.cast::<u8>()
                .sub(13)
                .cast::<u32>()
                .write(shares.clamp(1, STR_PINNED_MIN - 1));
        }
    } else {
        for _ in 1..shares {
            // SAFETY: `s` is null or the live string just allocated.
            unsafe { gos_rt_str_retain_typed(s) };
        }
    }
    s
}

/// Sets the shared bit of the managed string `s`. A string already shared is
/// only read: it is sent again and again, and other threads update its count.
///
/// # Safety
///
/// `s` is a live managed string.
unsafe fn mark_managed_string_shared(s: *const c_char) {
    // SAFETY: `s` is a managed string, whose 13-byte header precedes the body.
    let hdr = unsafe { s.cast::<u8>().sub(13) };
    // SAFETY: `hdr` is the allocation-aligned count word, accessed atomically from here on.
    let cell = unsafe { AtomicU32::from_ptr(hdr.cast_mut().cast::<u32>()) };
    // Only the owning thread reaches a string that is not shared yet, so its
    // count is read and the bit set with no other writer in between.
    let count = cell.load(Ordering::Relaxed);
    if count & STR_SHARED == 0 {
        cell.store(count | STR_SHARED, Ordering::Relaxed);
    }
}

/// The size of a string's allocation, or 0 if it has none.
///
/// # Safety
///
/// `s` is a live string.
pub(crate) unsafe fn held_bytes(s: *const c_char) -> usize {
    if !is_managed_string(s) {
        return 0;
    }
    // SAFETY: `s` is a managed string (checked above), whose capacity is the second word of the
    // 13-byte header before the body.
    let capacity = unsafe { s.cast::<u8>().sub(9).cast::<[u8; 4]>().read() };
    STRING_BODY_OFFSET + u32::from_le_bytes(capacity) as usize
}

/// Pins a managed string, so its count no longer changes. Does nothing for
/// strings without a count.
///
/// # Safety
///
/// `s` is a live string.
pub(crate) unsafe fn str_pin(s: *const c_char) {
    // SAFETY: `s` is null or a live string body (this `unsafe fn`'s contract).
    unsafe { settle_before_sharing(s) };
    if !is_managed_string(s) {
        return;
    }
    // SAFETY: `s` is a managed string (checked above), whose 13-byte header precedes the body
    // and starts with its count word, accessed atomically from here on.
    let cell = unsafe { AtomicU32::from_ptr(s.cast::<u8>().sub(13).cast_mut().cast::<u32>()) };
    cell.store(STR_SHARED | STR_PINNED, Ordering::Release);
}

/// The count word of the managed string `s`.
#[cfg(test)]
pub(crate) unsafe fn str_count_word(s: *const c_char) -> u32 {
    // SAFETY: the caller passes a live managed string.
    unsafe { str_count(s.cast::<u8>().sub(13)) }
}

/// Allocate an owned, NUL-terminated heap string holding `s`'s bytes (the
/// growable runtime-string allocator shape).
/// Re-allocates `c` as a tagged Gossamer string for tests.
///
/// Same contract as [`test_gos_str`]: a `CString` built by a test has no
/// length header, so a shim probing for one would read before it.
#[cfg(test)]
pub(crate) fn test_gos_ptr(c: &std::ffi::CStr) -> *const c_char {
    alloc_cstring(c.to_bytes()).cast_const()
}

/// Allocates a tagged Gossamer string for tests.
///
/// The C ABI receives a pointer whose length header sits before it, so a bare
/// `c"..."` literal has no header and probing for one reads outside the
/// literal. Tests that feed a `gos_rt_*` string parameter build their input
/// here instead.
#[cfg(test)]
pub(crate) fn test_gos_str(text: &str) -> *const c_char {
    alloc_cstring(text.as_bytes()).cast_const()
}

pub fn alloc_cstring(s: &[u8]) -> *mut c_char {
    if s.is_empty() {
        return empty_string();
    }
    if s.len() <= SHORT_TEXT_BYTES
        && !crate::c_abi::ledger::instrumentation_armed()
        && !crate::c_abi::rc::region_is_active()
    {
        return alloc_short_text(s);
    }
    alloc_cstring_from_slices(&[s])
}

/// The longest text [`alloc_short_text`] takes.
const SHORT_TEXT_BYTES: usize = 64;

/// A string of its own holding `text`, which is not empty and at most
/// [`SHORT_TEXT_BYTES`] long, while no region is open: what the general
/// allocation leaves of such a string, with nothing else to decide.
fn alloc_short_text(text: &[u8]) -> *mut c_char {
    let len = text.len();
    // SAFETY: the new body has room for the `len` bytes of `text`, which the
    // copy fills before anything reads them.
    unsafe {
        let content = alloc_short_body(len);
        copy_small_bytes(text.as_ptr(), content, len);
        finish_short_body(content, len, is_ascii_text(text))
    }
}

/// A string holding the `len` low bytes of `hi:lo`, at most 32, whose other
/// bytes are zero.
///
/// The stores have the widths and places [`copy_small_bytes`] would use, so a
/// later read of the string finds each of its words in one store.
pub(crate) fn alloc_word_text(lo: u128, hi: u128, len: usize) -> *mut c_char {
    debug_assert!(len <= 32);
    if len == 0 {
        return empty_string();
    }
    if crate::c_abi::ledger::instrumentation_armed() || crate::c_abi::rc::region_is_active() {
        let mut bytes = [0u8; 32];
        bytes[..16].copy_from_slice(&lo.to_le_bytes());
        bytes[16..].copy_from_slice(&hi.to_le_bytes());
        return alloc_cstring_from_slices(&[&bytes[..len]]);
    }
    let ascii = (lo | hi) & u128::from_ne_bytes([0x80; 16]) == 0;
    // SAFETY: the new body has room for `len` bytes, and each store below
    // covers bytes inside `0..len`, together all of them.
    unsafe {
        let content = alloc_short_body(len);
        let store = |at: usize, word: u64| {
            content.add(at).cast::<u64>().write_unaligned(word.to_le());
        };
        if len >= 16 {
            // The last sixteen bytes, which start inside `lo` unless all
            // thirty-two are used.
            let from = 8 * (len as u32 - 16);
            let last = lo.checked_shr(from).unwrap_or(0) | hi.checked_shl(128 - from).unwrap_or(0);
            store(0, lo as u64);
            store(8, (lo >> 64) as u64);
            store(len - 16, last as u64);
            store(len - 8, (last >> 64) as u64);
        } else if len >= 8 {
            store(0, lo as u64);
            store(len - 8, (lo >> (8 * (len - 8))) as u64);
        } else if len >= 4 {
            let last = (lo >> (8 * (len - 4))) as u32;
            content.cast::<u32>().write_unaligned((lo as u32).to_le());
            content
                .add(len - 4)
                .cast::<u32>()
                .write_unaligned(last.to_le());
        } else {
            for at in 0..len {
                *content.add(at) = (lo >> (8 * at)) as u8;
            }
        }
        finish_short_body(content, len, ascii)
    }
}

/// The content of a new string body for `len` bytes, one to
/// [`SHORT_TEXT_BYTES`], with its header written and its content not.
///
/// # Safety
///
/// The caller fills the content and passes it to [`finish_short_body`].
#[inline]
unsafe fn alloc_short_body(len: usize) -> *mut u8 {
    debug_assert!((1..=SHORT_TEXT_BYTES).contains(&len));
    let total = prefixed_block_len(len);
    // SAFETY: 8 is a power of two, and `total` is a small non-zero size.
    let base = string_body_alloc(unsafe { Layout::from_size_align_unchecked(total, 8) });
    if base.is_null() {
        crate::c_abi::panic::out_of_memory(total);
    }
    // SAFETY: `base` addresses `total` fresh bytes: the header, `len` bytes of
    // content, the terminator, and the index footer.
    unsafe {
        let content = base.add(STRING_BODY_OFFSET);
        base.cast::<StringOwner>().write(StringOwner {
            abi_version: STRING_OWNER_VERSION,
            kind: STRING_OWNER_KIND,
            destructor: STRING_DTOR_HEAP,
            check: owner_check(content.cast::<c_char>()),
        });
        let header = base.add(STRING_OWNER_BYTES);
        header.cast::<u32>().write_unaligned(1u32.to_le());
        header
            .add(4)
            .cast::<u32>()
            .write_unaligned((len as u32).to_le());
        header
            .add(8)
            .cast::<u32>()
            .write_unaligned((len as u32).to_le());
        *header.add(12) = STR_BUILDER_TAG;
        content
    }
}

/// Ends the string whose `len` bytes of content are written at `content`.
///
/// # Safety
///
/// `content` is from [`alloc_short_body`] for the same `len`, and filled.
#[inline]
unsafe fn finish_short_body(content: *mut u8, len: usize, ascii: bool) -> *mut c_char {
    // SAFETY: the block holds the terminator and the index footer past `len`.
    unsafe {
        *content.add(len) = 0;
        let body = content.cast::<c_char>();
        if ascii {
            let footer = content.add(len + 1).cast::<u32>();
            footer.write_unaligned(STR_INDEX_ASCII);
        } else {
            rebuild_str_index(body, len, len);
        }
        register_heap_string_body(body);
        body
    }
}

/// Allocates one c-string holding the byte-wise concatenation of
/// `parts`, with a single allocator round trip. Used by
/// `gos_rt_str_concat` (which previously allocated a transient
/// `Vec<u8>` and then re-allocated through `alloc_cstring`,
/// paying two malloc/free pairs per `+`).
///
/// Layout: one allocator-tag byte, then the joined content bytes,
/// then NUL. The returned pointer is 1 byte into the allocation
/// (the content head) so `CStr::from_ptr` and `strlen` see a
/// normal c-string. Runtime ownership is recorded when the allocation is
/// created, so release never needs to inspect memory before an arbitrary raw
/// pointer.
pub fn alloc_cstring_from_slices(parts: &[&[u8]]) -> *mut c_char {
    // Use the length-carrying builder layout (cap = content length) so the
    // result has its byte length stored at `ptr[-5]` for O(1)
    // `gos_rt_str_len` / `gos_rt_str_slice`. A later in-place `+=` finds no
    // spare capacity and reallocates with doubling - correctness and the
    // amortised growth analysis are unchanged. `gos_rt_str_free` and the
    // concat fast path already handle `STR_BUILDER_TAG`.
    let total: usize = parts.iter().map(|p| p.len()).sum();
    alloc_growable(parts, total)
}

/// Allocate one runtime string and fill it with ASCII-uppercase bytes from
/// `src`. The caller has already proven `src.is_ascii()`, so Unicode
/// expansion never applies and the output length equals the input length.
fn alloc_ascii_upper_cstring(src: &[u8]) -> *mut c_char {
    let len = src.len();
    let force_heap = crate::c_abi::rc::in_region_arena(src.as_ptr());
    alloc_growable_with_fill(len, len, force_heap, |out| {
        for (i, &b) in src.iter().enumerate() {
            let upper = if b.is_ascii_lowercase() {
                b - (b'a' - b'A')
            } else {
                b
            };
            // SAFETY: `alloc_growable_with_fill` passes `len` writable content
            // bytes and this loop writes each byte exactly once.
            unsafe {
                *out.add(i) = upper;
            }
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_len(s: *const c_char) -> i64 {
    // SAFETY: `s` is this shim's string argument, null or live (C-ABI contract).
    ffi_entry!({ unsafe { typed_str_char_len(s) as i64 } })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_byte_len(s: *const c_char) -> i64 {
    // SAFETY: `s` is this shim's string argument, null or live (C-ABI contract).
    ffi_entry!({ unsafe { typed_str_len(s) as i64 } })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_is_empty(s: *const c_char) -> bool {
    // SAFETY: `s` is this shim's string argument, null or live (C-ABI contract).
    ffi_entry!({ unsafe { gos_rt_str_len(s) == 0 } })
}

/// The capacity and length of `s` when it is a heap builder this reference
/// holds alone, so its bytes may be rewritten in place.
///
///
/// # Safety
///
/// `s` is null or a Gossamer string body.
pub(crate) unsafe fn unique_builder_cap_len(s: *const c_char) -> Option<(usize, usize)> {
    // SAFETY: this `unsafe fn`'s caller passes `s` null or live, which the probe accepts.
    if !unsafe { is_typed_builder(s) } {
        return None;
    }
    // SAFETY: `s` is a typed builder (checked above), so its 13-byte header of count, capacity,
    // length, and tag precedes the body.
    let hdr = unsafe { s.cast::<u8>().sub(13) };
    // SAFETY: `hdr` addresses the header's count word.
    let rc = unsafe { str_count(hdr) };
    if rc != 1 {
        return None;
    }
    // SAFETY: `hdr` addresses the header's capacity bytes.
    let cap = u32::from_le_bytes(unsafe { [*hdr.add(4), *hdr.add(5), *hdr.add(6), *hdr.add(7)] });
    // SAFETY: `hdr` addresses the header's length bytes.
    let len = u32::from_le_bytes(unsafe { [*hdr.add(8), *hdr.add(9), *hdr.add(10), *hdr.add(11)] });
    Some((cap as usize, len as usize))
}

/// Sets the length of the unique builder `s` to `len`, which must not exceed
/// its current length and must fall on a character boundary.
///
///
/// # Safety
///
/// `unique_builder_cap_len(s)` answered `Some((cap, _))`.
unsafe fn shorten_unique_builder(s: *mut c_char, len: usize, cap: usize) {
    // SAFETY: this `unsafe fn`'s caller passes `s` a uniquely held builder of capacity `cap` and
    // `len <= cap`.
    unsafe {
        *s.cast::<u8>().add(len) = 0;
        let hdr = s.cast::<u8>().sub(13);
        std::ptr::copy_nonoverlapping((len as u32).to_le_bytes().as_ptr(), hdr.add(8), 4);
        let footer = s.cast::<u8>().add(cap + 1).cast::<u32>();
        // A prefix of ASCII content is ASCII; anything else is re-indexed.
        if len == 0 || footer.read_unaligned() == STR_INDEX_ASCII {
            footer.write_unaligned(STR_INDEX_ASCII);
        } else {
            rebuild_str_index(s, len, cap);
        }
    }
}

/// Appends ASCII `parts` to `acc` in place when `acc` is a builder this
/// reference holds alone, its content is ASCII, and it has room: the copy and
/// the new length, with the character index left saying every byte is one
/// character. Answers whether it appended; `acc` is untouched otherwise.
///
///
/// # Safety
///
/// `acc` is null or a Gossamer string body, and every part is ASCII.
#[inline]
unsafe fn append_ascii_in_place(acc: *const c_char, parts: &[&[u8]]) -> bool {
    // SAFETY: this `unsafe fn`'s caller passes `acc` null or live, which the probe accepts.
    let Some((cap, len)) = (unsafe { unique_builder_cap_len(acc) }) else {
        return false;
    };
    let added: usize = parts.iter().map(|p| p.len()).sum();
    if len + added > cap {
        return false;
    }
    // SAFETY: `acc` is a uniquely held builder with room for `added` more bytes (checked above).
    unsafe {
        let footer = acc.cast::<u8>().add(cap + 1).cast::<u32>();
        if footer.read_unaligned() != STR_INDEX_ASCII {
            return false;
        }
        let dst = acc.cast_mut().cast::<u8>().add(len);
        let mut at = 0;
        for part in parts {
            copy_small_bytes(part.as_ptr(), dst.add(at), part.len());
            at += part.len();
        }
        *dst.add(added) = 0;
        let hdr = acc.cast_mut().cast::<u8>().sub(13);
        std::ptr::copy_nonoverlapping(((len + added) as u32).to_le_bytes().as_ptr(), hdr.add(8), 4);
    }
    true
}

/// The window `buf[start..end]` of a buffer whose slots are bytes, or `None`
/// for a wide buffer or a window that does not lie within it.
///
///
/// # Safety
///
/// `buf` is null or a live `GosVec` whose storage outlives the slice.
#[inline]
pub(crate) unsafe fn packed_byte_window<'a>(
    buf: *const crate::c_abi::vec::GosVec,
    start: i64,
    end: i64,
) -> Option<&'a [u8]> {
    if buf.is_null() || start < 0 || end < start {
        return None;
    }
    // SAFETY: `buf` is non-null (checked above), and this `unsafe fn`'s caller passes a live
    // `Vec`.
    let header = unsafe { &*buf };
    if header.elem_bytes != 1 || end > header.len || header.ptr.is_null() {
        return None;
    }
    let (lo, hi) = (start as usize, end as usize);
    // SAFETY: `start..end` lies inside the byte vec's `len` bytes at a non-null `ptr` (checked
    // above).
    Some(unsafe { std::slice::from_raw_parts(header.ptr.as_const_ptr().add(lo), hi - lo) })
}

/// `s.clear()` for compiled String method lowering. Consumes `s` and answers
/// the cleared string: `s` itself, emptied in place and keeping its capacity,
/// when this reference holds it alone; otherwise a fresh empty string with
/// the same capacity, and `s` is released.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_clear(s: *const c_char) -> *mut c_char {
    // Bare (no `ffi_entry!`), as `gos_rt_str_concat_drop_a` is: a buffer
    // cleared per request sits on the hot path, and nothing here unwinds -
    // header reads and writes, and an allocation whose failure aborts.
    // SAFETY: `s` is this shim's string argument, null or live (C-ABI contract).
    if let Some((cap, _)) = unsafe { unique_builder_cap_len(s) } {
        // SAFETY: `s` is a uniquely held builder of capacity `cap`.
        unsafe { shorten_unique_builder(s.cast_mut(), 0, cap) };
        return s.cast_mut();
    }
    // SAFETY: `s` is this shim's string argument, null or live (C-ABI contract).
    let cleared = if unsafe { is_typed_builder(s) } {
        // SAFETY: `s` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `typed_str_cap` accepts.
        alloc_growable(&[], unsafe { typed_str_cap(s) }.unwrap_or(0))
    } else {
        alloc_cstring(b"")
    };
    if is_managed_string(s) {
        // SAFETY: `s` arrived as a consuming-call argument, so this call owns the share it
        // releases (C-ABI contract).
        unsafe { gos_rt_str_free(s.cast_mut()) };
    }
    cleared
}

/// Allocates an empty owned string with at least `capacity` writable bytes.
/// This is the compiled implementation of `String::with_capacity`; subsequent
/// unique `push_str` calls reuse the allocation until the reserved space is
/// exhausted.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn gos_rt_str_with_capacity(capacity: i64) -> *mut c_char {
    if capacity < 0 {
        crate::c_abi::panic::panic_text("String::with_capacity: capacity must be non-negative");
    }
    let capacity = usize::try_from(capacity).unwrap_or(u32::MAX as usize);
    alloc_growable(&[], capacity.min(u32::MAX as usize))
}

/// `s.truncate(n)` for compiled String method lowering. The public method takes
/// a byte length; if `n` lands inside a UTF-8 scalar, truncate to the preceding
/// valid boundary so the returned Gossamer String remains well-formed.
///
/// Consumes `s` and answers the truncated string: `s` itself, shortened in
/// place, when this reference holds it alone; otherwise a copy of the kept
/// prefix, and `s` is released.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_str_truncate(s: *const c_char, n: i64) -> *mut c_char {
    ffi_entry_passthrough!({
        if n < 0 {
            crate::c_abi::panic::panic_text("truncate: length must be non-negative");
        }
        if s.is_null() {
            return alloc_cstring(b"");
        }
        // SAFETY: `s` is this shim's argument, live for the call (C-ABI contract); non-null,
        // checked above.
        let len = unsafe { gos_str_arg_len(s) };
        let limit = usize::try_from(n).unwrap_or(0).min(len);
        // SAFETY: `s` is non-null (checked above) and its first `len` bytes are its content.
        let bytes = unsafe { std::slice::from_raw_parts(s.cast::<u8>(), len) };
        let end = if limit == len {
            len
        } else {
            utf8_boundary_at_or_before(bytes, limit)
        };
        // SAFETY: `s` is this shim's argument, live for the call (C-ABI contract); non-null,
        // checked above.
        if let Some((cap, _)) = unsafe { unique_builder_cap_len(s) } {
            if end < len {
                // SAFETY: `s` is a uniquely held builder of capacity `cap`, and `end < len <=
                // cap`.
                unsafe { shorten_unique_builder(s.cast_mut(), end, cap) };
            }
            return s.cast_mut();
        }
        let kept = alloc_cstring_from_slices(&[&bytes[..end]]);
        if is_managed_string(s) {
            // SAFETY: `s` arrived as a consuming-call argument, so this call owns the share it
            // releases (C-ABI contract).
            unsafe { gos_rt_str_free(s.cast_mut()) };
        }
        kept
    })
}

/// The largest character boundary of `bytes` at or before `limit`; `limit`
/// itself for bytes that are not UTF-8.
fn utf8_boundary_at_or_before(bytes: &[u8], limit: usize) -> usize {
    if std::str::from_utf8(bytes).is_err() {
        return limit;
    }
    // A continuation byte is `10xxxxxx`; a boundary is any other position.
    (0..=limit)
        .rev()
        .find(|&i| i == bytes.len() || (bytes[i] & 0xC0) != 0x80)
        .unwrap_or(0)
}

/// `String::from_utf8(bytes) -> Result<String, errors::Error>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_string_from_utf8(bytes: *const GosVec) -> i128 {
    ffi_entry!({
        if bytes.is_null() {
            return gos_rt_result_new(0, alloc_cstring(b"") as i64);
        }
        // SAFETY: `bytes` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*bytes };
        let mut out = Vec::with_capacity(vec.len.max(0) as usize);
        for idx in 0..vec.len.max(0) {
            // SAFETY: `idx` is below the vec's length.
            let b = unsafe { crate::c_abi::vec::vec_elem_load_i64(vec, idx) };
            out.push(b as u8);
        }
        match std::str::from_utf8(&out) {
            Ok(_) => gos_rt_result_new(0, alloc_cstring_from_slices(&[&out]) as i64),
            Err(e) => {
                let msg = format!("String::from_utf8: {e}");
                let err = crate::c_abi::errors::error_new_from_bytes(msg.as_bytes());
                gos_rt_result_new(1, err as i64)
            }
        }
    })
}

/// Generic length-zero check used by `is_empty` for any
/// receiver whose length is reachable through `gos_rt_len`
/// (Vec / array / slice / hashmap …).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_len_is_zero(p: *const i64) -> bool {
    // SAFETY: `p` is this shim's argument, null or a live sized value (C-ABI contract).
    ffi_entry!({ unsafe { gos_rt_len(p) == 0 } })
}

/// [`gos_rt_vec_clone`] for a vector field copied with the aggregate holding
/// it. A field that holds no vector - the zeroed field of an enum variant the
/// value is not - stays empty, so the copy's words match the source's.
///
/// # Safety
/// `src` is null or a live vec.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_clone_field(src: *const GosVec) -> *mut GosVec {
    if src.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: `src` is this shim's argument, a live vec (C-ABI contract), non-null above.
    unsafe { gos_rt_vec_clone(src) }
}

/// [`gos_rt_vec_clone_field`] for a field the caller is about to replace with
/// the copy, releasing its own share of `src` first:
///
/// ```text
/// t = gos_rt_vec_own_field(x.f)
/// gos_rt_vec_free(x.f)
/// x.f = t
/// ```
///
/// When `x.f` is the only holder of the vector, the copy would be read by
/// nothing but `x.f` again, so the vector itself comes back with one more
/// share, which the free that follows gives back. Otherwise it is a copy, as
/// `gos_rt_vec_clone_field` makes.
///
/// # Safety
/// `src` is null or a live vec.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_own_field(src: *mut GosVec) -> *mut GosVec {
    if src.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: `src` is this shim's argument, a live vec (C-ABI contract), non-null above.
    let vec = unsafe { &*src };
    let sole_holder = crate::c_abi::vec::vec_rc(vec) == 1
        && !crate::c_abi::vec::vec_is_region(vec)
        && !crate::c_abi::vec::vec_is_frame(vec)
        && !crate::c_abi::vec::vec_is_window(vec)
        && !crate::c_abi::vec::vec_is_str_view(vec)
        && !crate::c_abi::rc::in_region_arena(src.cast());
    if sole_holder {
        // SAFETY: `src` is a live vec; the caller's free gives this share back.
        unsafe { crate::c_abi::vec::gos_rt_vec_retain(src) };
        return src;
    }
    // SAFETY: `src` is live, which the copy accepts.
    unsafe { gos_rt_vec_clone(src) }
}

/// Clones a `*mut GosVec` element-by-element. Used by
/// `xs.to_vec()` so the result is independent of the source -
/// without this, the previous identity lowering aliased the
/// source buffer and mutations like `out.swap(i, j)` clobbered
/// the caller's input.
///
/// **Allocator domain:** the header is `Box::into_raw` and the
/// data buffer is `Vec<u8>` (`Global`-allocated, then `forget`-ed),
/// so the buffer matches the layout `gos_rt_vec_push` reconstructs
/// via `Vec::from_raw_parts(...)` when the vec needs to grow. The
/// previous version allocated both from the bump arena
/// (`gos_rt_gc_alloc`); a subsequent push past `cap` would feed an
/// arena interior pointer to the global allocator's deallocator, a
/// cross-domain free that produced heisencrashes anywhere else in
/// the runtime malloc'd next. See
/// `~/dev/contexts/lang/fix_architecture_ownership.md` §3.1.
/// Element `idx` of the vector-of-vectors `v`, which holds `elem` there, for
/// a new owner. When `v` is the only holder of its storage, the element is
/// taken out and its slot left empty, so `v`'s free passes it over; otherwise
/// the answer is a copy of `elem`, as `gos_rt_vec_clone` makes. The compiler
/// calls this only where nothing reads that slot of `v` again.
///
/// # Safety
///
/// `v` is null or a live `GosVec`, and `elem` is null or a live `GosVec`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_take_vec_elem(
    v: *mut GosVec,
    idx: i64,
    elem: *const GosVec,
) -> *mut GosVec {
    ffi_entry!({
        if !v.is_null() && !elem.is_null() {
            // SAFETY: `v` is a live vector (contract), checked non-null above.
            let vec = unsafe { &mut *v };
            let sole_owner = crate::c_abi::vec::vec_rc(vec) == 1
                && crate::c_abi::vec::vec_holds_buffer_alone(vec)
                && !crate::c_abi::vec::vec_is_region(vec)
                && !crate::c_abi::vec::vec_is_frame(vec)
                && !crate::c_abi::vec::vec_is_window(vec)
                && !crate::c_abi::vec::vec_is_str_view(vec)
                && !crate::c_abi::rc::in_region_arena(elem.cast());
            if sole_owner
                && vec.elem_kind == crate::c_abi::vec::vec_elem_kind::VEC
                && vec.elem_bytes == 8
                && !vec.ptr.is_null()
                && (0..vec.len).contains(&idx)
            {
                // SAFETY: `idx` is inside the buffer of one-word elements.
                let slot = unsafe { vec.ptr.as_ptr().add(idx as usize * 8).cast::<usize>() };
                // SAFETY: `slot` addresses one element word.
                if unsafe { slot.read_unaligned() } == elem as usize {
                    // SAFETY: as above; the element's share passes to the caller.
                    unsafe { slot.write_unaligned(0) };
                    crate::c_abi::vec::bump_vec_mutation_generation(vec);
                    return elem.cast_mut();
                }
            }
        }
        // SAFETY: `elem` is null or live (contract), which the copy accepts.
        unsafe { gos_rt_vec_clone(elem) }
    })
}

/// A vector of its own for a holder storing `elem`, which was read out of an
/// element of `container`, a vector the caller reads no more. When `container`
/// holds its storage and its header alone, nothing else can reach `elem`, so
/// the holder takes a share of `elem` itself; otherwise it takes a copy.
///
/// # Safety
///
/// `container` is null or a live vector, and `elem` null or a live vector.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_clone_from_dying(
    elem: *mut GosVec,
    container: *const GosVec,
) -> *mut GosVec {
    ffi_entry!({
        if !elem.is_null() && !container.is_null() {
            // SAFETY: `container` is a live vector (contract), checked non-null above.
            let holder = unsafe { &*container };
            let alone = crate::c_abi::vec::vec_rc(holder) == 1
                && crate::c_abi::vec::vec_holds_buffer_alone(holder)
                && !crate::c_abi::vec::vec_is_region(holder)
                && !crate::c_abi::vec::vec_is_frame(holder)
                && !crate::c_abi::vec::vec_is_window(holder)
                && !crate::c_abi::vec::vec_is_str_view(holder)
                && !crate::c_abi::rc::in_region_arena(elem.cast());
            if alone {
                // SAFETY: `elem` is a live vector (contract), checked non-null above.
                unsafe { crate::c_abi::vec::gos_rt_vec_retain(elem) };
                return elem;
            }
        }
        // SAFETY: `elem` is null or live (contract), which the copy accepts.
        unsafe { gos_rt_vec_clone(elem) }
    })
}

/// A vector for a new holder, read out of the payload of an enum node the
/// caller reads no more: the vector itself, with a share taken, when the node
/// and the vector are each held alone, otherwise a copy. The node's own share
/// goes when it is released, so the new holder is then the only one.
///
/// # Safety
///
/// `node` is null or a live counted node, and `elem` null or a live vector it
/// holds.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_clone_from_dying_node(
    elem: *mut GosVec,
    node: *mut u8,
) -> *mut GosVec {
    ffi_entry!({
        // SAFETY: `node` is null or a live node (contract).
        if !elem.is_null() && unsafe { crate::c_abi::rc::node_held_alone(node) } {
            // SAFETY: `elem` is a live vector (contract), checked non-null above.
            let held = unsafe { &*elem };
            let alone = crate::c_abi::vec::vec_rc(held) == 1
                && crate::c_abi::vec::vec_holds_buffer_alone(held)
                && !crate::c_abi::vec::vec_is_region(held)
                && !crate::c_abi::vec::vec_is_frame(held)
                && !crate::c_abi::vec::vec_is_window(held)
                && !crate::c_abi::vec::vec_is_str_view(held)
                && !crate::c_abi::rc::in_region_arena(elem.cast());
            if alone {
                // SAFETY: `elem` is a live vector (contract), checked non-null above.
                unsafe { crate::c_abi::vec::gos_rt_vec_retain(elem) };
                return elem;
            }
        }
        // SAFETY: `elem` is null or live (contract), which the copy accepts.
        unsafe { gos_rt_vec_clone(elem) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_clone(src: *const GosVec) -> *mut GosVec {
    ffi_entry!({
        if src.is_null() {
            return gos_rt_vec_new(8);
        }
        // A copy shares the source's buffer until one of the two writes.
        // SAFETY: `src` is a handle from compiled code, live for the whole call.
        if let Some(shared) = unsafe { crate::c_abi::vec::vec_share(src) } {
            return shared;
        }
        // SAFETY: `src` is a live handle, checked non-null above.
        unsafe { copy_elements(src) }
    })
}

/// A vector holding its own copy of `src`'s elements.
///
/// # Safety
///
/// `src` is a live vector header.
#[inline(never)]
unsafe fn copy_elements(src: *const GosVec) -> *mut GosVec {
    // SAFETY: `src` is a handle from compiled code, live (contract).
    let s = unsafe { &*src };
    let bytes = (s.len as usize) * (s.elem_bytes as usize);
    // The copy is made where every other constructor makes a vec: in the
    // open region, if any, so a region object that stores it holds memory
    // that lives exactly as long as it does.
    let out = crate::c_abi::vec::alloc_vec_with_capacity(s.elem_bytes, s.elem_kind, s.len);
    if out.is_null() {
        return out;
    }
    // SAFETY: `out` is the vec just made, with room for `len` elements.
    unsafe { (*out).len = s.len.max(0) };
    // SAFETY: `out` is the vec just made.
    let data = unsafe { (*out).ptr.as_ptr() };
    if bytes > 0 && !s.ptr.is_null() && !data.is_null() {
        // SAFETY: `out`'s buffer holds `len` elements of the source's width, and the two do
        // not overlap.
        unsafe { std::ptr::copy_nonoverlapping(s.ptr.as_ptr(), data, bytes) };
    }
    // SAFETY: `src` is live and `out` holds raw copies of its elements.
    unsafe { crate::c_abi::vec::vec_adopt_element_shares(src, out) };
    out
}

/// Materialises `s.as_bytes()` as a real `GosVec<u8>` so callees
/// receiving `&[u8]` can call `.len()` / `.iter()` / index it
/// the same way they would any other slice. The previous
/// identity lowering returned the raw c-string ptr - `.len()`
/// on it read the first 8 content bytes as a Vec length prefix,
/// and `.iter()` walked off into garbage. Backing buffer +
/// header are arena-allocated; the next `gos_rt_gc_reset`
/// reclaims them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_as_bytes(s: *const c_char) -> *mut GosVec {
    ffi_entry!({
        let len = if s.is_null() {
            0
        } else {
            // SAFETY: `s` is this shim's argument, live for the call (C-ABI contract) or null,
            // which `gos_str_arg_len` accepts.
            unsafe { gos_str_arg_len(s) }
        };
        let bytes = if len == 0 || s.is_null() {
            &[][..]
        } else {
            // SAFETY: `s` is non-null (checked above) and its first `len` bytes are its content.
            unsafe { std::slice::from_raw_parts(s.cast::<u8>(), len) }
        };
        super::encoding::bytes_to_gosvec(bytes)
    })
}

/// `s.chars()` - materialises the string's Unicode scalar values as a
/// fresh `*mut GosVec` of i64 codepoints (one 8-byte slot per char), so
/// `for ch in s.chars()` reads each scalar via `gos_rt_vec_get_i64` and
/// binds a `char`. Mirrors the interp builtin so `gos` and
/// `gos build` agree. The backing buffer + header are
/// `Box::from_raw`-compatible (via `gos_rt_vec_with_capacity`) so the
/// auto-emitted `gos_rt_vec_free` at scope-end reclaims them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_chars(s: *const c_char) -> *mut GosVec {
    ffi_entry!({
        let st = if s.is_null() {
            ""
        } else {
            // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_text(s) }
        };
        // A UTF-8 string has at most one scalar per byte, so its byte length is
        // a safe capacity upper bound. Allocate once and discover the exact
        // scalar count while filling instead of scanning the string twice.
        let v = gos_rt_vec_with_capacity(8, st.len() as i64);
        if v.is_null() {
            return v;
        }
        // SAFETY: `v` is the fresh non-null vec with capacity for every char.
        unsafe {
            let header = &mut *v;
            let dst = header.ptr.cast::<i64>();
            let mut char_count = 0;
            for (i, ch) in st.chars().enumerate() {
                *dst.add(i) = i64::from(u32::from(ch));
                char_count = i + 1;
            }
            header.len = char_count as i64;
        }
        v
    })
}

/// Formats a signed integer directly as a fresh `Vec<char>`. Decimal integer
/// text is ASCII, so each formatted byte is also its Unicode scalar value.
/// This is the allocation-fused implementation of `n.to_string().chars()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_i64_chars(n: i64) -> *mut GosVec {
    ffi_entry!({
        let mut buffer = itoa::Buffer::new();
        let bytes = buffer.format(n).as_bytes();
        let v = gos_rt_vec_with_capacity(8, bytes.len() as i64);
        if v.is_null() {
            return v;
        }
        // SAFETY: `v` is the fresh non-null vec with capacity for every digit.
        unsafe {
            let header = &mut *v;
            let dst = header.ptr.cast::<i64>();
            for (i, byte) in bytes.iter().copied().enumerate() {
                *dst.add(i) = i64::from(byte);
            }
            header.len = bytes.len() as i64;
        }
        v
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_str_byte_at(s: *const c_char, i: i64) -> i64 {
    // Bare (no `ffi_entry!`): byte access is a generated-code primitive that
    // commonly executes once per input byte, and its one fault is the bounds
    // panic raised here, which unwinds to the goroutine as `s[i]`'s does.
    if s.is_null() {
        crate::c_abi::panic::panic_oob_text("string byte index", i, 0);
    }
    // SAFETY: `s` is this shim's argument, live for the call (C-ABI contract); non-null, checked
    // above.
    let len = unsafe { typed_str_len(s) };
    if i < 0 || i as usize >= len {
        crate::c_abi::panic::panic_oob_text("string byte index", i, len as i64);
    }
    // SAFETY: `i` lies in `[0, len)`, so the byte at offset `i` is within the
    // compiler-typed string's content bytes.
    let byte = unsafe { *s.cast::<u8>().add(i as usize) };
    i64::from(byte)
}

#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_str_char_at(s: *const c_char, i: i64) -> i64 {
    // `s[i]` is an indexed read, and an index outside `[0, len)` panics with
    // the string wording the VM reports, so a failure's text does not depend
    // on the tier that ran it.
    if s.is_null() {
        crate::c_abi::panic::panic_oob_text("string index", i, 0);
    }
    // SAFETY: `s` is non-null (checked above) and this shim's live string argument (C-ABI
    // contract).
    let char_len = unsafe { typed_str_char_len(s) };
    if i < 0 || i as usize >= char_len {
        crate::c_abi::panic::panic_oob_text("string index", i, char_len as i64);
    }
    // SAFETY: `s` is live, and `i` is below its char length (checked above).
    let Some(byte) = (unsafe { typed_str_char_boundary(s, i as usize) }) else {
        crate::c_abi::panic::panic_oob_text("string index", i, char_len as i64);
    };
    // SAFETY: `s` is this shim's argument, live for the call (C-ABI contract) or null, which
    // `typed_str_bytes` accepts.
    let bytes = unsafe { typed_str_bytes(s) };
    utf8_scalar_at(bytes, byte).map_or(0, |ch| i64::from(u32::from(ch)))
}

/// `os::read_dir(path) -> Result<Vec<String>, errors::Error>` -
/// returns the entry names under `path` as a `*mut GosVec` of
/// `*const c_char`. Gossamer programs treat the call as
/// fallible, but the MIR pin keeps it as a plain `Vec<String>`
/// today (matching the interp's shape) - error cases land as an
/// empty vec rather than a Result-shaped Adt.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_os_read_dir(path: *const c_char) -> *mut GosVec {
    ffi_entry!({
        let p = if path.is_null() {
            std::path::PathBuf::from(".")
        } else {
            // SAFETY: `path` is a String argument from compiled code, null or a live string body for the whole call.
            let encoded = unsafe { gos_str_arg_lossy(path) };
            super::args::decode_os_path(&encoded)
        };
        let entries: Vec<String> = match std::fs::read_dir(&p) {
            Ok(it) => {
                let mut names: Vec<String> = it
                    .flatten()
                    .map(|e| super::args::encode_os_path(std::path::Path::new(&e.file_name())))
                    .collect();
                names.sort();
                names
            }
            Err(_) => Vec::new(),
        };
        // STRING-typed: the vec owns the entry-name strings.
        let out = {
            crate::c_abi::vec::gos_rt_vec_new_typed(8, crate::c_abi::vec::vec_elem_kind::STRING)
        };
        for name in entries {
            let cs = alloc_cstring(name.as_bytes()) as i64;
            // SAFETY: `vec` is the live vec made above, and `cs` one 8-byte element.
            unsafe {
                gos_rt_vec_push_i64(out, cs);
            }
        }
        out
    })
}

/// `s.substring(start, end)` - byte-range slice. Clamps `start`
/// and `end` into `[0, byte_len(s)]` and returns the indicated byte
/// substring as a fresh `*mut c_char`. A bound inside a multibyte scalar
/// panics. Mirrors the interp
/// builtin so user code that calls `s.substring(a, b)` runs the
/// same way under `gos` and `gos build` - without this
/// helper the compiled tier saw `s.substring(...)` as an
/// undispatched method, fell through to a free-fn lookup, and
/// resolved to a user-defined `pub fn substring` (askq's
/// `util::substring` calls `s.substring` recursively, which then
/// stack-overflowed instead of reaching the runtime slice).
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_str_substring(
    s: *const c_char,
    start: i64,
    end: i64,
) -> *mut c_char {
    if s.is_null() {
        return alloc_cstring(b"");
    }
    // SAFETY: `s` is non-null (checked above) and this shim's live string argument (C-ABI
    // contract).
    let bytes = unsafe { substring_bytes(s, start, end) };
    // SAFETY: `s` is live, and `bytes` is a window of its content.
    unsafe { alloc_slice_cstring(s, bytes) }
}

/// The bytes `s.substring(start, end)` answers: the offsets clamped into the
/// string, the end no earlier than the start; an offset inside a character
/// panics.
///
/// # Safety
///
/// `s` is a non-null Gossamer string body that stays alive while the slice is
/// in use.
#[allow(
    clippy::inline_always,
    reason = "shared by `substring` and `push_substring`, each called once per slice a program cuts: left to the heuristic, LLVM keeps it out of line and every substring pays a call"
)]
#[inline(always)]
pub(crate) unsafe fn substring_bytes<'a>(s: *const c_char, start: i64, end: i64) -> &'a [u8] {
    // O(1) length from the string's length header (every runtime-built
    // string carries one); an untagged rodata literal falls back to
    // strlen. Sizing the slice from the header keeps `substring`
    // proportional to the slice length, not the source length, so a
    // sliding-window scan over one string stays linear.
    // SAFETY: this `unsafe fn`'s caller passes `s` live or null, which `typed_str_len` accepts.
    let byte_len = unsafe { typed_str_len(s) };
    let len_i = byte_len as i64;
    let lo = start.clamp(0, len_i) as usize;
    let hi = end.clamp(0, len_i).max(start.clamp(0, len_i)) as usize;
    // SAFETY: this `unsafe fn`'s caller passes `s` a live string body.
    let lo_byte = unsafe { typed_str_next_char_boundary(s, lo) }.unwrap_or(byte_len);
    // SAFETY: this `unsafe fn`'s caller passes `s` a live string body.
    let hi_byte = unsafe { typed_str_next_char_boundary(s, hi) }.unwrap_or(byte_len);
    // An offset inside a character panics, as an index past the end of a
    // sequence does.
    for (asked, at, boundary) in [(start, lo, lo_byte), (end, hi, hi_byte)] {
        if at < byte_len && boundary != at {
            crate::c_abi::panic::panic_text(&format!(
                "substring: byte offset {asked} is not on a character boundary"
            ));
        }
    }
    // SAFETY: `s` is a live string body whose first `byte_len` bytes are its content.
    let bytes = unsafe { std::slice::from_raw_parts(s.cast::<u8>(), byte_len) };
    &bytes[lo_byte..hi_byte]
}

/// `acc.push_str(src.substring(start, end))` without the intermediate
/// `String`: appends the characters `substring` would answer straight from
/// `src`, taking and answering the accumulator as
/// [`gos_rt_str_append_bytes`] does. `src` may be `acc` itself: an append in
/// place copies from below the current length, and a regrowth reads both
/// before the old buffer is freed.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_str_push_substring(
    acc: *const c_char,
    src: *const c_char,
    start: i64,
    end: i64,
) -> *mut c_char {
    let bytes: &[u8] = if src.is_null() {
        &[]
    } else {
        // SAFETY: `src` is non-null (checked above) and this shim's live string argument
        // (C-ABI contract).
        unsafe { substring_bytes(src, start, end) }
    };
    // A slice of ASCII text is ASCII, so the accumulator's index is
    // extended without scanning the bytes appended.
    // SAFETY: `src` is this shim's string argument, null or live (C-ABI contract).
    let ascii = unsafe { typed_str_is_ascii(src) };
    // SAFETY: `acc` is this shim's accumulator argument, null or a share it hands on (C-ABI
    // contract).
    unsafe { str_append_parts(acc, &[bytes], ascii) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_concat(a: *const c_char, b: *const c_char) -> *mut c_char {
    ffi_entry!({
        // Both operands are language `String` values, so their length comes
        // from the header rather than a NUL scan: a string may contain
        // interior NULs, and one that starts with a NUL is not empty.
        // Writing into the destination directly sizes the allocation from
        // the two lengths without an intermediate `Vec`.
        // SAFETY: `a` is a String argument from compiled code, null or a live string body for the whole call.
        let a_bytes: &[u8] = unsafe { gos_str_arg_bytes(a) };
        // SAFETY: `b` is a String argument from compiled code, null or a live string body for the whole call.
        let b_bytes: &[u8] = unsafe { gos_str_arg_bytes(b) };
        let force_heap = crate::c_abi::rc::in_region_arena(a.cast())
            || crate::c_abi::rc::in_region_arena(b.cast());
        // Two ASCII operands concatenate to ASCII, so the index is written
        // without reading the copied bytes again.
        // SAFETY: `a` and `b` are this shim's string arguments, each null or live (C-ABI
        // contract).
        if unsafe { typed_str_is_ascii(a) && typed_str_is_ascii(b) } {
            let len = a_bytes.len() + b_bytes.len();
            return alloc_growable_filled(len, len, force_heap, KnownText::Ascii, |out| unsafe {
                // SAFETY: the allocation passes `len` writable content bytes,
                // and the two parts fill them exactly once, in order.
                copy_builder_part(a_bytes.as_ptr(), out, a_bytes.len());
                copy_builder_part(b_bytes.as_ptr(), out.add(a_bytes.len()), b_bytes.len());
            });
        }
        alloc_growable_forced(
            &[a_bytes, b_bytes],
            a_bytes.len() + b_bytes.len(),
            force_heap,
        )
    })
}

/// Answers the concatenation of `a` with an empty right side: `a` itself when
/// it is already owned, and an owned copy otherwise.
///
///
/// # Safety
///
/// `a` is null or a Gossamer string body.
unsafe fn concat_with_empty(a: *const c_char) -> *mut c_char {
    if is_managed_string(a) {
        return a.cast_mut();
    }
    // SAFETY: this `unsafe fn`'s caller passes `a` live or null, which `gos_str_arg_bytes`
    // accepts.
    let a_bytes: &[u8] = unsafe { gos_str_arg_bytes(a) };
    let force_heap = crate::c_abi::rc::in_region_arena(a.cast());
    alloc_growable_forced(&[a_bytes], 64.max(a_bytes.len()), force_heap)
}

/// Concatenates `a + b`, frees `a`, and returns the result.
///
/// Implements amortized O(1) string accumulation: when `a` is already a
/// growable string (`STR_BUILDER_TAG`) with enough spare capacity, `b` is
/// appended in-place without any allocation. When capacity is exhausted the
/// buffer is reallocated with 2x the required size, giving O(n) total copy
/// work across n append operations (standard doubling analysis).
///
/// Safe when `a` is null or a rodata literal: those paths allocate a fresh
/// growable buffer rather than attempting to free an unowned pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_concat_drop_a(
    a: *const c_char,
    b: *const c_char,
) -> *mut c_char {
    // Bare (no `ffi_entry!`): like the RC primitives, this is on the hot
    // string-accumulation path (one call per appended fragment) where the
    // per-call catch_unwind setup dominates, and it is panic-free across the
    // FFI boundary - pointer arithmetic, memcpy, and a stack `write!` never
    // unwind; the only failure path (`alloc_growable` OOM) aborts.
    {
        // Emptiness is a header length of zero. A `String` whose first byte
        // is a NUL still has content to append.
        // SAFETY: `b` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `typed_str_bytes` accepts.
        let b_bytes: &[u8] = unsafe { typed_str_bytes(b) };
        let len_b = b_bytes.len();

        if len_b == 0 {
            // SAFETY: `a` is this shim's accumulator argument, null or a share it hands on (C-ABI
            // contract).
            return unsafe { concat_with_empty(a) };
        }

        // Fast path: a is a known live heap builder - try in-place append.
        // Region- and static-backed pointers carry a non-heap destructor and
        // take the copying path below, which keeps their compiler-owned
        // storage immutable.
        // SAFETY: `a` is this shim's accumulator argument, null or live (C-ABI contract).
        if unsafe { is_typed_builder(a) } {
            // SAFETY: `a` is a typed builder (checked above), so its 13-byte header of count,
            // capacity, length, and tag precedes the body.
            let hdr = unsafe { a.cast::<u8>().sub(13) };
            // SAFETY: `hdr` addresses the header's count word.
            let rc = unsafe { str_count(hdr) };
            let cap =
                // SAFETY: `hdr` addresses the header's capacity bytes.
                u32::from_le_bytes(unsafe { [*hdr.add(4), *hdr.add(5), *hdr.add(6), *hdr.add(7)] })
                    as usize;
            // SAFETY: `hdr` addresses the header's length bytes.
            let len_a = u32::from_le_bytes(unsafe {
                [*hdr.add(8), *hdr.add(9), *hdr.add(10), *hdr.add(11)]
            }) as usize;
            let new_len = len_a + len_b;
            // In-place only when sole owner (rc == 1): mutating a shared
            // buffer would corrupt other holders.
            if new_len <= cap && rc == 1 {
                // SAFETY: `a` is a uniquely held builder (rc 1) with room for the new length
                // (checked above).
                unsafe {
                    let dst = a.cast::<u8>().cast_mut().add(len_a);
                    copy_small_bytes(b_bytes.as_ptr(), dst, len_b);
                    *dst.add(len_b) = 0;
                    let hdr_mut = hdr.cast_mut();
                    std::ptr::copy_nonoverlapping(
                        (new_len as u32).to_le_bytes().as_ptr(),
                        hdr_mut.add(8),
                        4,
                    );
                    extend_str_index(a.cast_mut(), len_a, b_bytes, cap);
                }
                return a.cast_mut();
            }
            let new_cap = (new_len * 2).max(64);
            if rc == 1 {
                // SAFETY: `a` is a solely held builder of capacity `cap` and
                // length `len_a` that `b` overflows; this call owns its share.
                let grown = unsafe { grow_large_builder(a, len_a, cap, &[b_bytes], new_cap) };
                if let Some(grown) = grown {
                    return grown;
                }
            }
            // Shared or capacity exhausted: copy, allocate fresh, drop one ref.
            // SAFETY: `a`'s first `len_a` bytes are its content.
            let a_content = unsafe { std::slice::from_raw_parts(a.cast::<u8>(), len_a) };
            let result = alloc_growable(&[a_content, b_bytes], new_cap);
            // SAFETY: `a` arrived as a consuming accumulator, so this call owns the share it
            // releases (C-ABI contract).
            unsafe { gos_rt_str_free(a.cast_mut()) };
            return result;
        }

        // a is null, a literal, or a fixed heap string - allocate fresh growable.
        // SAFETY: `a` is a String argument from compiled code, null or a live string body for the whole call.
        let a_bytes: &[u8] = unsafe { gos_str_arg_bytes(a) };
        let new_len = a_bytes.len() + len_b;
        let new_cap = (new_len * 2).max(64);
        let force_heap = crate::c_abi::rc::in_region_arena(a.cast())
            || crate::c_abi::rc::in_region_arena(b.cast());
        let result = alloc_growable_forced(&[a_bytes, b_bytes], new_cap, force_heap);
        if is_managed_string(a) {
            // SAFETY: `a` arrived as a consuming accumulator, so this call owns the share it
            // releases (C-ABI contract).
            unsafe { gos_rt_str_free(a.cast_mut()) };
        }
        result
    }
}

/// Appends `len` bytes at `b` onto growable string `acc`, freeing/reusing
/// `acc`, and returns the result. The byte-counted counterpart of
/// [`gos_rt_str_concat_drop_a`]: the caller supplies the fragment length
/// (a compile-time constant for string-literal appends), so the hot path
/// skips even the header read that `concat_drop_a` pays per call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_append_bytes(
    acc: *const c_char,
    b: *const u8,
    len: i64,
) -> *mut c_char {
    let len_b = if len < 0 { 0 } else { len as usize };
    if len_b == 0 {
        // SAFETY: `acc` is this shim's accumulator argument, null or a share it hands on (C-ABI
        // contract).
        return unsafe { concat_with_empty(acc) };
    }
    // SAFETY: `b` is this shim's byte argument, addressing `len` bytes (C-ABI contract).
    let b_bytes: &[u8] = unsafe { std::slice::from_raw_parts(b, len_b) };

    // Generated code supplies a typed String, so its private tag is directly
    // available without a global allocation-registry lookup.
    // SAFETY: `acc` is this shim's accumulator argument, null or live (C-ABI contract).
    if unsafe { is_typed_builder(acc) } {
        // SAFETY: `acc` is a typed builder (checked above), so its 13-byte header of count,
        // capacity, length, and tag precedes the body.
        let hdr = unsafe { acc.cast::<u8>().sub(13) };
        // SAFETY: `hdr` addresses the header's count word.
        let rc = unsafe { str_count(hdr) };
        let cap =
            // SAFETY: `hdr` addresses the header's capacity bytes.
            u32::from_le_bytes(unsafe { [*hdr.add(4), *hdr.add(5), *hdr.add(6), *hdr.add(7)] })
                as usize;
        let len_a =
            // SAFETY: `hdr` addresses the header's length bytes.
            u32::from_le_bytes(unsafe { [*hdr.add(8), *hdr.add(9), *hdr.add(10), *hdr.add(11)] })
                as usize;
        let new_len = len_a + len_b;
        if new_len <= cap && rc == 1 {
            // SAFETY: `acc` is a uniquely held builder (rc 1) with room for the new length
            // (checked above).
            unsafe {
                let dst = acc.cast::<u8>().cast_mut().add(len_a);
                copy_small_bytes(b_bytes.as_ptr(), dst, len_b);
                *dst.add(len_b) = 0;
                let hdr_mut = hdr.cast_mut();
                std::ptr::copy_nonoverlapping(
                    (new_len as u32).to_le_bytes().as_ptr(),
                    hdr_mut.add(8),
                    4,
                );
                extend_str_index(acc.cast_mut(), len_a, b_bytes, cap);
            }
            return acc.cast_mut();
        }
        let new_cap = (new_len * 2).max(64);
        if rc == 1 {
            // SAFETY: `acc` is a solely held builder of capacity `cap` and
            // length `len_a` that `b` overflows; this call owns its share.
            let grown = unsafe { grow_large_builder(acc, len_a, cap, &[b_bytes], new_cap) };
            if let Some(grown) = grown {
                return grown;
            }
        }
        // SAFETY: `acc`'s first `len_a` bytes are its content.
        let a_content = unsafe { std::slice::from_raw_parts(acc.cast::<u8>(), len_a) };
        let result = alloc_growable(&[a_content, b_bytes], new_cap);
        // SAFETY: `acc` arrived as a consuming accumulator, so this call owns the share it
        // releases (C-ABI contract).
        unsafe { gos_rt_str_free(acc.cast_mut()) };
        return result;
    }

    // SAFETY: `acc` is a String argument from compiled code, null or a live string body for the whole call.
    let a_bytes: &[u8] = unsafe { gos_str_arg_bytes(acc) };
    let force_heap =
        crate::c_abi::rc::in_region_arena(acc.cast()) || crate::c_abi::rc::in_region_arena(b);
    let result = alloc_growable_forced(
        &[a_bytes, b_bytes],
        ((a_bytes.len() + len_b) * 2).max(64),
        force_heap,
    );
    if is_managed_string(acc) {
        // SAFETY: `acc` arrived as a consuming accumulator, so this call owns the share it
        // releases (C-ABI contract).
        unsafe { gos_rt_str_free(acc.cast_mut()) };
    }
    result
}

/// Appends the decimal form of `n` straight onto growable string `acc`
/// and returns the (possibly reallocated) accumulator. The digits format
/// into a stack buffer, so the value reaches `acc` in a single copy - the
/// fused form of `acc += format!("{}", n)` that skips the concat buffer and
/// the throwaway result string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_append_i64(acc: *const c_char, n: i64) -> *mut c_char {
    // Bare + byte-counted: see gos_rt_str_concat_drop_a / gos_rt_str_append_bytes.
    // `itoa` formats into a stack buffer without the generic `fmt::Write`
    // machinery; this is the hot fused path for `s += format!("{}", i)`.
    let mut buf = itoa::Buffer::new();
    let digits = buf.format(n);
    // SAFETY: `acc` is this shim's accumulator argument, null or a share it hands on (C-ABI
    // contract).
    unsafe { append_ascii_text(acc, digits.as_bytes()) }
}

/// Appends the ASCII `text` a scalar renders as onto `acc`: in place when an
/// exclusively held ASCII builder has room, through the general append
/// otherwise.
///
///
/// # Safety
///
/// As [`gos_rt_str_append_bytes`], with `text` ASCII.
#[inline]
unsafe fn append_ascii_text(acc: *const c_char, text: &[u8]) -> *mut c_char {
    // SAFETY: this `unsafe fn`'s caller passes `acc` null or a share it hands on.
    if unsafe { append_ascii_in_place(acc, &[text]) } {
        return acc.cast_mut();
    }
    // SAFETY: this `unsafe fn`'s caller passes `acc` null or a share it hands on, and `text` is a
    // live slice.
    unsafe { gos_rt_str_append_bytes(acc, text.as_ptr(), text.len() as i64) }
}

/// Appends the decimal form of the unsigned `n` onto growable string `acc`:
/// the `u64` counterpart of [`gos_rt_str_append_i64`], so a value at or above
/// 2^63 appends as its own magnitude.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_append_u64(acc: *const c_char, n: u64) -> *mut c_char {
    let mut buf = itoa::Buffer::new();
    let digits = buf.format(n);
    // SAFETY: `acc` is this shim's accumulator argument, null or a share it hands on (C-ABI
    // contract).
    unsafe { append_ascii_text(acc, digits.as_bytes()) }
}

/// Appends `true` or `false` (`b` nonzero is `true`) onto growable string
/// `acc`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_append_bool(acc: *const c_char, b: i32) -> *mut c_char {
    let text: &[u8] = if b == 0 { b"false" } else { b"true" };
    // SAFETY: `acc` is this shim's accumulator argument, null or a share it hands on (C-ABI
    // contract).
    unsafe { append_ascii_text(acc, text) }
}

/// Appends the text `x.to_string()` answers for an `f64` straight onto
/// growable string `acc`, from [`crate::builtins::f64_display`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_append_f64(acc: *const c_char, x: f64) -> *mut c_char {
    let mut text = crate::builtins::FloatText::new();
    let digits = crate::builtins::f64_display(x, &mut text);
    // SAFETY: `acc` is this shim's accumulator argument, null or a share it hands on (C-ABI
    // contract).
    unsafe { append_ascii_text(acc, digits) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_trim(s: *const c_char) -> *mut c_char {
    ffi_entry!({
        let st = if s.is_null() {
            ""
        } else {
            // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_text(s) }
        };
        // SAFETY: `s` is this shim's string argument, null or live (C-ABI contract), and the
        // trimmed text is a window of it.
        unsafe { alloc_slice_cstring(s, st.trim().as_bytes()) }
    })
}

/// `s.trim_start() / strings::trim_start(s)` - strips leading
/// Unicode whitespace, mirroring Rust's `str::trim_start`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_trim_start(s: *const c_char) -> *mut c_char {
    ffi_entry!({
        let st = if s.is_null() {
            ""
        } else {
            // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_text(s) }
        };
        // SAFETY: `s` is this shim's string argument, null or live (C-ABI contract), and the
        // trimmed text is a window of it.
        unsafe { alloc_slice_cstring(s, st.trim_start().as_bytes()) }
    })
}

/// `s.trim_end() / strings::trim_end(s)` - strips trailing
/// Unicode whitespace, mirroring Rust's `str::trim_end`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_trim_end(s: *const c_char) -> *mut c_char {
    ffi_entry!({
        let st = if s.is_null() {
            ""
        } else {
            // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_text(s) }
        };
        // SAFETY: `s` is this shim's string argument, null or live (C-ABI contract), and the
        // trimmed text is a window of it.
        unsafe { alloc_slice_cstring(s, st.trim_end().as_bytes()) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_to_upper(s: *const c_char) -> *mut c_char {
    ffi_entry!({
        let bytes = if s.is_null() {
            b"" as &[u8]
        } else {
            // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_bytes(s) }
        };
        if bytes.is_ascii() {
            return alloc_ascii_upper_cstring(bytes);
        }
        let st = if s.is_null() {
            ""
        } else {
            // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_text(s) }
        };
        alloc_cstring(st.to_uppercase().as_bytes())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_to_lower(s: *const c_char) -> *mut c_char {
    ffi_entry!({
        let st = if s.is_null() {
            ""
        } else {
            // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_text(s) }
        };
        alloc_cstring(st.to_lowercase().as_bytes())
    })
}

/// The first index of `byte` in `text`.
///
/// A name or a path part is a few bytes, which a plain loop reads sooner than
/// a vector search is set up.
#[inline]
pub(crate) fn byte_find(text: &[u8], byte: u8) -> Option<usize> {
    if text.len() < 16 {
        return text.iter().position(|b| *b == byte);
    }
    memchr::memchr(byte, text)
}

/// The first index at which `needle` appears in `text`; an empty needle
/// appears at the start.
pub(crate) fn bytes_find(text: &[u8], needle: &[u8]) -> Option<usize> {
    match needle {
        [byte] => byte_find(text, *byte),
        _ => memchr::memmem::find(text, needle),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_contains(s: *const c_char, needle: *const c_char) -> i32 {
    ffi_entry!({
        if s.is_null() || needle.is_null() {
            return 0;
        }
        // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
        let s = unsafe { gos_str_arg_bytes(s) };
        // SAFETY: `needle` is a String argument from compiled code, null or a live string body for the whole call.
        let n = unsafe { gos_str_arg_bytes(needle) };
        i32::from(bytes_find(s, n).is_some())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_starts_with(s: *const c_char, prefix: *const c_char) -> i32 {
    ffi_entry!({
        if s.is_null() || prefix.is_null() {
            return 0;
        }
        // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
        let s = unsafe { gos_str_arg_bytes(s) };
        // SAFETY: `prefix` is a String argument from compiled code, null or a live string body for the whole call.
        let p = unsafe { gos_str_arg_bytes(prefix) };
        i32::from(s.starts_with(p))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_ends_with(s: *const c_char, suffix: *const c_char) -> i32 {
    ffi_entry!({
        if s.is_null() || suffix.is_null() {
            return 0;
        }
        // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
        let s = unsafe { gos_str_arg_bytes(s) };
        // SAFETY: `suffix` is a String argument from compiled code, null or a live string body for the whole call.
        let suf = unsafe { gos_str_arg_bytes(suffix) };
        i32::from(s.ends_with(suf))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_find(s: *const c_char, needle: *const c_char) -> i64 {
    ffi_entry!({
        if s.is_null() || needle.is_null() {
            return -1;
        }
        // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
        let s = unsafe { gos_str_arg_bytes(s) };
        // SAFETY: `needle` is a String argument from compiled code, null or a live string body for the whole call.
        let n = unsafe { gos_str_arg_bytes(needle) };
        let Some(at) = bytes_find(s, n) else {
            return -1;
        };
        // SAFETY: `s` is valid UTF-8 and `at` is where a match of the UTF-8 needle starts, a char
        // boundary.
        let prefix = unsafe { std::str::from_utf8_unchecked(&s[..at]) };
        prefix.chars().count() as i64
    })
}

/// `s.find(needle) -> Option<i64>` packed as a `*mut GosResult`
/// (`disc 0 = Some(idx)`, `disc 1 = None`). Wraps the raw i64
/// `gos_rt_str_find` return so cranelift's match-on-Option
/// lowering reads the right discriminant - the bare i64 form
/// produces a Value the SwitchInt path always treats as Some
/// because -1 doesn't correspond to either Some-disc (0) or
/// None-disc (1).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_find_opt(s: *const c_char, needle: *const c_char) -> i128 {
    ffi_entry!({
        // SAFETY: `s`, `needle` are this shim's arguments, live for the call (C-ABI contract) or
        // null, which `gos_rt_str_find` accepts.
        let idx = unsafe { gos_rt_str_find(s, needle) };
        if idx < 0 {
            gos_rt_result_new(1, 0)
        } else {
            gos_rt_result_new(0, idx)
        }
    })
}

/// An `Option<i64>` carrier for a text position.
fn position_option(index: Option<usize>) -> i128 {
    match index.and_then(|i| i64::try_from(i).ok()) {
        Some(i) => gos_rt_result_new(0, i),
        None => gos_rt_result_new(1, 0),
    }
}

/// `strings::byte_find(text, needle) -> Option<i64>`: the byte offset of the
/// first match.
///
/// # Safety
/// `s` and `needle` are null or live string bodies for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_byte_find(s: *const c_char, needle: *const c_char) -> i128 {
    ffi_entry!({
        // SAFETY: both are this shim's string arguments, null or live (C-ABI contract).
        let (text, needle) = unsafe { (gos_str_arg_text(s), gos_str_arg_text(needle)) };
        position_option(crate::codec::text::byte_find(text, needle))
    })
}

/// `strings::byte_rfind(text, needle) -> Option<i64>`: the byte offset of the
/// last match.
///
/// # Safety
/// `s` and `needle` are null or live string bodies for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_byte_rfind(s: *const c_char, needle: *const c_char) -> i128 {
    ffi_entry!({
        // SAFETY: both are this shim's string arguments, null or live (C-ABI contract).
        let (text, needle) = unsafe { (gos_str_arg_text(s), gos_str_arg_text(needle)) };
        position_option(crate::codec::text::byte_rfind(text, needle))
    })
}

/// `strings::byte_offset(text, char_index) -> Option<i64>`.
///
/// # Safety
/// `s` is null or a live string body for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_byte_offset(s: *const c_char, char_index: i64) -> i128 {
    ffi_entry!({
        // SAFETY: `s` is this shim's string argument, null or live (C-ABI contract).
        let text = unsafe { gos_str_arg_text(s) };
        position_option(
            usize::try_from(char_index)
                .ok()
                .and_then(|i| crate::codec::text::byte_offset(text, i)),
        )
    })
}

/// `strings::char_index(text, byte_offset) -> Option<i64>`.
///
/// # Safety
/// `s` is null or a live string body for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_char_index(s: *const c_char, byte_offset: i64) -> i128 {
    ffi_entry!({
        // SAFETY: `s` is this shim's string argument, null or live (C-ABI contract).
        let text = unsafe { gos_str_arg_text(s) };
        position_option(
            usize::try_from(byte_offset)
                .ok()
                .and_then(|i| crate::codec::text::char_index(text, i)),
        )
    })
}

/// `s.to_i64() -> Option<i64>` packed as `{disc, payload}` (`disc 0 =
/// Some`, `disc 1 = None`). Strict full-string parse, no trimming.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_to_i64_opt(s: *const c_char) -> i128 {
    ffi_entry!({
        if s.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
        match parse_i64_bytes(unsafe { gos_str_arg_bytes(s) }) {
            Some(n) => gos_rt_result_new(0, n),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// The bits of the 128-bit integer `s` spells in full (a `u128` when
/// `unsigned` is non-zero), or `None`.
///
/// # Safety
/// `s` is null or a live String body.
unsafe fn parse_wide_arg(s: *const c_char, unsigned: i64) -> Option<u128> {
    if s.is_null() {
        return None;
    }
    // SAFETY: `s` is non-null (checked above) and a live string body (this `unsafe fn`'s
    // contract).
    let text = std::str::from_utf8(unsafe { gos_str_arg_bytes(s) }).ok()?;
    if unsigned != 0 {
        text.parse::<u128>().ok()
    } else {
        text.parse::<i128>().ok().map(i128::cast_unsigned)
    }
}

/// 1 when `s` spells a 128-bit integer in full (a `u128` when `unsigned` is
/// non-zero), else 0: the arm `s.to_i128()` / `s.to_u128()` answers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_wide_valid(s: *const c_char, unsigned: i64) -> i64 {
    ffi_entry!({
        // SAFETY: `s` is a String argument from compiled code, null or a live string body.
        let parsed = unsafe { parse_wide_arg(s, unsigned) };
        i64::from(parsed.is_some())
    })
}

/// The 128-bit integer `s` spells in full (a `u128` when `unsigned` is
/// non-zero), or 0 when it spells none: the payload `s.to_i128()` /
/// `s.to_u128()` answers once [`gos_rt_str_wide_valid`] accepts it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_wide_bits(s: *const c_char, unsigned: i64) -> i128 {
    ffi_entry!({
        // SAFETY: `s` is a String argument from compiled code, null or a live string body.
        let parsed = unsafe { parse_wide_arg(s, unsigned) };
        parsed.unwrap_or(0).cast_signed()
    })
}

/// `str::parse::<i64>` over raw bytes: an optional `+` or `-`, then one or more
/// ASCII digits, with `None` on anything else or on overflow.
///
/// Every byte an integer accepts is ASCII, so the text needs no UTF-8 decoding
/// first: a byte outside ASCII fails the digit test exactly as its decoded
/// character fails `parse`.
pub(crate) fn parse_i64_bytes(bytes: &[u8]) -> Option<i64> {
    let (negative, digits) = match bytes {
        [b'-', rest @ ..] => (true, rest),
        [b'+', rest @ ..] => (false, rest),
        _ => (false, bytes),
    };
    if digits.is_empty() {
        return None;
    }
    let mut n: i64 = 0;
    for &b in digits {
        let d = i64::from(b.wrapping_sub(b'0'));
        if d > 9 {
            return None;
        }
        n = n.checked_mul(10)?;
        n = if negative {
            n.checked_sub(d)?
        } else {
            n.checked_add(d)?
        };
    }
    Some(n)
}

/// `s.to_f64() -> Option<f64>`: the Some payload carries the value's
/// bits (`gos_rt_result_new_f64`), read back by the f64 payload path.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_to_f64_opt(s: *const c_char) -> i128 {
    ffi_entry!({
        if s.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
        let text = unsafe { gos_str_arg_lossy(s) };
        match text.parse::<f64>() {
            Ok(f) => crate::c_abi::gos_rt_result_new_f64(0, f),
            Err(_) => gos_rt_result_new(1, 0),
        }
    })
}

/// `s.to_i8() -> Option<i8>`: strict full-string parse.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_to_i8_opt(s: *const c_char) -> i128 {
    ffi_entry!({
        if s.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `s` is a String argument from compiled code, a live string body for the whole call.
        let bytes = unsafe { gos_str_arg_bytes(s) };
        match std::str::from_utf8(bytes)
            .ok()
            .and_then(|text| text.parse::<i8>().ok())
        {
            Some(n) => gos_rt_result_new(0, i64::from(n)),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// `s.to_i16() -> Option<i16>`: strict full-string parse.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_to_i16_opt(s: *const c_char) -> i128 {
    ffi_entry!({
        if s.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `s` is a String argument from compiled code, a live string body for the whole call.
        let bytes = unsafe { gos_str_arg_bytes(s) };
        match std::str::from_utf8(bytes)
            .ok()
            .and_then(|text| text.parse::<i16>().ok())
        {
            Some(n) => gos_rt_result_new(0, i64::from(n)),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// `s.to_i32() -> Option<i32>`: strict full-string parse.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_to_i32_opt(s: *const c_char) -> i128 {
    ffi_entry!({
        if s.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `s` is a String argument from compiled code, a live string body for the whole call.
        let bytes = unsafe { gos_str_arg_bytes(s) };
        match std::str::from_utf8(bytes)
            .ok()
            .and_then(|text| text.parse::<i32>().ok())
        {
            Some(n) => gos_rt_result_new(0, i64::from(n)),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// `s.to_u8() -> Option<u8>`: strict full-string parse.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_to_u8_opt(s: *const c_char) -> i128 {
    ffi_entry!({
        if s.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `s` is a String argument from compiled code, a live string body for the whole call.
        let bytes = unsafe { gos_str_arg_bytes(s) };
        match std::str::from_utf8(bytes)
            .ok()
            .and_then(|text| text.parse::<u8>().ok())
        {
            Some(n) => gos_rt_result_new(0, i64::from(n)),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// `s.to_u16() -> Option<u16>`: strict full-string parse.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_to_u16_opt(s: *const c_char) -> i128 {
    ffi_entry!({
        if s.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `s` is a String argument from compiled code, a live string body for the whole call.
        let bytes = unsafe { gos_str_arg_bytes(s) };
        match std::str::from_utf8(bytes)
            .ok()
            .and_then(|text| text.parse::<u16>().ok())
        {
            Some(n) => gos_rt_result_new(0, i64::from(n)),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// `s.to_u32() -> Option<u32>`: strict full-string parse.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_to_u32_opt(s: *const c_char) -> i128 {
    ffi_entry!({
        if s.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `s` is a String argument from compiled code, a live string body for the whole call.
        let bytes = unsafe { gos_str_arg_bytes(s) };
        match std::str::from_utf8(bytes)
            .ok()
            .and_then(|text| text.parse::<u32>().ok())
        {
            Some(n) => gos_rt_result_new(0, i64::from(n)),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// `s.to_u64() -> Option<u64>`: strict full-string parse.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_to_u64_opt(s: *const c_char) -> i128 {
    ffi_entry!({
        if s.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `s` is a String argument from compiled code, a live string body for the whole call.
        let bytes = unsafe { gos_str_arg_bytes(s) };
        match std::str::from_utf8(bytes)
            .ok()
            .and_then(|text| text.parse::<u64>().ok())
        {
            Some(n) => gos_rt_result_new(0, n.cast_signed()),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// `s.to_f32() -> Option<f32>`: strict full-string parse.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_to_f32_opt(s: *const c_char) -> i128 {
    ffi_entry!({
        if s.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `s` is a String argument from compiled code, a live string body for the whole call.
        let bytes = unsafe { gos_str_arg_bytes(s) };
        match std::str::from_utf8(bytes)
            .ok()
            .and_then(crate::float_parse::parse_f32)
        {
            Some(n) => crate::c_abi::gos_rt_result_new_f64(0, f64::from(n)),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// `s.to_bool() -> Option<bool>`: accepts exactly `true` / `false`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_to_bool_opt(s: *const c_char) -> i128 {
    ffi_entry!({
        if s.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
        let text = unsafe { gos_str_arg_lossy(s) };
        match text.as_ref() {
            "true" => gos_rt_result_new(0, 1),
            "false" => gos_rt_result_new(0, 0),
            _ => gos_rt_result_new(1, 0),
        }
    })
}

/// `s.rfind(needle) -> Option<i64>` packed as a `*mut GosResult`
/// (`disc 0 = Some(idx)`, `disc 1 = None`). UTF-8 bytes are searched from
/// the right, then the match is reported as a Unicode scalar offset.
/// `str::rfind` semantics.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_rfind_opt(s: *const c_char, needle: *const c_char) -> i128 {
    ffi_entry!({
        if s.is_null() || needle.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
        let hay = unsafe { gos_str_arg_bytes(s) };
        // SAFETY: `needle` is a String argument from compiled code, null or a live string body for the whole call.
        let n = unsafe { gos_str_arg_bytes(needle) };
        if n.is_empty() {
            // SAFETY: `s` is this shim's string argument, null or live (C-ABI contract).
            return unsafe { gos_rt_result_new(0, typed_str_char_len(s) as i64) };
        }
        if hay.len() < n.len() {
            return gos_rt_result_new(1, 0);
        }
        let upper = hay.len() - n.len();
        for i in (0..=upper).rev() {
            if &hay[i..i + n.len()] == n {
                // SAFETY: `hay` is valid UTF-8 text and `i` is where a match of the UTF-8 needle
                // starts, a char boundary.
                let prefix = unsafe { std::str::from_utf8_unchecked(&hay[..i]) };
                return gos_rt_result_new(0, prefix.chars().count() as i64);
            }
        }
        gos_rt_result_new(1, 0)
    })
}

/// `s == t` for string operands. Compares byte-for-byte. NULL
/// pointers compare equal to empty strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_eq(a: *const c_char, b: *const c_char) -> bool {
    ffi_entry!({
        // SAFETY: `a` is a String argument from compiled code, null or a live string body for the whole call.
        unsafe { gos_str_arg_bytes(a) == gos_str_arg_bytes(b) }
    })
}

/// Lexicographic ordering of two C strings. Returns negative / zero /
/// positive like libc `strcmp`, but through Rust `Ord` so UTF-8 bytes
/// compare correctly. Used by the compiled tier for `a < b`, `a > b`,
/// etc. when both operands are `String` or `&String`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_compare(a: *const c_char, b: *const c_char) -> i32 {
    ffi_entry!({
        let a = if a.is_null() {
            b""
        } else {
            // SAFETY: `a` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_bytes(a) }
        };
        let b = if b.is_null() {
            b""
        } else {
            // SAFETY: `b` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_bytes(b) }
        };
        match a.cmp(b) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_replace(
    s: *const c_char,
    from: *const c_char,
    to: *const c_char,
) -> *mut c_char {
    ffi_entry!({
        let s = if s.is_null() {
            ""
        } else {
            // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_text(s) }
        };
        let f = if from.is_null() {
            ""
        } else {
            // SAFETY: `from` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_text(from) }
        };
        let t = if to.is_null() {
            ""
        } else {
            // SAFETY: `to` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_text(to) }
        };
        alloc_cstring(s.replace(f, t).as_bytes())
    })
}

/// `s.split_once(sep) -> Option<(String, String)>`. Returns a
/// `*mut GosResult` with `disc=0` holding a counted `(String, String)`
/// blob that owns both halves; `disc=1` for None
/// (separator not found, or null/empty input). Mirrors the
/// `find_opt` packing convention.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_split_once(s: *const c_char, sep: *const c_char) -> i128 {
    ffi_entry!({
        if s.is_null() || sep.is_null() {
            return gos_rt_result_new(1, 0);
        }
        let source = s;
        // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
        let s = unsafe { gos_str_arg_text(s) };
        // SAFETY: `sep` is a String argument from compiled code, null or a live string body for the whole call.
        let sep = unsafe { gos_str_arg_text(sep) };
        match s.split_once(sep) {
            None => gos_rt_result_new(1, 0),
            Some((a, b)) => {
                // SAFETY: `source` is this shim's live string argument, and `a` and `b`
                // windows of it.
                let words = unsafe {
                    [
                        alloc_slice_cstring(source, a.as_bytes()) as i64,
                        alloc_slice_cstring(source, b.as_bytes()) as i64,
                    ]
                };
                let pair =
                    crate::c_abi::rc::counted_words(&words, &crate::c_abi::rc::STRING_PAIR_META);
                gos_rt_result_new(0, pair as i64)
            }
        }
    })
}

/// `s.rsplit_once(sep) -> Option<(String, String)>`. Same shape as
/// `split_once` but anchored at the last occurrence of `sep`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_rsplit_once(s: *const c_char, sep: *const c_char) -> i128 {
    ffi_entry!({
        if s.is_null() || sep.is_null() {
            return gos_rt_result_new(1, 0);
        }
        let source = s;
        // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
        let s = unsafe { gos_str_arg_text(s) };
        // SAFETY: `sep` is a String argument from compiled code, null or a live string body for the whole call.
        let sep = unsafe { gos_str_arg_text(sep) };
        match s.rsplit_once(sep) {
            None => gos_rt_result_new(1, 0),
            Some((a, b)) => {
                // SAFETY: `source` is this shim's live string argument, and `a` and `b`
                // windows of it.
                let words = unsafe {
                    [
                        alloc_slice_cstring(source, a.as_bytes()) as i64,
                        alloc_slice_cstring(source, b.as_bytes()) as i64,
                    ]
                };
                let pair =
                    crate::c_abi::rc::counted_words(&words, &crate::c_abi::rc::STRING_PAIR_META);
                gos_rt_result_new(0, pair as i64)
            }
        }
    })
}

/// `s.count(needle) -> i64`. Counts non-overlapping occurrences.
/// Empty needle returns 0 (avoid the infinite "match between every
/// byte" that Rust's `matches("")` produces).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_count(s: *const c_char, needle: *const c_char) -> i64 {
    ffi_entry!({
        if s.is_null() || needle.is_null() {
            return 0;
        }
        // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
        let s = unsafe { gos_str_arg_text(s) };
        // SAFETY: `needle` is a String argument from compiled code, null or a live string body for the whole call.
        let n = unsafe { gos_str_arg_text(needle) };
        if n.is_empty() {
            return 0;
        }
        s.matches(n).count() as i64
    })
}

/// `s.strip_chars(cutset)` - trims any char in `cutset` from both
/// ends. Empty cutset is a no-op.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_strip_chars(
    s: *const c_char,
    cutset: *const c_char,
) -> *mut c_char {
    ffi_entry!({
        let s = if s.is_null() {
            ""
        } else {
            // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_text(s) }
        };
        let cutset = if cutset.is_null() {
            ""
        } else {
            // SAFETY: `cutset` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_text(cutset) }
        };
        if cutset.is_empty() {
            return alloc_cstring(s.as_bytes());
        }
        let pat: Vec<char> = cutset.chars().collect();
        alloc_cstring(s.trim_matches(pat.as_slice()).as_bytes())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_lstrip_chars(
    s: *const c_char,
    cutset: *const c_char,
) -> *mut c_char {
    ffi_entry!({
        let s = if s.is_null() {
            ""
        } else {
            // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_text(s) }
        };
        let cutset = if cutset.is_null() {
            ""
        } else {
            // SAFETY: `cutset` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_text(cutset) }
        };
        if cutset.is_empty() {
            return alloc_cstring(s.as_bytes());
        }
        let pat: Vec<char> = cutset.chars().collect();
        alloc_cstring(s.trim_start_matches(pat.as_slice()).as_bytes())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_rstrip_chars(
    s: *const c_char,
    cutset: *const c_char,
) -> *mut c_char {
    ffi_entry!({
        let s = if s.is_null() {
            ""
        } else {
            // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_text(s) }
        };
        let cutset = if cutset.is_null() {
            ""
        } else {
            // SAFETY: `cutset` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_text(cutset) }
        };
        if cutset.is_empty() {
            return alloc_cstring(s.as_bytes());
        }
        let pat: Vec<char> = cutset.chars().collect();
        alloc_cstring(s.trim_end_matches(pat.as_slice()).as_bytes())
    })
}

/// `s.zfill(width)` - pad with `'0'` on the left until at least
/// `width` characters wide.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_str_zfill(s: *const c_char, width: i64) -> *mut c_char {
    ffi_entry_passthrough!({
        let s = if s.is_null() {
            ""
        } else {
            // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_text(s) }
        };
        if width < 0 {
            crate::c_abi::panic::panic_text("strings::center: width must be non-negative");
        }
        if width == 0 {
            return alloc_cstring(s.as_bytes());
        }
        let cur = s.chars().count();
        let w = width as usize;
        if cur >= w {
            return alloc_cstring(s.as_bytes());
        }
        let mut out = String::with_capacity(w);
        for _ in 0..(w - cur) {
            out.push('0');
        }
        out.push_str(s);
        alloc_cstring(out.as_bytes())
    })
}

/// `s.center(width, pad_char)` - symmetric pad to `width`. Pads
/// with `' '` if `pad_char` is 0 (caller defaulted).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_center(
    s: *const c_char,
    width: i64,
    pad_char: i64,
) -> *mut c_char {
    ffi_entry!({
        let s = if s.is_null() {
            ""
        } else {
            // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_text(s) }
        };
        if width <= 0 {
            return alloc_cstring(s.as_bytes());
        }
        let cur = s.chars().count();
        let w = width as usize;
        if cur >= w {
            return alloc_cstring(s.as_bytes());
        }
        let pad = char::from_u32(pad_char as u32).unwrap_or(' ');
        let pad = if pad == '\0' { ' ' } else { pad };
        let total_pad = w - cur;
        let left_pad = total_pad / 2;
        let right_pad = total_pad - left_pad;
        let mut out = String::with_capacity(w * 4);
        for _ in 0..left_pad {
            out.push(pad);
        }
        out.push_str(s);
        for _ in 0..right_pad {
            out.push(pad);
        }
        alloc_cstring(out.as_bytes())
    })
}

/// `s.slice(start, end) -> Result<String, errors::Error>`. Byte offsets are
/// used, and mid-scalar bounds advance to the next UTF-8 boundary so a
/// successful result is always valid UTF-8. Result
/// payload pointers: `disc=0` → owned `*mut c_char`, `disc=1` →
/// `*mut GosError`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_slice(s: *const c_char, start: i64, end: i64) -> i128 {
    ffi_entry!({
        let byte_len = if s.is_null() {
            0usize
        } else {
            // SAFETY: `s` is this shim's argument, live for the call (C-ABI contract) or null,
            // which `typed_str_len` accepts.
            unsafe { typed_str_len(s) }
        };
        let len_bytes = byte_len as i64;
        if start < 0 || end < 0 || start > end || end > len_bytes {
            // The bounds are byte offsets, so the length they are checked
            // against is the byte length.
            let msg = format!("slice: range [{start}, {end}) out of bounds for length {len_bytes}");
            let err = crate::c_abi::errors::error_new_from_bytes(msg.as_bytes());
            return gos_rt_result_new(1, err as i64);
        }
        let bytes: &[u8] = if s.is_null() {
            &[]
        } else {
            // SAFETY: `s` is non-null (checked above) and its first `byte_len` bytes are its
            // content.
            unsafe { std::slice::from_raw_parts(s.cast::<u8>(), byte_len) }
        };
        // SAFETY: `s` is this shim's string argument, null or live (C-ABI contract).
        let lo = unsafe { typed_str_next_char_boundary(s, start as usize) }.unwrap_or(byte_len);
        // SAFETY: `s` is this shim's string argument, null or live (C-ABI contract).
        let hi = unsafe { typed_str_next_char_boundary(s, end as usize) }.unwrap_or(byte_len);
        gos_rt_result_new(0, alloc_cstring(&bytes[lo..hi]) as i64)
    })
}

/// Splits `s` on every occurrence of `sep` and returns a fresh
/// `*mut GosVec` of c-string pointers. Mirrors Rust's `str::split`
/// (and `gossamer_std::strings::split`): an empty separator yields
/// an empty leading field, one field per character, and an empty
/// trailing field. Each split slice gets its own heap-allocated
/// nul-terminated copy so the caller can hold them past the
/// underlying string's lifetime.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_split(s: *const c_char, sep: *const c_char) -> *mut GosVec {
    ffi_entry!({
        let source = s;
        let s = if s.is_null() {
            ""
        } else {
            // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_text(s) }
        };
        let sep = if sep.is_null() {
            ""
        } else {
            // SAFETY: `sep` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_text(sep) }
        };
        let pieces: Vec<&str> = gossamer_core::text::split_pieces(s, sep).collect();
        // SAFETY: `source` is this shim's live string argument, and each piece a window of it.
        let parts = unsafe { alloc_slice_pieces(source, &pieces) };
        // STRING-typed: the vec owns the pieces, so `gos_rt_vec_free`
        // reclaims them even when a consumer loop breaks early.
        super::strings::str_vec_from_words(&parts)
    })
}

/// `strings::join(parts, sep) -> String`. Joins the c-string
/// pointers held in `parts` (a `*mut GosVec` of `*mut c_char`)
/// with `sep` between each pair. Empty Vec yields `""`. Null
/// element pointers contribute the empty string for that slot.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_strings_join(
    parts: *const GosVec,
    sep: *const c_char,
) -> *mut c_char {
    ffi_entry!({
        if parts.is_null() {
            return alloc_cstring(b"");
        }
        // SAFETY: `parts` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*parts };
        let sep_str = if sep.is_null() {
            ""
        } else {
            // SAFETY: `sep` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_text(sep) }
        };
        let len = vec.len.max(0) as usize;
        let mut out = String::new();
        for i in 0..len {
            if i > 0 {
                out.push_str(sep_str);
            }
            // SAFETY: `i` is below the vec's length, so the element lies inside its buffer.
            let p = unsafe { vec.ptr.add(i * (vec.elem_bytes as usize)) };
            // Each element is a `*const c_char` stored as i64 in the
            // Vec slot (matches `gos_rt_str_split` / `gos_rt_str_lines`
            // packing).
            // SAFETY: `p` addresses one 8-byte element.
            let elem_ptr = unsafe { (p as *const i64).read_unaligned() } as *const c_char;
            if !elem_ptr.is_null() {
                // SAFETY: a non-null element of a `String` vec is a live string body.
                let s = unsafe { gos_str_arg_text(elem_ptr) };
                out.push_str(s);
            }
        }
        alloc_cstring(out.as_bytes())
    })
}

/// Reads element `i` of a scalar Vec as the word its element type carries,
/// at the width and signedness the header records.
unsafe fn vec_scalar_word(vec: &GosVec, i: usize) -> i64 {
    // SAFETY: this `unsafe fn`'s caller passes `i` below the vec's length.
    unsafe { crate::c_abi::vec::vec_elem_load_i64(vec, i as i64) }
}

/// `xs.join(sep)` for an integer-element Vec: Display-render each
/// element, joined by `sep`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_join_i64(v: *const GosVec, sep: *const c_char) -> *mut c_char {
    ffi_entry!({
        if v.is_null() {
            return alloc_cstring(b"");
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        let sep_str = if sep.is_null() {
            ""
        } else {
            // SAFETY: `sep` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_text(sep) }
        };
        let len = vec.len.max(0) as usize;
        let mut out = String::new();
        for i in 0..len {
            if i > 0 {
                out.push_str(sep_str);
            }
            // SAFETY: `i` is below the vec's length.
            let n = unsafe { vec_scalar_word(vec, i) };
            out.push_str(&format!("{n}"));
        }
        alloc_cstring(out.as_bytes())
    })
}

/// `xs.join(sep)` for an f64-element Vec.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_join_f64(v: *const GosVec, sep: *const c_char) -> *mut c_char {
    ffi_entry!({
        // SAFETY: `v` and `sep` are this shim's arguments, each null or live (C-ABI contract).
        unsafe { join_float_elements(v, sep, |f, out| out.push_str(&format!("{f}"))) }
    })
}

/// `xs.join(sep)` for an f32-element Vec, each element in the digits of its
/// single-precision value.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_join_f32(v: *const GosVec, sep: *const c_char) -> *mut c_char {
    ffi_entry!({
        // SAFETY: `v` and `sep` are this shim's arguments, each null or live (C-ABI contract).
        unsafe {
            join_float_elements(v, sep, |f, out| {
                out.push_str(&crate::builtins::format_f32(f));
            })
        }
    })
}

/// Joins a float-element Vec's elements, each written by `render`.
unsafe fn join_float_elements(
    v: *const GosVec,
    sep: *const c_char,
    render: impl Fn(f64, &mut String),
) -> *mut c_char {
    if v.is_null() {
        return alloc_cstring(b"");
    }
    // SAFETY: `v` is non-null (checked above), and this `unsafe fn`'s caller passes a live `Vec`.
    let vec = unsafe { &*v };
    let sep_str = if sep.is_null() {
        ""
    } else {
        // SAFETY: this `unsafe fn`'s caller passes `sep` live or null, which `gos_str_arg_text`
        // accepts.
        unsafe { gos_str_arg_text(sep) }
    };
    let len = vec.len.max(0) as usize;
    let mut out = String::new();
    for i in 0..len {
        if i > 0 {
            out.push_str(sep_str);
        }
        // SAFETY: `i` is below the vec's length.
        let bits = unsafe { vec_scalar_word(vec, i) };
        render(f64::from_bits(bits as u64), &mut out);
    }
    alloc_cstring(out.as_bytes())
}

/// `xs.join(sep)` for a bool-element Vec.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_join_bool(v: *const GosVec, sep: *const c_char) -> *mut c_char {
    ffi_entry!({
        if v.is_null() {
            return alloc_cstring(b"");
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        let sep_str = if sep.is_null() {
            ""
        } else {
            // SAFETY: `sep` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_text(sep) }
        };
        let len = vec.len.max(0) as usize;
        let mut out = String::new();
        for i in 0..len {
            if i > 0 {
                out.push_str(sep_str);
            }
            // SAFETY: `i` is below the vec's length.
            let raw = unsafe { vec_scalar_word(vec, i) };
            out.push_str(if raw & 1 != 0 { "true" } else { "false" });
        }
        alloc_cstring(out.as_bytes())
    })
}

/// `xs.join(sep)` for a char-element Vec.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_join_char(v: *const GosVec, sep: *const c_char) -> *mut c_char {
    ffi_entry!({
        if v.is_null() {
            return alloc_cstring(b"");
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        let sep_str = if sep.is_null() {
            ""
        } else {
            // SAFETY: `sep` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_text(sep) }
        };
        let len = vec.len.max(0) as usize;
        let mut out = String::new();
        for i in 0..len {
            if i > 0 {
                out.push_str(sep_str);
            }
            // SAFETY: `i` is below the vec's length.
            let raw = unsafe { vec_scalar_word(vec, i) };
            let ch = char::from_u32(raw as u32).unwrap_or('\u{FFFD}');
            out.push(ch);
        }
        alloc_cstring(out.as_bytes())
    })
}

/// Splits `s` on `\n` and returns a fresh `*mut GosVec` of
/// c-string pointers, one per line. Trailing empty lines
/// (from `"a\nb\n"`) are dropped to mirror Rust's `lines()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_lines(s: *const c_char) -> *mut GosVec {
    ffi_entry!({
        let source = s;
        let s = if s.is_null() {
            ""
        } else {
            // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_text(s) }
        };
        let parts: Vec<*mut c_char> = s
            .lines()
            // SAFETY: `source` is this shim's live string argument, and each line a window of it.
            .map(|l| unsafe { alloc_slice_cstring(source, l.as_bytes()) })
            .collect();
        // STRING-typed - same ownership contract as `gos_rt_str_split`.
        let vec = {
            crate::c_abi::vec::gos_rt_vec_with_capacity_typed(
                8,
                parts.len() as i64,
                crate::c_abi::vec::vec_elem_kind::STRING,
            )
        };
        for p in &parts {
            let pv = *p as i64;
            // SAFETY: `vec` is the live vec made above, and `pv` one 8-byte element.
            unsafe {
                gos_rt_vec_push(vec, std::ptr::addr_of!(pv).cast::<u8>());
            }
        }
        vec
    })
}

/// Append a Unicode codepoint to `s`, consuming the caller's reference and
/// returning the updated string. A uniquely owned growable string is mutated
/// in place when it has capacity; otherwise the shared or exhausted buffer is
/// replaced through the same copy-on-write growth path as `push_str`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_push_char(s: *const c_char, c: i32) -> *mut c_char {
    ffi_entry!({
        let ch = char::from_u32(c as u32).unwrap_or('\u{FFFD}');
        let mut encoded = [0u8; 4];
        let bytes = ch.encode_utf8(&mut encoded).as_bytes();
        // SAFETY: `s` is this shim's accumulator argument, null or a share it hands on (C-ABI
        // contract).
        unsafe { gos_rt_str_append_bytes(s, bytes.as_ptr(), bytes.len() as i64) }
    })
}

/// Append a byte as its Unicode codepoint, consuming the caller's reference
/// with the same in-place/copy-on-write contract as [`gos_rt_str_push_char`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_push_byte(s: *const c_char, b: i32) -> *mut c_char {
    ffi_entry!({
        let ch = char::from(b as u8);
        let mut encoded = [0u8; 2];
        let bytes = ch.encode_utf8(&mut encoded).as_bytes();
        // SAFETY: `s` is this shim's accumulator argument, null or a share it hands on (C-ABI
        // contract).
        unsafe { gos_rt_str_append_bytes(s, bytes.as_ptr(), bytes.len() as i64) }
    })
}

/// Returns `s` repeated `n` times. Rust's `String::repeat`
/// semantics: `n=0` returns the empty string, `n=1` returns a
/// fresh copy.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_str_repeat(s: *const c_char, n: i64) -> *mut c_char {
    ffi_entry_passthrough!({
        let s = if s.is_null() {
            ""
        } else {
            // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { gos_str_arg_text(s) }
        };
        if n < 0 {
            crate::c_abi::panic::panic_text("strings::repeat: count must be non-negative");
        }
        let n = n as usize;
        let Some(bytes) = s.len().checked_mul(n) else {
            crate::c_abi::panic::panic_text("string repeat capacity overflow");
        };
        if crate::memory_limit::exceeds_commit_limit(bytes as u128) {
            crate::c_abi::panic::out_of_memory(bytes);
        }
        alloc_cstring(s.repeat(n).as_bytes())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_parse_i64(s: *const c_char, ok_out: *mut i32) -> i64 {
    ffi_entry!({
        if s.is_null() {
            if !ok_out.is_null() {
                // SAFETY: `ok_out` is non-null (checked above) and this shim's out-slot (C-ABI
                // contract).
                unsafe { *ok_out = 0 };
            }
            return 0;
        }
        // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
        let text = unsafe { gos_str_arg_text(s) }.trim();
        if let Ok(n) = text.parse::<i64>() {
            if !ok_out.is_null() {
                // SAFETY: `ok_out` is non-null (checked above) and this shim's out-slot (C-ABI
                // contract).
                unsafe { *ok_out = 1 };
            }
            n
        } else {
            if !ok_out.is_null() {
                // SAFETY: `ok_out` is non-null (checked above) and this shim's out-slot (C-ABI
                // contract).
                unsafe { *ok_out = 0 };
            }
            0
        }
    })
}

/// `text.parse::<i64>()` returning a `Result<i64, errors::Error>`.
/// Err payload is a `*mut GosError` so user code can call
/// `e.message()` directly without `map_err`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_parse_i64_result(s: *const c_char) -> i128 {
    ffi_entry!({
        if s.is_null() {
            let err = crate::c_abi::errors::error_new_from_bytes(b"parse: null input");
            return gos_rt_result_new(1, err as i64);
        }
        // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
        let text = unsafe { gos_str_arg_text(s) }.trim();
        if let Ok(n) = text.parse::<i64>() {
            gos_rt_result_new(0, n)
        } else {
            let msg = format!(
                "unexpected byte 0x{:x} at 1:1",
                text.as_bytes().first().copied().unwrap_or(0)
            );
            let err = crate::c_abi::errors::error_new_from_bytes(msg.as_bytes());
            gos_rt_result_new(1, err as i64)
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_parse_f64(s: *const c_char, ok_out: *mut i32) -> f64 {
    ffi_entry!({
        if s.is_null() {
            if !ok_out.is_null() {
                // SAFETY: `ok_out` is non-null (checked above) and this shim's out-slot (C-ABI
                // contract).
                unsafe { *ok_out = 0 };
            }
            return 0.0;
        }
        // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
        let text = unsafe { gos_str_arg_text(s) }.trim();
        if let Ok(x) = text.parse::<f64>() {
            if !ok_out.is_null() {
                // SAFETY: `ok_out` is non-null (checked above) and this shim's out-slot (C-ABI
                // contract).
                unsafe { *ok_out = 1 };
            }
            x
        } else {
            if !ok_out.is_null() {
                // SAFETY: `ok_out` is non-null (checked above) and this shim's out-slot (C-ABI
                // contract).
                unsafe { *ok_out = 0 };
            }
            0.0
        }
    })
}

/// The decimal text of an `i128` passed as its low and high words.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_i128_to_str(low: i64, high: i64) -> *mut c_char {
    ffi_entry!({
        let bits = super::concat::wide_from_words(low.cast_unsigned(), high.cast_unsigned());
        alloc_cstring(bits.cast_signed().to_string().as_bytes())
    })
}

/// The decimal text of a `u128` passed as its low and high words.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_u128_to_str(low: i64, high: i64) -> *mut c_char {
    ffi_entry!({
        let bits = super::concat::wide_from_words(low.cast_unsigned(), high.cast_unsigned());
        alloc_cstring(bits.to_string().as_bytes())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_i64_to_str(n: i64) -> *mut c_char {
    ffi_entry!({
        let mut digits = [0u8; 20];
        alloc_cstring(i64_digits(n, &mut digits))
    })
}

/// The decimal text of `n`, written into `out` and answered as the filled
/// part. The widest `i64` is 20 bytes with its sign, so the caller's buffer
/// is always large enough and the number reaches its string in one
/// allocation rather than through a `String` that is then copied.
fn i64_digits(n: i64, out: &mut [u8; 20]) -> &[u8] {
    if n == 0 {
        out[0] = b'0';
        return &out[..1];
    }
    // Negating in the unsigned domain so `i64::MIN` has a magnitude.
    let negative = n < 0;
    let mut magnitude = n.unsigned_abs();
    let mut end = out.len();
    while magnitude > 0 {
        end -= 1;
        out[end] = b'0' + (magnitude % 10) as u8;
        magnitude /= 10;
    }
    if negative {
        end -= 1;
        out[end] = b'-';
    }
    &out[end..]
}

/// Stringifies an *unsigned* 64-bit integer. Distinct from
/// `gos_rt_i64_to_str` so values `>= 2^63` print as their true
/// magnitude rather than a leading-`-` two's-complement view.
/// Used by the cranelift + LLVM lowerers when the source TyKind
/// resolves to `u8/u16/u32/u64/u128/usize`.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_u64_to_str(n: u64) -> *mut c_char {
    ffi_entry!({ alloc_cstring(n.to_string().as_bytes()) })
}

/// `x.to_string()` for an `f64`: [`crate::builtins::f64_display`]'s text in
/// one allocation. Nothing here can unwind, so it carries no panic guard.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_f64_to_str(x: f64) -> *mut c_char {
    let mut text = crate::builtins::FloatText::new();
    alloc_ascii_cstring(crate::builtins::f64_display(x, &mut text))
}

/// `x.to_string()` for an `f32`: the shortest digits that read back as the
/// single-precision value its double-width slot holds.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_f32_to_str(x: f64) -> *mut c_char {
    ffi_entry!({ alloc_cstring(crate::builtins::format_f32(x).as_bytes()) })
}

/// `{:?}` of an `f32`: [`gos_rt_f32_to_str`]'s digits, keeping a fractional
/// part or an exponent so the text reads back as a float.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_f32_debug_to_str(x: f64) -> *mut c_char {
    ffi_entry!({ alloc_cstring(crate::builtins::format_f32_debug(x).as_bytes()) })
}

/// Stringifies an `f64` with `prec` fractional digits - the runtime
/// side of `format!("{:.N}", x)`. Routes through the Rust standard
/// library's float formatter so rounding matches the interpreter's
/// `{:.N}` Display output bit-for-bit. Very large `prec` is clamped
/// to a sane upper bound to keep the allocation bounded.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn gos_rt_f64_prec_to_str(x: f64, prec: i64) -> *mut c_char {
    ffi_entry_passthrough!({
        if prec < 0 {
            crate::c_abi::panic::panic_text("__fmt_prec: precision must be non-negative");
        }
        let prec = prec.min(64) as usize;
        alloc_cstring(format!("{x:.prec$}").as_bytes())
    })
}

/// An integer's exact digits for a `{:.N}` spec: `prec` zeros after the
/// point, so the digits never pass through a float.
fn integer_prec_text(digits: String, prec: i64) -> *mut c_char {
    if prec < 0 {
        crate::c_abi::panic::panic_text("__fmt_prec: precision must be non-negative");
    }
    let zeros = prec.min(64) as usize;
    let mut text = digits;
    if zeros > 0 {
        text.push('.');
        text.extend(std::iter::repeat_n('0', zeros));
    }
    alloc_cstring(text.as_bytes())
}

/// `{x:.N}` of a signed integer up to 64 bits.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn gos_rt_i64_prec_to_str(x: i64, prec: i64) -> *mut c_char {
    ffi_entry_passthrough!({ integer_prec_text(x.to_string(), prec) })
}

/// `{x:.N}` of an unsigned integer up to 64 bits, passed as its bits.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn gos_rt_u64_prec_to_str(x: i64, prec: i64) -> *mut c_char {
    ffi_entry_passthrough!({ integer_prec_text(x.cast_unsigned().to_string(), prec) })
}

/// `{x:.N}` of an `i128`, passed as its low and high words.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn gos_rt_i128_prec_to_str(low: i64, high: i64, prec: i64) -> *mut c_char {
    ffi_entry_passthrough!({
        let bits = super::concat::wide_from_words(low.cast_unsigned(), high.cast_unsigned());
        integer_prec_text(bits.cast_signed().to_string(), prec)
    })
}

/// `{x:.N}` of a `u128`, passed as its low and high words.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn gos_rt_u128_prec_to_str(low: i64, high: i64, prec: i64) -> *mut c_char {
    ffi_entry_passthrough!({
        let bits = super::concat::wide_from_words(low.cast_unsigned(), high.cast_unsigned());
        integer_prec_text(bits.to_string(), prec)
    })
}

/// Truncates `s` to its first `prec` Unicode scalars, which is what a
/// `{:.N}` spec asks of text: precision bounds how much of a value is
/// shown, and a string's length is counted in scalars everywhere else.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_str_prec_to_str(s: *const c_char, prec: i64) -> *mut c_char {
    ffi_entry_passthrough!({
        if prec < 0 {
            crate::c_abi::panic::panic_text("__fmt_prec: precision must be non-negative");
        }
        // SAFETY: `s` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `typed_str_bytes` accepts.
        let bytes = unsafe { typed_str_bytes(s) };
        let text = String::from_utf8_lossy(bytes);
        let taken: String = text.chars().take(prec as usize).collect();
        alloc_cstring(taken.as_bytes())
    })
}

/// `s.push_utf8(buf, start, end) -> bool` - appends the `[start, end)` byte
/// window of `buf` to `s` when that window is valid UTF-8.
///
/// The window is appended in place through the growable-string path, so
/// rendering text out of a byte buffer costs neither an intermediate `Vec`
/// nor an intermediate `String`. An out-of-range or non-UTF-8 window appends
/// nothing.
///
/// Answers a two-word carrier: `Ok` when the window was appended, `Err` when
/// it was not, and the payload is the string pointer the receiver takes on
/// either way.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_push_utf8(
    s: *const c_char,
    buf: *const crate::c_abi::vec::GosVec,
    start: i64,
    end: i64,
) -> i128 {
    // An ASCII window is valid UTF-8 and keeps an ASCII builder's index, so
    // it is appended with one scan and one copy ahead of the general path.
    // SAFETY: `buf` is this shim's byte vec argument, null or live (C-ABI contract).
    if let Some(window) = unsafe { packed_byte_window(buf, start, end) }
        && window.is_ascii()
        // SAFETY: `s` is this shim's accumulator argument, null or live (C-ABI contract).
        && unsafe { append_ascii_in_place(s, &[window]) }
    {
        return crate::c_abi::result::gos_rt_result_new(0, s as i64);
    }
    ffi_entry!({
        let unchanged =
            |ok: bool| crate::c_abi::result::gos_rt_result_new(i64::from(!ok), s as i64);
        if buf.is_null() || start < 0 || end < start {
            return unchanged(false);
        }
        let (lo, hi) = (start as usize, end as usize);
        // A packed buffer is read where it lies; a buffer whose slots are
        // wider than a byte has its window gathered - the window, not the
        // buffer, so appending a record out of a large file costs the record.
        // SAFETY: `buf` is this shim's byte vec argument, null or live (C-ABI contract).
        let Some(bytes) = (unsafe { crate::c_abi::vec::vec_bytes_window(buf, lo, hi) }) else {
            return unchanged(false);
        };
        if lo == hi {
            return unchanged(true);
        }
        let window = &bytes[..];
        if std::str::from_utf8(window).is_err() {
            return unchanged(false);
        }
        // SAFETY: `s` is this shim's accumulator argument, null or a share it hands on (C-ABI
        // contract).
        let appended = unsafe { gos_rt_str_append_bytes(s, window.as_ptr(), (hi - lo) as i64) };
        crate::c_abi::result::gos_rt_result_new(0, appended as i64)
    })
}

/// Appends `parts`, in order, onto growable string `acc` in one reservation
/// and answers the (possibly reallocated) accumulator. `ascii` says the caller
/// has proven every part ASCII, which spares the character index a scan.
///
/// # Safety
/// `acc` is a live Gossamer string the caller owns and hands over, as for
/// [`gos_rt_str_append_bytes`].
pub(crate) unsafe fn str_append_parts(
    acc: *const c_char,
    parts: &[&[u8]],
    ascii: bool,
) -> *mut c_char {
    let added: usize = parts.iter().map(|p| p.len()).sum();
    if added == 0 {
        // SAFETY: this `unsafe fn`'s caller passes `acc` null or a share it hands on.
        return unsafe { concat_with_empty(acc) };
    }
    // SAFETY: this `unsafe fn`'s caller passes `acc` null or live, which the probe accepts.
    if unsafe { is_typed_builder(acc) } {
        // SAFETY: `acc` is a typed builder (checked above), so its 13-byte header of count,
        // capacity, length, and tag precedes the body.
        let hdr = unsafe { acc.cast::<u8>().sub(13) };
        // SAFETY: `hdr` addresses the header's count word.
        let rc = unsafe { str_count(hdr) };
        let cap =
            // SAFETY: `hdr` addresses the header's capacity bytes.
            u32::from_le_bytes(unsafe { [*hdr.add(4), *hdr.add(5), *hdr.add(6), *hdr.add(7)] })
                as usize;
        let len_a =
            // SAFETY: `hdr` addresses the header's length bytes.
            u32::from_le_bytes(unsafe { [*hdr.add(8), *hdr.add(9), *hdr.add(10), *hdr.add(11)] })
                as usize;
        if len_a + added <= cap && rc == 1 {
            // SAFETY: the builder is solely owned, and its content, terminator,
            // and index footer all lie within the `cap` checked above.
            unsafe {
                let dst = acc.cast_mut().cast::<u8>().add(len_a);
                let mut at = 0;
                for part in parts {
                    copy_small_bytes(part.as_ptr(), dst.add(at), part.len());
                    at += part.len();
                }
                *dst.add(added) = 0;
                std::ptr::copy_nonoverlapping(
                    ((len_a + added) as u32).to_le_bytes().as_ptr(),
                    hdr.cast_mut().add(8),
                    4,
                );
                let footer = acc.cast::<u8>().add(cap + 1).cast::<u32>();
                if !(ascii && footer.read_unaligned() == STR_INDEX_ASCII) {
                    let written = std::slice::from_raw_parts(dst, added);
                    extend_str_index(acc.cast_mut(), len_a, written, cap);
                }
            }
            return acc.cast_mut();
        }
        let new_cap = ((len_a + added) * 2).max(64);
        if rc == 1 {
            // SAFETY: `acc` is a solely held builder of capacity `cap` and
            // length `len_a` that `parts` overflow; this call owns its share.
            let grown = unsafe { grow_large_builder(acc, len_a, cap, parts, new_cap) };
            if let Some(grown) = grown {
                return grown;
            }
        }
        // SAFETY: `acc`'s first `len_a` bytes are its content.
        let a_content = unsafe { std::slice::from_raw_parts(acc.cast::<u8>(), len_a) };
        let mut all: Vec<&[u8]> = Vec::with_capacity(parts.len() + 1);
        all.push(a_content);
        all.extend_from_slice(parts);
        let result = alloc_growable(&all, new_cap);
        // SAFETY: `acc` arrived as a consuming accumulator, so this call owns the share it
        // releases.
        unsafe { gos_rt_str_free(acc.cast_mut()) };
        return result;
    }
    // SAFETY: this `unsafe fn`'s caller passes `acc` live or null, which `gos_str_arg_bytes`
    // accepts.
    let a_bytes: &[u8] = unsafe { gos_str_arg_bytes(acc) };
    let force_heap = crate::c_abi::rc::in_region_arena(acc.cast())
        || parts
            .iter()
            .any(|p| crate::c_abi::rc::in_region_arena(p.as_ptr()));
    let mut all: Vec<&[u8]> = Vec::with_capacity(parts.len() + 1);
    all.push(a_bytes);
    all.extend_from_slice(parts);
    let result = alloc_growable_forced(&all, ((a_bytes.len() + added) * 2).max(64), force_heap);
    if is_managed_string(acc) {
        // SAFETY: `acc` arrived as a consuming accumulator, so this call owns the share it
        // releases.
        unsafe { gos_rt_str_free(acc.cast_mut()) };
    }
    result
}

/// Stringifies a bool (passed as i32: nonzero = true). Used by
/// codegen to assemble multi-arg panic / format-style messages.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_bool_to_str(b: i32) -> *mut c_char {
    ffi_entry!({ alloc_cstring(if b == 0 { b"false" } else { b"true" }) })
}

/// Stringifies a char (passed as i32 Unicode scalar) into a freshly
/// heap-allocated UTF-8 c-string. Invalid scalars (surrogates,
/// > U+10FFFF) render as `\u{FFFD}` (REPLACEMENT CHARACTER).
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_char_to_str(c: i32) -> *mut c_char {
    ffi_entry!({
        if let Some(literal) = u8::try_from(c).ok().and_then(ascii_string) {
            return literal;
        }
        let scalar = u32::try_from(c)
            .ok()
            .and_then(char::from_u32)
            .unwrap_or('\u{FFFD}');
        let mut buf = [0u8; 4];
        let s = scalar.encode_utf8(&mut buf);
        alloc_cstring(s.as_bytes())
    })
}

/// Where a literal's body starts in its blob: past the owner record, an
/// unused word, the capacity, the length, and the tag.
const STATIC_BODY_AT: usize = 29;

/// The static one-character string holding `byte`, when it is ASCII.
fn ascii_string(byte: u8) -> Option<*mut c_char> {
    let blob = ASCII_STRINGS.0.get(usize::from(byte))?;
    // A static body is never written: every path that grows or releases a
    // string copies or skips one, as it does a literal.
    Some(
        blob.as_ptr()
            .wrapping_add(STATIC_BODY_AT)
            .cast::<c_char>()
            .cast_mut(),
    )
}

/// The static empty string, laid out as the compiler lays out `""`, so text
/// with nothing in it costs no allocation.
pub(crate) fn empty_string() -> *mut c_char {
    EMPTY_STRING
        .0
        .as_ptr()
        .wrapping_add(STATIC_BODY_AT)
        .cast::<c_char>()
        .cast_mut()
}

#[repr(C, align(8))]
struct EmptyString([u8; STATIC_CHAR_BLOB]);

static EMPTY_STRING: EmptyString = EmptyString(empty_string_blob());

const fn empty_string_blob() -> [u8; STATIC_CHAR_BLOB] {
    let mut blob = [0u8; STATIC_CHAR_BLOB];
    blob[0] = 1;
    blob[2] = 2;
    blob[4] = 3;
    let tag = (STATIC_BODY_AT as i64 + gossamer_abi::string_layout::TAG_OFFSET) as usize;
    blob[tag] = STR_STATIC_TAG;
    let index = gossamer_abi::string_layout::INDEX_ASCII.to_le_bytes();
    let footer = STATIC_BODY_AT + 1;
    blob[footer] = index[0];
    blob[footer + 1] = index[1];
    blob[footer + 2] = index[2];
    blob[footer + 3] = index[3];
    blob
}

/// Bytes of one single-character literal blob.
const STATIC_CHAR_BLOB: usize = 40;

/// Every one-character ASCII string, laid out as the compiler lays out a
/// string literal, so turning an ASCII `char` into a `String` hands out one of
/// these and allocates nothing. Eight-aligned blobs put each body at an
/// address congruent to 5, as every typed body is.
#[repr(C, align(8))]
struct AsciiStrings([[u8; STATIC_CHAR_BLOB]; 128]);

static ASCII_STRINGS: AsciiStrings = AsciiStrings(ascii_string_blobs());

const fn ascii_string_blobs() -> [[u8; STATIC_CHAR_BLOB]; 128] {
    let mut blobs = [[0u8; STATIC_CHAR_BLOB]; 128];
    let mut c = 0;
    while c < 128 {
        let blob = &mut blobs[c];
        // The owner record a literal carries: ABI version 1, kind 2,
        // destructor 3.
        blob[0] = 1;
        blob[2] = 2;
        blob[4] = 3;
        let cap = (STATIC_BODY_AT as i64 + gossamer_abi::string_layout::CAP_OFFSET) as usize;
        let len = (STATIC_BODY_AT as i64 + gossamer_abi::string_layout::LEN_OFFSET) as usize;
        let tag = (STATIC_BODY_AT as i64 + gossamer_abi::string_layout::TAG_OFFSET) as usize;
        blob[cap] = 1;
        blob[len] = 1;
        blob[tag] = STR_STATIC_TAG;
        blob[STATIC_BODY_AT] = c as u8;
        let index = gossamer_abi::string_layout::INDEX_ASCII.to_le_bytes();
        let footer = STATIC_BODY_AT + 2;
        blob[footer] = index[0];
        blob[footer + 1] = index[1];
        blob[footer + 2] = index[2];
        blob[footer + 3] = index[3];
        c += 1;
    }
    blobs
}

// Static words serve the HTTP client, which wasm builds leave out.
/// The longest word a static word blob holds.
#[cfg(not(target_arch = "wasm32"))]
const STATIC_WORD_MAX: usize = 7;

/// Bytes of one static word blob: the header, the word, its NUL, and the
/// four-byte footer, rounded up to the eight-byte alignment.
#[cfg(not(target_arch = "wasm32"))]
const STATIC_WORD_BLOB: usize = 48;

/// A short ASCII word laid out as the compiler lays out a string literal.
#[cfg(not(target_arch = "wasm32"))]
#[repr(C, align(8))]
struct StaticWord([u8; STATIC_WORD_BLOB]);

#[cfg(not(target_arch = "wasm32"))]
const fn static_word_blob(word: &[u8]) -> StaticWord {
    let mut blob = [0u8; STATIC_WORD_BLOB];
    // The owner record a literal carries: ABI version 1, kind 2,
    // destructor 3.
    blob[0] = 1;
    blob[2] = 2;
    blob[4] = 3;
    let cap = (STATIC_BODY_AT as i64 + gossamer_abi::string_layout::CAP_OFFSET) as usize;
    let len = (STATIC_BODY_AT as i64 + gossamer_abi::string_layout::LEN_OFFSET) as usize;
    let tag = (STATIC_BODY_AT as i64 + gossamer_abi::string_layout::TAG_OFFSET) as usize;
    assert!(word.len() <= STATIC_WORD_MAX);
    blob[cap] = word.len() as u8;
    blob[len] = word.len() as u8;
    blob[tag] = STR_STATIC_TAG;
    let mut i = 0;
    while i < word.len() {
        blob[STATIC_BODY_AT + i] = word[i];
        i += 1;
    }
    let index = gossamer_abi::string_layout::INDEX_ASCII.to_le_bytes();
    let footer = STATIC_BODY_AT + word.len() + 1;
    blob[footer] = index[0];
    blob[footer + 1] = index[1];
    blob[footer + 2] = index[2];
    blob[footer + 3] = index[3];
    StaticWord(blob)
}

/// The request methods a server sees, as static strings: reading a request's
/// method hands out one of these and allocates nothing.
#[cfg(not(target_arch = "wasm32"))]
static HTTP_METHODS: [StaticWord; 9] = [
    static_word_blob(b"GET"),
    static_word_blob(b"POST"),
    static_word_blob(b"PUT"),
    static_word_blob(b"DELETE"),
    static_word_blob(b"PATCH"),
    static_word_blob(b"HEAD"),
    static_word_blob(b"OPTIONS"),
    static_word_blob(b"CONNECT"),
    static_word_blob(b"TRACE"),
];

/// The static string holding `word`, when it is one of [`HTTP_METHODS`].
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn http_method_string(word: &[u8]) -> Option<*mut c_char> {
    HTTP_METHODS.iter().find_map(|blob| {
        let len = usize::from(
            blob.0[(STATIC_BODY_AT as i64 + gossamer_abi::string_layout::LEN_OFFSET) as usize],
        );
        (blob.0[STATIC_BODY_AT..STATIC_BODY_AT + len] == *word).then(|| {
            // A static body is never written: every path that grows or
            // releases a string copies or skips one, as it does a literal.
            blob.0
                .as_ptr()
                .wrapping_add(STATIC_BODY_AT)
                .cast::<c_char>()
                .cast_mut()
        })
    })
}

#[cfg(test)]
mod ascii_string_tests {
    use super::{gos_rt_char_to_str, typed_str_bytes, typed_str_cap, typed_str_known_utf8};

    #[test]
    fn an_ascii_char_reads_back_as_its_one_character_string() {
        for c in 0..128 {
            let s = gos_rt_char_to_str(c);
            assert_eq!(s as usize % 8, 5, "body alignment of {c}");
            // SAFETY: `s` is a typed static body.
            unsafe {
                assert_eq!(typed_str_bytes(s), &[c as u8]);
                assert_eq!(typed_str_cap(s), Some(1));
                assert!(typed_str_known_utf8(s));
            }
        }
        let wide = gos_rt_char_to_str('\u{e9}' as i32);
        // SAFETY: `wide` is a typed body.
        assert_eq!(unsafe { typed_str_bytes(wide) }, "\u{e9}".as_bytes());
    }
}

#[cfg(test)]
mod byte_compare_tests {
    use super::bytes_eq;

    /// The short-slice comparison answers exactly what the standard one does,
    /// at every length either path can take and at every byte position.
    #[test]
    fn bytes_eq_agrees_with_slice_equality_at_every_length() {
        for len in 0..=200usize {
            let a: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            assert!(bytes_eq(&a, &a.clone()), "equal at len {len}");
            assert_eq!(bytes_eq(&a, &a.clone()), a == a.clone());

            for pos in 0..len {
                let mut b = a.clone();
                b[pos] ^= 0x80;
                assert!(!bytes_eq(&a, &b), "byte {pos} of {len} differs");
                assert_eq!(bytes_eq(&a, &b), a == b);
            }
            if len > 0 {
                let shorter = &a[..len - 1];
                assert!(!bytes_eq(&a, shorter), "length differs at {len}");
            }
        }
    }

    /// An empty slice equals an empty slice and nothing longer.
    #[test]
    fn bytes_eq_handles_the_empty_slice() {
        assert!(bytes_eq(b"", b""));
        assert!(!bytes_eq(b"", b"a"));
        assert!(!bytes_eq(b"a", b""));
    }
}

#[cfg(test)]
mod ascii_index_tests {
    use super::{
        alloc_cstring_from_slices, gos_rt_str_concat, gos_rt_str_free, gos_rt_str_substring,
        typed_str_char_len, typed_str_is_ascii,
    };

    /// Concatenation and slicing of ASCII strings record the result as ASCII,
    /// and any non-ASCII operand leaves an index that counts characters.
    #[test]
    fn ascii_operands_keep_an_ascii_index_and_others_count_characters() {
        let a = alloc_cstring_from_slices(&[b"abc"]);
        let b = alloc_cstring_from_slices(&[b"de"]);
        let wide = alloc_cstring_from_slices(&["\u{e9}t\u{e9}".as_bytes()]);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe {
            assert!(typed_str_is_ascii(a) && typed_str_is_ascii(b));
            let ab = gos_rt_str_concat(a, b);
            assert!(typed_str_is_ascii(ab));
            assert_eq!(typed_str_char_len(ab), 5);
            let slice = gos_rt_str_substring(ab, 1, 4);
            assert!(typed_str_is_ascii(slice));
            assert_eq!(super::typed_str_bytes(slice), b"bcd");
            let mixed = gos_rt_str_concat(a, wide);
            assert!(!typed_str_is_ascii(mixed));
            assert_eq!(typed_str_char_len(mixed), 6);
            let wide_slice = gos_rt_str_substring(wide, 0, 3);
            assert!(!typed_str_is_ascii(wide_slice));
            assert_eq!(typed_str_char_len(wide_slice), 2);
            for s in [a, b, wide, ab, slice, mixed, wide_slice] {
                gos_rt_str_free(s);
            }
        }
    }
}

#[cfg(test)]
mod parse_i64_bytes_tests {
    use super::parse_i64_bytes;

    #[test]
    fn byte_parse_answers_what_str_parse_answers() {
        let cases = [
            "",
            "0",
            "7",
            "-0",
            "+0",
            "+",
            "-",
            "--1",
            "+-1",
            "12a",
            " 12",
            "12 ",
            "00042",
            "9223372036854775807",
            "9223372036854775808",
            "-9223372036854775808",
            "-9223372036854775809",
            "99999999999999999999",
            "1_000",
            "\u{0661}",
            "é1",
            "٣",
        ];
        for case in cases {
            assert_eq!(
                parse_i64_bytes(case.as_bytes()),
                case.parse::<i64>().ok(),
                "{case:?}"
            );
        }
        assert_eq!(parse_i64_bytes(&[b'1', 0xff]), None);
    }
}

#[cfg(test)]
mod char_index_tests {
    /// Text whose characters take one to four bytes, `len` of them, laid out
    /// so block boundaries fall on every width.
    fn mixed_text(len: usize) -> String {
        ['a', 'é', '€', '😀']
            .iter()
            .cycle()
            .skip(len % 4)
            .take(len)
            .collect()
    }

    #[test]
    fn a_slice_of_indexed_text_finds_every_character() {
        for len in [0, 1, 7, 8, 9, 31, 32, 33, 63, 64, 65, 200, 1000] {
            let text = mixed_text(len);
            let starts: Vec<usize> = text
                .char_indices()
                .map(|(at, _)| at)
                .chain(std::iter::once(text.len()))
                .collect();
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe {
                let source = super::alloc_cstring(text.as_bytes());
                for (from, to) in [(0, len), (1.min(len), len), (0, len / 2), (len / 3, len)] {
                    let piece = &text.as_bytes()[starts[from]..starts[to]];
                    let slice = super::alloc_slice_cstring(source, piece);
                    assert_eq!(super::typed_str_char_len(slice), to - from, "len {len}");
                    for (index, &at) in starts[from..=to].iter().enumerate() {
                        assert_eq!(
                            super::typed_str_char_boundary(slice, index),
                            Some(at - starts[from]),
                            "len {len} slice {from}..{to} char {index}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn mostly_ascii_text_indexes_every_character() {
        for wide in ['é', '€', '😀'] {
            for at in 0..80 {
                let mut text: String = "abcdefghij".chars().cycle().take(150).collect();
                text.insert(at, wide);
                text.insert(at + 37, wide);
                let starts: Vec<usize> = text.char_indices().map(|(offset, _)| offset).collect();
                // SAFETY: `source` is the string this test allocates and reads while it is live.
                unsafe {
                    let source = super::alloc_cstring(text.as_bytes());
                    assert_eq!(super::typed_str_char_len(source), starts.len());
                    for (index, &offset) in starts.iter().enumerate() {
                        assert_eq!(
                            super::typed_str_char_boundary(source, index),
                            Some(offset),
                            "{wide} at {at}, char {index}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_cut_through_a_character_is_not_whole() {
        let text = "aé€😀";
        assert!(super::utf8_slice_is_whole(text.as_bytes()));
        assert!(super::utf8_slice_is_whole(&text.as_bytes()[1..3]));
        assert!(!super::utf8_slice_is_whole(&text.as_bytes()[2..]));
        assert!(!super::utf8_slice_is_whole(
            &text.as_bytes()[..text.len() - 1]
        ));
        assert!(super::utf8_slice_is_whole(b""));
    }
}

#[cfg(test)]
mod miri_core_tests {
    use super::*;

    /// The text of a runtime string, for asserting on a shim's answer.
    fn text_of(s: *const c_char) -> String {
        // SAFETY: the shims under test answer live string bodies.
        unsafe { crate::c_abi::gos_str_arg_string(s) }
    }

    #[test]
    fn appends_grow_a_builder_and_keep_its_character_index() {
        let mut acc = gos_rt_str_with_capacity(4);
        let mut expect = String::new();
        for (i, piece) in ["ab", "cé", "∑", "xyz", "日本"]
            .iter()
            .cycle()
            .take(40)
            .enumerate()
        {
            // SAFETY: `acc` is the builder this test holds, whose share the append consumes and
            // answers; `piece` is live for the call.
            acc = unsafe {
                gos_rt_str_append_bytes(acc, piece.as_ptr(), i64::try_from(piece.len()).unwrap())
            };
            expect.push_str(piece);
            if i % 7 == 0 {
                let n = expect.chars().count() as i64;
                // SAFETY: `acc` is the live builder.
                assert_eq!(unsafe { gos_rt_str_len(acc) }, n);
                // SAFETY: `acc` is the live builder and `n - 1` is its last character.
                let last = unsafe { gos_rt_str_char_at(acc, n - 1) };
                assert_eq!(char::from_u32(last as u32), expect.chars().last());
            }
        }
        assert_eq!(text_of(acc), expect);
        // SAFETY: `acc` is the builder this test holds, freed once.
        unsafe { gos_rt_str_free(acc) };
    }

    #[test]
    fn slices_and_concatenations_are_strings_of_their_own() {
        let whole = alloc_cstring("héllo wörld".as_bytes());
        let slice = |lo: i64, hi: i64| -> *mut c_char {
            // SAFETY: `whole` is the live string made above; the answer is a `Result` whose `Ok`
            // payload is a fresh string.
            let answer = unsafe { gos_rt_str_slice(whole, lo, hi) };
            assert_eq!(crate::c_abi::result::gos_rt_result_disc(answer), 0);
            crate::c_abi::result::gos_rt_result_payload(answer) as *mut c_char
        };
        let (left, right) = (slice(0, 6), slice(7, 13));
        // SAFETY: `whole` is the live string this test owns, freed once.
        unsafe { gos_rt_str_free(whole) };
        // SAFETY: `left` and `right` are live strings; the answer is a fresh one.
        let joined = unsafe { gos_rt_str_concat(left, right) };
        assert_eq!(text_of(joined), "héllowörld");
        // SAFETY: each is a live string this test owns, freed once.
        unsafe {
            gos_rt_str_free(left);
            gos_rt_str_free(right);
            gos_rt_str_free(joined);
        }
    }
}

#[cfg(test)]
mod slab_piece_tests {
    use super::*;

    /// The live-piece count of the slab `body` belongs to, read through its
    /// back-distance, as `release_slab_piece` reads it.
    fn slab_live(body: i64) -> u32 {
        let body = body as *const u8;
        // SAFETY: `body` is a live slab piece; its header, footer, and slab are
        // readable while it is.
        unsafe {
            let cap = super::typed_str_bytes(body.cast()).len();
            let back = body
                .add(cap + 1 + str_index_bytes(cap))
                .cast::<u32>()
                .read_unaligned() as usize;
            let slab = body.sub(STRING_BODY_OFFSET + back);
            (*slab.cast::<SlabHeader>()).live.load(Ordering::SeqCst)
        }
    }

    /// Pieces of one split share an allocation yet read, grow, and free as
    /// separate strings, in any order, with the slab freed by the last one.
    #[test]
    fn split_pieces_read_grow_and_free_independently() {
        for text in ["ab cde f  gh", "\u{e9}t\u{e9} \u{fc}ber caf\u{e9}"] {
            let source = alloc_cstring_from_slices(&[text.as_bytes()]);
            let pieces: Vec<&str> = text.split(' ').collect();
            // SAFETY: `source` is a live string this test built, and each piece a window of it.
            let parts = unsafe { alloc_slice_pieces(source, &pieces) };
            assert_eq!(parts.len(), pieces.len());
            for (part, piece) in parts.iter().zip(&pieces) {
                let part = *part as *mut c_char;
                // SAFETY: each part is a live string the call above made.
                unsafe {
                    assert_eq!(super::typed_str_bytes(part), piece.as_bytes());
                    assert_eq!(typed_str_char_len(part), piece.chars().count());
                }
            }
            // An append never fits a piece, so it copies the piece out.
            let tail = alloc_cstring_from_slices(&[b"!"]);
            // SAFETY: both arguments are live strings this test holds.
            let grown = unsafe { gos_rt_str_concat(parts[1] as *const c_char, tail) };
            // SAFETY: `grown` is the live string the concat answered.
            unsafe {
                assert_eq!(
                    super::typed_str_bytes(grown),
                    format!("{}!", pieces[1]).as_bytes()
                );
            }
            // Free out of order: the middle, the last, then the rest.
            let order: Vec<usize> = std::iter::once(1)
                .chain(std::iter::once(parts.len() - 1))
                .chain((0..parts.len()).filter(|&i| i != 1 && i != parts.len() - 1))
                .collect();
            assert_eq!(slab_live(parts[0]) as usize, parts.len());
            let last = *order.last().expect("a split answers pieces");
            for (freed, &i) in order.iter().enumerate() {
                if i != last {
                    // Each piece the slab still holds counts down by one.
                    assert_eq!(slab_live(parts[last]) as usize, parts.len() - freed);
                }
                // SAFETY: each part is freed exactly once.
                unsafe { gos_rt_str_free(parts[i] as *mut c_char) };
            }
            // SAFETY: each is a live string this test holds, freed once.
            unsafe {
                gos_rt_str_free(grown);
                gos_rt_str_free(tail);
                gos_rt_str_free(source);
            }
        }
    }
}

#[cfg(test)]
mod integer_precision_tests {
    use super::*;

    fn text(p: *mut c_char) -> String {
        // SAFETY: `p` is a live string the helper under test answered.
        let out = String::from_utf8_lossy(unsafe { typed_str_bytes(p) }).into_owned();
        // SAFETY: `p` is freed once, here.
        unsafe { gos_rt_str_free(p) };
        out
    }

    #[test]
    fn an_integer_precision_keeps_every_digit_and_writes_zeros() {
        assert_eq!(
            text(gos_rt_i64_prec_to_str(9_007_199_254_740_993, 2)),
            "9007199254740993.00"
        );
        assert_eq!(text(gos_rt_i64_prec_to_str(-3, 0)), "-3");
        assert_eq!(
            text(gos_rt_u64_prec_to_str(-1, 1)),
            "18446744073709551615.0"
        );
        let big = (1i128 << 100) + 1;
        let (low, high) = (big as i64, (big >> 64) as i64);
        assert_eq!(
            text(gos_rt_i128_prec_to_str(low, high, 1)),
            format!("{big}.0")
        );
        assert_eq!(
            text(gos_rt_u128_prec_to_str(-1, -1, 0)),
            u128::MAX.to_string()
        );
    }
}

#[cfg(all(test, unix, not(any(tsan, miri, fuzzing))))]
mod mapped_body_tests {
    use super::{
        STRING_BODY_OFFSET, gos_rt_str_append_bytes, gos_rt_str_char_at, gos_rt_str_free,
        gos_rt_str_retain, is_managed_string, typed_str_bytes, typed_str_char_len,
    };
    use std::os::raw::c_char;

    /// Appends `chunk` to `acc` until it holds at least `bytes`, answering the
    /// builder and the text it should hold.
    fn build(mut acc: *mut c_char, chunk: &str, bytes: usize) -> (*mut c_char, String) {
        let mut expected = String::new();
        while expected.len() < bytes {
            // SAFETY: `acc` is null or the builder the previous append answered,
            // whose share this append consumes.
            acc = unsafe { gos_rt_str_append_bytes(acc, chunk.as_ptr(), chunk.len() as i64) };
            expected.push_str(chunk);
        }
        (acc, expected)
    }

    /// Whether the body `s` is a mapping of its own: one mimalloc does not
    /// hold, which the global allocator maps.
    fn mapped(s: *const c_char) -> bool {
        let base = s.cast::<u8>().wrapping_sub(STRING_BODY_OFFSET);
        // SAFETY: mimalloc answers from its segment map without touching `base`.
        !unsafe { libmimalloc_sys::mi_is_in_heap_region(base.cast()) }
    }

    #[test]
    fn a_builder_past_the_mapped_size_keeps_its_text_and_characters_as_it_grows() {
        // A multi-byte character in every chunk keeps a real character index,
        // which each in-place growth moves with the capacity.
        let chunk = "ab\u{e9}cd-0123456789\u{2603}xyz\n";
        let (s, expected) = build(std::ptr::null_mut(), chunk, 6 << 20);
        assert!(mapped(s), "a 6 MiB builder is a mapping of its own");
        assert!(
            is_managed_string(s),
            "the untyped probe knows a mapped body"
        );
        // SAFETY: `s` is the live builder just made.
        unsafe {
            assert_eq!(typed_str_bytes(s), expected.as_bytes());
            let chars: Vec<char> = expected.chars().collect();
            assert_eq!(typed_str_char_len(s), chars.len());
            for i in [0, 2, 17, chars.len() / 3, chars.len() / 2, chars.len() - 1] {
                assert_eq!(
                    gos_rt_str_char_at(s, i as i64),
                    chars[i] as i64,
                    "character {i}"
                );
            }
            gos_rt_str_free(s);
        }
    }

    #[test]
    fn a_shared_mapped_builder_is_copied_rather_than_grown_under_its_other_holder() {
        let (s, expected) = build(std::ptr::null_mut(), "0123456789abcdef", 2 << 20);
        assert!(mapped(s));
        // SAFETY: `s` is live; the retain gives a second holder its own share.
        unsafe { gos_rt_str_retain(s) };
        let (grown, _) = build(s, "tail", expected.len() + (2 << 20));
        assert_ne!(grown, s, "a shared builder answers a new body");
        // SAFETY: `s` still holds the share the retain took, and `grown` its own.
        unsafe {
            assert_eq!(typed_str_bytes(s), expected.as_bytes());
            assert!(typed_str_bytes(grown).starts_with(expected.as_bytes()));
            gos_rt_str_free(s);
            gos_rt_str_free(grown);
        }
    }
}

#[cfg(test)]
mod shared_count_tests {
    use super::{
        STR_SHARED, gos_rt_str_free_typed, gos_rt_str_mark_shared, gos_rt_str_retain_typed,
    };

    /// The count word of a managed string, read once every thread is joined.
    fn count(s: *const std::ffi::c_char) -> u32 {
        // SAFETY: `s` is a live managed string whose 13-byte header precedes the body.
        let hdr = unsafe { s.cast::<u8>().sub(13) };
        // SAFETY: `hdr` addresses the header's four count bytes.
        u32::from_le_bytes(unsafe { [*hdr, *hdr.add(1), *hdr.add(2), *hdr.add(3)] })
    }

    #[test]
    fn a_shared_string_counts_retains_and_releases_from_many_threads() {
        const ROUNDS: usize = if cfg!(miri) { 500 } else { 10_000 };
        let s = super::test_gos_str("shared-count-marker");
        // SAFETY: `s` is a live managed string built above.
        unsafe { gos_rt_str_mark_shared(s) };
        let before = count(s);
        assert_ne!(before & STR_SHARED, 0);
        let addr = s as usize;
        let workers: Vec<_> = (0..4)
            .map(|_| {
                std::thread::spawn(move || {
                    let s = addr as *const std::ffi::c_char;
                    for _ in 0..ROUNDS {
                        // SAFETY: the test holds a share of `s` until every worker is joined.
                        unsafe {
                            gos_rt_str_retain_typed(s);
                            gos_rt_str_free_typed(s.cast_mut());
                        }
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().expect("worker thread panicked");
        }
        assert_eq!(count(s), before);
        // SAFETY: the test's own share, released last.
        unsafe { gos_rt_str_free_typed(s.cast_mut()) };
    }
}

#[cfg(test)]
mod ascii_text_tests {
    use super::*;

    #[test]
    fn short_ascii_test_agrees_with_the_byte_scan_at_every_length_and_position() {
        for len in 0..40 {
            let mut bytes = vec![b'a'; len];
            assert!(is_ascii_text(&bytes), "{len}");
            for at in 0..len {
                bytes[at] = 0x80;
                assert!(!is_ascii_text(&bytes), "byte {at} of {len}");
                bytes[at] = b'a';
            }
        }
    }
}

#[cfg(test)]
mod deferred_index_tests {
    use super::*;

    /// Text of one-, two-, three-, and four-byte characters past the length
    /// that defers its index.
    fn long_text() -> String {
        "aé日🚀 plain ".repeat(40)
    }

    /// The first word of `s`'s index, as it is.
    fn index_word(s: *const c_char) -> u32 {
        // SAFETY: every caller passes a live string body.
        unsafe {
            let cap = typed_str_cap(s).expect("a string body");
            s.cast::<u8>().add(cap + 1).cast::<u32>().read_unaligned()
        }
    }

    /// Checks every character read of `s` against `text`.
    fn reads_as(s: *const c_char, text: &str) {
        // SAFETY: every caller passes a live string body.
        unsafe {
            assert_eq!(typed_str_bytes(s), text.as_bytes());
            let offsets: Vec<usize> = text.char_indices().map(|(at, _)| at).collect();
            for (at, &offset) in offsets.iter().enumerate() {
                assert_eq!(
                    typed_str_char_boundary(s, at),
                    Some(offset),
                    "character {at}"
                );
            }
            assert_eq!(gos_rt_str_len(s), offsets.len() as i64);
            assert_eq!(typed_str_char_boundary(s, offsets.len()), Some(text.len()));
            assert_eq!(typed_str_char_boundary(s, offsets.len() + 1), None);
        }
    }

    #[test]
    fn long_text_is_indexed_by_its_first_character_read() {
        let text = long_text();
        let s = alloc_cstring(text.as_bytes());
        assert_eq!(index_word(s), STR_INDEX_DEFERRED);
        // SAFETY: `s` is the live string made above, freed once.
        unsafe {
            assert!(typed_str_known_utf8(s));
            assert!(!typed_str_is_ascii(s));
            reads_as(s, &text);
            assert_eq!(index_word(s), text.chars().count() as u32);
            gos_rt_str_free(s);
        }
        let short = alloc_cstring("é".repeat(20).as_bytes());
        assert_eq!(index_word(short), 20);
        // SAFETY: as above.
        unsafe { gos_rt_str_free(short) };
    }

    #[test]
    fn text_that_grows_or_shrinks_before_it_is_read_reads_right() {
        let mut text = long_text();
        // SAFETY: each call takes the string the one before returned.
        unsafe {
            let mut s = alloc_cstring(text.as_bytes());
            for piece in ["x", "ü", " a longer piece of plain text", "日本🚀"] {
                let added = alloc_cstring(piece.as_bytes());
                s = gos_rt_str_concat_drop_a(s, added);
                gos_rt_str_free(added);
                text.push_str(piece);
            }
            reads_as(s, &text);
            gos_rt_str_free(s);

            let s = alloc_cstring(text.as_bytes());
            let s = gos_rt_str_truncate(s, 300);
            let mut end = 300;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            reads_as(s, &text[..end]);
            gos_rt_str_free(s);
        }
    }

    #[test]
    fn sharing_or_pinning_text_builds_its_index_first() {
        let text = long_text();
        let count = text.chars().count() as u32;
        // SAFETY: the strings made here are live until freed once below; a pinned one stays.
        unsafe {
            let shared = alloc_cstring(text.as_bytes());
            gos_rt_str_mark_shared(shared);
            assert_eq!(index_word(shared), count);
            let address = shared as usize;
            std::thread::scope(|scope| {
                for _ in 0..4 {
                    scope.spawn(|| reads_as(address as *const c_char, &text));
                }
            });
            gos_rt_str_free(shared);

            let pinned = alloc_cstring(text.as_bytes());
            str_pin(pinned);
            assert_eq!(index_word(pinned), count);
        }
    }

    #[test]
    fn bytes_that_are_not_text_are_never_deferred() {
        let mut bytes = long_text().into_bytes();
        bytes.push(0xff);
        let s = alloc_cstring(&bytes);
        assert_eq!(index_word(s), u32::MAX);
        // SAFETY: `s` is the live string made above, freed once.
        unsafe {
            assert!(!typed_str_known_utf8(s));
            gos_rt_str_free(s);
        }
    }
}
