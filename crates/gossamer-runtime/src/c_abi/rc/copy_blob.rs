//! Escaped value-aggregate copy blobs and their deterministic reclamation.

use super::*;

// ---------------------------------------------------------------
// Escaped value-aggregate copy-blobs (deterministic reclamation).
// ---------------------------------------------------------------
//
// When a multi-slot struct value flows into a `Some(..)`/`Ok(..)` payload
// on the LLVM tier, the backend makes a heap copy of its flat slots.
// Those copies are single-owner value snapshots; `gos_rt_rc_alloc_copy`
// puts them under reference counting with an `RC_KIND_STRUCT_GUARDED`
// meta so the MIR drop pass can release them deterministically when the
// owning aggregate slot dies.
//
// A guarded payload may also hold a non-copy pointer (map-get result,
// construction aggregate, or borrow), so a walk over an untyped slot has to
// tell a copy blob apart without trusting the bytes in front of an arbitrary
// pointer. Copy blobs are allocated in an exclusive mimalloc arena that holds
// nothing else, so membership is an address-range test and the block is just
// `[RcHeader | payload]`. A blob the arena cannot serve (the arena is full,
// or the build has no mimalloc) carries a tagged owner word in front of its
// header instead, which is what the walk reads outside the arena.

/// Virtual size reserved for the copy-blob arena: the largest power of two
/// mimalloc reserves as one arena (16 GiB is past its per-arena limit once
/// the arena's own bitmap is counted). Address space only; pages are
/// committed as blobs are allocated.
#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
const COPY_BLOB_ARENA_BYTES: usize = 1 << 33;

/// Start of the copy-blob arena. Until the arena exists it names the top
/// `COPY_BLOB_ARENA_BYTES` of the address space, which is kernel half on every
/// supported 64-bit target, so the range test is false for any user pointer
/// before, during, and after a failed reservation.
#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
static COPY_BLOB_ARENA_LO: AtomicUsize = AtomicUsize::new(COPY_BLOB_ARENA_BYTES.wrapping_neg());

/// The heap that allocates only in the copy-blob arena; null until reserved,
/// and for good when the reservation is unavailable.
#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
static COPY_BLOB_HEAP: std::sync::atomic::AtomicPtr<libmimalloc_sys::mi_heap_t> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// Whether `p` lies in the copy-blob arena.
#[inline]
pub(super) fn in_copy_blob_arena(p: *const u8) -> bool {
    #[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
    {
        (p as usize).wrapping_sub(COPY_BLOB_ARENA_LO.load(Ordering::Relaxed))
            < COPY_BLOB_ARENA_BYTES
    }
    #[cfg(any(tsan, miri, fuzzing, target_arch = "wasm32"))]
    {
        let _ = p;
        false
    }
}

/// `total` bytes for a copy blob's header and payload from the arena heap, or
/// null when the arena cannot serve it.
#[inline]
fn copy_blob_arena_alloc(total: usize, zeroed: bool) -> *mut u8 {
    #[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
    {
        let mut heap = COPY_BLOB_HEAP.load(Ordering::Relaxed);
        if heap.is_null() {
            heap = copy_blob_heap_init();
            if heap.is_null() {
                return std::ptr::null_mut();
            }
        }
        // SAFETY: `heap` is the live arena heap; mimalloc heaps in v3 serve
        // allocations from any thread.
        let block: *mut u8 = unsafe {
            match (total <= MI_SMALL_SIZE_MAX, zeroed) {
                (true, false) => libmimalloc_sys::mi_heap_malloc_small(heap, total),
                (true, true) => libmimalloc_sys::mi_heap_zalloc_small(heap, total),
                (false, false) => libmimalloc_sys::mi_heap_malloc(heap, total),
                (false, true) => libmimalloc_sys::mi_heap_zalloc(heap, total),
            }
        }
        .cast();
        debug_assert!(block.is_null() || in_copy_blob_arena(block));
        block
    }
    #[cfg(any(tsan, miri, fuzzing, target_arch = "wasm32"))]
    {
        let _ = (total, zeroed);
        std::ptr::null_mut()
    }
}

/// Reserves the copy-blob arena once and answers its heap, or null when the
/// platform refuses the reservation.
#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
#[cold]
#[inline(never)]
fn copy_blob_heap_init() -> *mut libmimalloc_sys::mi_heap_t {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let mut id: libmimalloc_sys::mi_arena_id_t = std::ptr::null_mut();
        // SAFETY: reserving address space has no precondition; `id` is written
        // only on success.
        let reserved = unsafe {
            libmimalloc_sys::mi_reserve_os_memory_ex(
                COPY_BLOB_ARENA_BYTES,
                false,
                false,
                true,
                &raw mut id,
            )
        };
        if reserved != 0 {
            return;
        }
        let mut size = 0usize;
        // SAFETY: `id` names the arena just reserved.
        let start = unsafe { libmimalloc_sys::mi_arena_area(id, &raw mut size) }.cast::<u8>();
        // The range test uses the constant span, so an arena of any other
        // size would misclassify addresses; such an arena is left unused.
        if start.is_null() || size != COPY_BLOB_ARENA_BYTES {
            return;
        }
        // SAFETY: `id` names a live exclusive arena.
        let heap = unsafe { libmimalloc_sys::mi_heap_new_in_arena(id) };
        if heap.is_null() {
            return;
        }
        // The range is published before the heap, so every block the heap
        // hands out is already recognised.
        COPY_BLOB_ARENA_LO.store(start as usize, Ordering::Release);
        COPY_BLOB_HEAP.store(heap, Ordering::Release);
    });
    COPY_BLOB_HEAP.load(Ordering::Acquire)
}

/// The carrier in front of a copy blob's ordinary RC header when the blob
/// lives outside the copy-blob arena: one word naming the ABI version, the
/// carrier kind, and the destructor the block answers to, under a magic that
/// no ordinary payload word carries.
///
/// Outside the arena this word is what says a pointer read out of an untyped
/// `Option` / `Result` slot is a copy blob rather than some other allocation,
/// so it is a whole word of tag rather than a flag. The child layout is not
/// repeated here: the RC header interns it as `meta_id`, and `meta_of` reads
/// the same blob back.
#[repr(C)]
pub(super) struct CopyBlobOwner {
    tag: u64,
}

const COPY_BLOB_OWNER_VERSION: u16 = 1;
const COPY_BLOB_OWNER_KIND: u16 = 3;
const COPY_BLOB_OWNER_DTOR: u32 = 1;
const COPY_BLOB_OWNER_MAGIC: u16 = 0xC0B5;
pub(super) const COPY_BLOB_DISC: u8 = 0xCB;
pub(super) const COPY_BLOB_OWNER_BYTES: usize = std::mem::size_of::<CopyBlobOwner>();

/// The one value a live carrier's word holds.
const COPY_BLOB_OWNER_TAG: u64 = ((COPY_BLOB_OWNER_MAGIC as u64) << 48)
    | ((COPY_BLOB_OWNER_VERSION as u64) << 40)
    | ((COPY_BLOB_OWNER_KIND as u64) << 32)
    | (COPY_BLOB_OWNER_DTOR as u64);

/// Whether `payload` could be a managed allocation this module may inspect.
///
/// An `Option` / `Result` payload word is untyped: it carries a pointer for a
/// managed value and a plain scalar for `Option<i64>` and friends. Reading a
/// header out of a scalar is a wild dereference, so a word that cannot be an
/// allocation address is rejected before any load. Managed allocations come
/// from the allocator with at least pointer alignment and sit well above the
/// first page, which no small integer or `-1` sentinel satisfies.
#[inline]
fn payload_may_be_managed(payload: *const u8) -> bool {
    let address = payload as usize;
    address >= MIN_MANAGED_ADDRESS
        && address.is_multiple_of(std::mem::align_of::<usize>())
        && address != usize::MAX
}

/// Lowest address a managed allocation may occupy. The first page is never
/// mapped, so any word below it is a scalar payload rather than a pointer.
const MIN_MANAGED_ADDRESS: usize = 0x1000;

#[inline]
pub(super) unsafe fn copy_blob_owner(payload: *mut u8) -> Option<&'static CopyBlobOwner> {
    if !payload_may_be_managed(payload) {
        return None;
    }
    // SAFETY: `payload` may be a managed node (checked above), so its header is readable heap
    // memory.
    let header = unsafe { header_ptr(payload) };
    // SAFETY: `header` is readable heap memory (checked above).
    if unsafe { (*header).disc } != COPY_BLOB_DISC {
        return None;
    }
    // SAFETY: a copy blob carries its owner in the bytes before the header.
    let owner = unsafe {
        &*((header as *mut u8)
            .sub(COPY_BLOB_OWNER_BYTES)
            .cast::<CopyBlobOwner>())
    };
    // SAFETY: `header` is a copy blob's header.
    (owner.tag == COPY_BLOB_OWNER_TAG && !unsafe { meta_of(header) }.is_null()).then_some(owner)
}

/// Whether `payload` is a live copy blob's payload. The arena holds only copy
/// blobs, each a header followed by its payload, so a word-aligned address
/// whose header lies in it needs only the header's own marks; anywhere else
/// the owner tag decides. Region storage is never a counted blob: its
/// region's pop reclaims it, possibly already, so its bytes are never read.
#[inline]
pub(crate) unsafe fn is_copy_blob(payload: *mut u8) -> bool {
    if in_region_arena(payload) {
        return false;
    }
    let header = payload.wrapping_sub(RC_HEADER_SIZE).cast::<RcHeader>();
    if in_copy_blob_arena(header.cast()) {
        return (payload as usize).is_multiple_of(std::mem::align_of::<usize>())
            // SAFETY: `header` lies in the copy-blob arena (checked above).
            && unsafe { (*header).disc } == COPY_BLOB_DISC
            // SAFETY: `header` lies in the copy-blob arena (checked above).
            && !unsafe { meta_of(header) }.is_null();
    }
    // SAFETY: this `unsafe fn`'s caller passes `payload` a candidate the owner probe accepts.
    unsafe { copy_blob_owner(payload).is_some() }
}

/// `total` bytes for a copy blob that carries its owner word, answered as the
/// address of its RC header. Null when the allocator refuses.
#[inline]
pub(super) fn owner_blob_header(total: usize, zeroed: bool) -> *mut RcHeader {
    let total = total.saturating_add(COPY_BLOB_OWNER_BYTES);
    let base = if zeroed {
        rc_block_alloc_zeroed(total)
    } else {
        rc_block_alloc_unzeroed(total)
    };
    if base.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: `base` is a fresh block of at least the owner word plus a header.
    unsafe {
        base.cast::<CopyBlobOwner>().write(CopyBlobOwner {
            tag: COPY_BLOB_OWNER_TAG,
        });
        base.add(COPY_BLOB_OWNER_BYTES).cast::<RcHeader>()
    }
}

thread_local! {
    /// The layout `meta_names_map_child_cached` answered last, and its answer.
    static LAST_MAP_CHILD_ANSWER: std::cell::Cell<(usize, bool)> =
        const { std::cell::Cell::new((0, false)) };
}

/// [`meta_names_map_child`], answered from the last layout asked about when
/// it is asked again. A layout is a constant the compiler emitted, so its
/// answer never changes, and a run of allocations nearly always repeats one.
///
/// # Safety
/// `meta` must be null or a well-formed RC meta blob.
#[inline]
unsafe fn meta_names_map_child_cached(meta: *const i64) -> bool {
    if meta.is_null() {
        return false;
    }
    let key = meta as usize;
    let (last, answer) = LAST_MAP_CHILD_ANSWER.with(std::cell::Cell::get);
    if last == key {
        return answer;
    }
    // SAFETY: `meta` is a well-formed meta blob (this `unsafe fn`'s contract).
    let answer = unsafe { meta_names_map_child(meta) };
    LAST_MAP_CHILD_ANSWER.with(|cell| cell.set((key, answer)));
    answer
}

/// Whether a structural `meta` names a `Map` child. A blob whose words name one
/// cannot take the region's no-owner shortcut: its copy clones the map into a
/// table of its own, which the copy's release has to free.
///
/// # Safety
/// `meta` must be null or a well-formed RC meta blob.
unsafe fn meta_names_map_child(meta: *const i64) -> bool {
    if meta.is_null() {
        return false;
    }
    // SAFETY: `meta` is non-null (checked above) and, per this `unsafe fn`'s contract, a
    // well-formed meta table, which the variant and child counts it records keep this read
    // inside.
    if gossamer_abi::rc::rc_kind(unsafe { *meta }) == gossamer_abi::rc::RC_KIND_SLOT_CHILDREN {
        use crate::c_abi::vec::vec_elem_kind;
        // SAFETY: `meta` is non-null (checked above) and, per this `unsafe fn`'s contract, a
        // well-formed meta table, which the variant and child counts it records keep this read
        // inside.
        let count = usize::try_from(unsafe { *meta.add(1) }).unwrap_or(0);
        return (0..count).any(|i| {
            // SAFETY: `meta` is non-null (checked above) and, per this `unsafe fn`'s contract, a
            // well-formed meta table, which the variant and child counts it records keep this
            // read inside.
            let child = unsafe { *meta.add(2 + i * 4 + 3) };
            [
                vec_elem_kind::MAP,
                vec_elem_kind::SET,
                vec_elem_kind::DEQUE,
                vec_elem_kind::HEAP,
                vec_elem_kind::ITER,
                vec_elem_kind::ITER_PAIR,
                vec_elem_kind::JSON,
            ]
            .iter()
            .any(|kind| child == i64::from(*kind))
        });
    }
    // SAFETY: `meta` is non-null (checked above) and, per this `unsafe fn`'s contract, a
    // well-formed meta table, whose variant and child counts keep every read the walk makes
    // inside it.
    gossamer_abi::rc::struct_meta_names_table_child(|i| unsafe { *meta.add(i) })
}

/// Walk the `(disc_word, payload_word)` pairs of an `RC_KIND_STRUCT_GUARDED`
/// meta over the aggregate slots at `base`, calling `f` for each child that
/// is live (negative disc word, or the disc word reads 0), non-null, and a
/// copy blob with a validated owner. `base` may be a heap payload or a stack slot - the
/// walk only reads the flat words the meta names.
#[allow(
    clippy::inline_always,
    reason = "the per-node child walk of every guarded teardown: left to the heuristic, LLVM keeps it out of line, which callgrind measured as a call per node on a tree workload"
)]
#[inline(always)]
pub(crate) unsafe fn visit_guarded_children(
    base: *mut u8,
    meta: *const i64,
    mut f: impl FnMut(*mut u8),
) {
    // SAFETY: this `unsafe fn`'s caller passes `meta` a guarded-children table, whose second word
    // is its entry count.
    let entry_count = unsafe { *meta.add(1) };
    for i in 0..entry_count.max(0) {
        // SAFETY: `i` is below the entry count, inside the table of three-word entries.
        let gate = unsafe { *meta.add(2 + (i as usize) * 3) };
        // SAFETY: `i` is below the entry count, inside the table of three-word entries.
        let disc_word = unsafe { *meta.add(3 + (i as usize) * 3) };
        // SAFETY: `i` is below the entry count, inside the table of three-word entries.
        let payload_word = unsafe { *meta.add(4 + (i as usize) * 3) };
        // `gate` is the discriminant value under which the payload word
        // holds a copy-blob pointer (0 = Ok/Some side, 1 = Err side);
        // negative means unconditional (both sides are blobs).
        if gate >= 0 {
            // SAFETY: `disc_word` names a word inside `base`.
            let disc = unsafe { *(base.add(disc_word as usize * 8) as *const i64) };
            if disc != gate {
                continue;
            }
        }
        // SAFETY: `payload_word` names a word inside `base`.
        let slot = unsafe { base.add(payload_word as usize * 8) };
        // SAFETY: `slot` is that word.
        let child = unsafe { crate::c_abi::vec::slot_read_word(slot) };
        // SAFETY: `child` is non-null, a candidate the blob probe accepts.
        if !child.is_null() && unsafe { is_copy_blob(child) } {
            f(child);
        }
    }
}

/// Allocate an RC copy-blob, memcpy `size` bytes from `src`, retain the
/// guarded children the copy now shares with its source, and attach an
/// explicit owner carrier. Inside a `region` block the bytes are
/// bump-allocated and freed wholesale at pop, so it has no individual owner
/// and its children are not retained (region objects never run the
/// per-node teardown walk).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_rc_alloc_copy(
    size: u64,
    meta: *const i64,
    src: *const u8,
) -> *mut u8 {
    // SAFETY: `meta` and `src` are this shim's arguments, each null or live, with `src` holding
    // `size` bytes (C-ABI contract).
    unsafe { rc_alloc_from(size, meta, src, true) }
}

/// Allocates the same blob as [`gos_rt_rc_alloc_copy`] and takes the source's
/// share of the children rather than minting one.
///
/// The caller is giving up the words it copied here - its own walk over them
/// is what the compiler removed alongside this call - so the children keep the
/// count they already had and the blob is the one holding it.
///
/// # Safety
/// `src` must name `size` readable bytes laid out for `meta`, and the caller
/// must not release the children of those words afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_rc_alloc_move(
    size: u64,
    meta: *const i64,
    src: *const u8,
) -> *mut u8 {
    // SAFETY: `meta` and `src` are this shim's arguments, each null or live, with `src` holding
    // `size` bytes (C-ABI contract).
    unsafe { rc_alloc_from(size, meta, src, false) }
}

/// [`gos_rt_rc_alloc_copy`] for a layout that names no table-owning child, which
/// the compiler knows from the layout it emitted. Inside a region with room in
/// its current slab the copy is a bump with nothing to look up.
///
/// # Safety
/// As for [`gos_rt_rc_alloc_copy`], and `meta` must name no table-owning child.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_rc_alloc_copy_plain(
    size: u64,
    meta: *const i64,
    src: *const u8,
) -> *mut u8 {
    // SAFETY: `src` is null or holds `size` bytes (C-ABI contract).
    if let Some(payload) = unsafe { super::region_bump_copy(size, src) } {
        return payload;
    }
    // SAFETY: as for this shim (C-ABI contract).
    unsafe { rc_alloc_from_outside_bump(size, meta, src, true) }
}

/// [`gos_rt_rc_alloc_move`] for a layout that names no table-owning child; see
/// [`gos_rt_rc_alloc_copy_plain`].
///
/// # Safety
/// As for [`gos_rt_rc_alloc_move`], and `meta` must name no table-owning child.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_rc_alloc_move_plain(
    size: u64,
    meta: *const i64,
    src: *const u8,
) -> *mut u8 {
    // SAFETY: `src` is null or holds `size` bytes (C-ABI contract).
    if let Some(payload) = unsafe { super::region_bump_copy(size, src) } {
        return payload;
    }
    // SAFETY: as for this shim (C-ABI contract).
    unsafe { rc_alloc_from_outside_bump(size, meta, src, false) }
}

/// The general allocation, for a copy the current slab cannot take: outside
/// any region, the first object of a region, or a full slab.
#[cold]
#[inline(never)]
unsafe fn rc_alloc_from_outside_bump(
    size: u64,
    meta: *const i64,
    src: *const u8,
    retain_children: bool,
) -> *mut u8 {
    // SAFETY: this `unsafe fn`'s caller passes `meta` and `src` null or live, `src` holding
    // `size` bytes.
    unsafe { rc_alloc_from(size, meta, src, retain_children) }
}

/// Copies `size` payload bytes. Escaped aggregates are a few words wide, and a
/// fixed-width move of those is a handful of instructions where the general
/// copy is a library call.
#[inline]
pub(crate) unsafe fn copy_payload(src: *const u8, dst: *mut u8, size: usize) {
    #[inline]
    unsafe fn words<const N: usize>(src: *const u8, dst: *mut u8) {
        // SAFETY: this `unsafe fn`'s caller passes `src` and `dst` each addressing `N` words.
        unsafe {
            dst.cast::<[u64; N]>()
                .write_unaligned(src.cast::<[u64; N]>().read_unaligned());
        }
    }
    // SAFETY: `src` and `dst` each address `size` bytes, which the arms copy in whole words.
    unsafe {
        match size {
            8 => words::<1>(src, dst),
            16 => words::<2>(src, dst),
            24 => words::<3>(src, dst),
            32 => words::<4>(src, dst),
            40 => words::<5>(src, dst),
            48 => words::<6>(src, dst),
            56 => words::<7>(src, dst),
            64 => words::<8>(src, dst),
            _ => std::ptr::copy_nonoverlapping(src, dst, size),
        }
    }
}

#[allow(
    clippy::inline_always,
    reason = "the allocation path of every escaped aggregate: left to the heuristic, LLVM keeps it out of line in both entry points, which callgrind measured at 15% more instructions on a tree workload"
)]
#[inline(always)]
unsafe fn rc_alloc_from(
    size: u64,
    meta: *const i64,
    src: *const u8,
    retain_children: bool,
) -> *mut u8 {
    let in_region = region_active();
    // SAFETY: this `unsafe fn`'s caller passes `meta` live or null, which
    // `meta_names_map_child_cached` accepts.
    if in_region && !unsafe { meta_names_map_child_cached(meta) } {
        // SAFETY: a region is open (checked above), and `src` is null or holds `size` bytes
        // (this `unsafe fn`'s caller).
        let payload = unsafe { super::region_blob_copy(size, src) };
        if !payload.is_null() {
            return payload;
        }
    }
    // SAFETY: this `unsafe fn`'s caller passes `meta` and `src` null or live, `src` holding
    // `size` bytes.
    unsafe { heap_blob_from(size, meta, src, retain_children) }
}

/// Layout of a runtime-built blob whose words own no heap child.
pub(crate) static LEAF_BLOB_META: [i64; 2] = [RC_KIND_STRUCT_GUARDED, 0];

/// Layout of a runtime-built `(String, String)` blob, which owns both strings.
pub(crate) static STRING_PAIR_META: [i64; 6] = [
    gossamer_abi::rc::RC_KIND_STRUCT,
    1,
    0,
    2,
    gossamer_abi::rc::RC_CHILD_RC << gossamer_abi::rc::RC_CHILD_KIND_SHIFT,
    (gossamer_abi::rc::RC_CHILD_RC << gossamer_abi::rc::RC_CHILD_KIND_SHIFT) | 1,
];

/// Copies a container element's `size` bytes at `src` into a counted blob laid
/// out by `meta`, which takes over the shares those words carry, and answers
/// whether it did. Inside a region the copy is the region's and is reclaimed
/// with it: a region local is a view, so no share is minted for it.
///
/// # Safety
/// `src` must name `size` readable bytes laid out for `meta`, a static layout.
pub(crate) unsafe fn counted_element_copy(
    size: u64,
    meta: *const i64,
    src: *const u8,
) -> (*mut u8, bool) {
    // SAFETY: this `unsafe fn`'s caller passes `meta` live or null, which `meta_names_map_child`
    // accepts.
    if region_active() && !unsafe { meta_names_map_child(meta) } {
        // SAFETY: this `unsafe fn`'s caller passes `meta` and `src` null or live, `src` holding
        // `size` bytes.
        return (unsafe { rc_alloc_from(size, meta, src, false) }, false);
    }
    // SAFETY: this `unsafe fn`'s caller passes `meta` and `src` null or live, `src` holding
    // `size` bytes.
    (unsafe { heap_blob_from(size, meta, src, false) }, true)
}

/// Moves `words` into a counted blob laid out by `meta`, which takes over the
/// shares those words carry.
///
/// A runtime call answering an aggregate payload hands this blob to the frame,
/// whose release of the carrier gives the children back. It never takes a
/// region's no-owner shortcut: the children a runtime call builds are not
/// region allocations the arena reclaims.
pub(crate) fn counted_words(words: &[i64], meta: &'static [i64]) -> *mut u8 {
    let size = u64::try_from(words.len().saturating_mul(8)).unwrap_or(u64::MAX);
    // SAFETY: `words` is `size` readable bytes and `meta` is a static, well-formed layout
    // naming only words inside them.
    unsafe { heap_blob_from(size, meta.as_ptr(), words.as_ptr().cast::<u8>(), false) }
}

/// Allocates a counted copy blob on the heap, outside any region.
///
/// # Safety
/// As [`gos_rt_rc_alloc_copy`].
#[inline]
unsafe fn heap_blob_from(
    size: u64,
    meta: *const i64,
    src: *const u8,
    retain_children: bool,
) -> *mut u8 {
    let Some(meta_id) = meta_intern(meta) else {
        return std::ptr::null_mut();
    };
    let total = RC_HEADER_SIZE.saturating_add(size as usize);
    // Every byte of the block is written below - the header and the payload
    // the copy fills - so the zero fill would be overwritten wholesale. A
    // source that covers the payload is the only shape that holds; anything
    // else keeps the zeroed block.
    let zeroed = src.is_null();
    let arena_block = copy_blob_arena_alloc(total, zeroed);
    let header = if arena_block.is_null() {
        owner_blob_header(total, zeroed)
    } else {
        arena_block.cast::<RcHeader>()
    };
    if header.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: `header` is non-null (checked above), a fresh block of a header plus `size` bytes.
    unsafe {
        (*header).strong = 1;
        (*header).weak = AtomicU8::new(0);
        (*header).disc = COPY_BLOB_DISC;
        (*header).meta_id = meta_id;
    }
    rc_live_inc();
    // SAFETY: the block holds the header followed by the payload.
    let payload = unsafe { (header as *mut u8).add(RC_HEADER_SIZE) };
    if payload.is_null() || src.is_null() {
        return payload;
    }
    // SAFETY: `payload` holds `size` bytes and `src` holds `size` bytes (this `unsafe fn`'s
    // caller).
    unsafe { copy_payload(src, payload, size as usize) };
    if meta.is_null() {
        // A leaf blob: its words are scalars, so the copy shares no RC
        // child with the source and there is nothing to retain. The
        // interning above already accepts null as "no child layout".
        return payload;
    }
    if !retain_children {
        // The source gave up its share of these words, so the blob holds the
        // count they already carried.
        return payload;
    }
    // SAFETY: `payload` is laid out as `meta` describes.
    unsafe { retain_blob_children(payload, meta) };
    payload
}

/// Takes a share of every child a copy blob's `meta` names, for words that
/// were copied from storage keeping its own.
#[inline]
unsafe fn retain_blob_children(payload: *mut u8, meta: *const i64) {
    // SAFETY: this `unsafe fn`'s caller passes `payload` laid out as `meta` describes.
    unsafe {
        if gossamer_abi::rc::rc_kind(*meta) == gossamer_abi::rc::RC_KIND_STRUCT_GUARDED {
            visit_guarded_children(payload, meta, |child| {
                gos_rt_rc_retain(child);
            });
        } else {
            // Map-owned aggregate copies use ordinary structural metadata so
            // their direct String / RC and Vec fields are retained along with
            // the copied words. `visit_entries` reads this blob from the
            // freshly initialised header and dispatches each child kind.
            visit_entries(payload, |kind, child| match kind {
                gossamer_abi::rc::RC_CHILD_VEC => crate::c_abi::gos_rt_vec_retain(child.cast()),
                gossamer_abi::rc::RC_CHILD_RC => gos_rt_rc_retain(child),
                gossamer_abi::rc::RC_CHILD_WEAK => gos_rt_rc_weak_retain(child),
                _ => {}
            });
            clone_map_children(payload);
        }
    }
}

/// Gives back a copy blob whose words were just copied into another owner,
/// which takes the blob's child shares with them. A blob no one else holds is
/// freed without walking its children; one that is still held keeps them, so
/// the new owner takes shares of its own first.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) unsafe fn release_blob_moved(payload: *mut u8) {
    if payload.is_null() || in_region_arena(payload) {
        return;
    }
    // SAFETY: this `unsafe fn`'s caller passes `payload` live; non-null, checked above.
    let h = unsafe { header_ptr(payload) };
    // SAFETY: `h` is the header of the live node `payload`.
    let strong = unsafe { load_strong(h) };
    let exclusive = strong & (SHARED_BIT | BUFFERED_BIT | REGION_BIT) == 0
        && strong & STRONG_COUNT_MASK == 1
        // SAFETY: `h` is the header of the live node `payload`.
        && unsafe { (*h).weak.load(Ordering::Relaxed) } == 0;
    if exclusive {
        rc_live_dec();
        // SAFETY: the count is one and thread-local, and no weak reference or
        // collector buffer pins the block, so this is its last reference.
        unsafe { free_node_block(h) };
        return;
    }
    // SAFETY: `h` is the header of the live node `payload`.
    let meta = unsafe { meta_of(h) };
    if !meta.is_null() {
        // SAFETY: `payload` is laid out as `meta` describes.
        unsafe { retain_blob_children(payload, meta) };
    }
    // SAFETY: `payload` is a live node whose moved share this gives back.
    unsafe { gos_rt_rc_release(payload) };
}

/// Release the guarded children held in the aggregate slots at `base`
/// (a stack aggregate dying or being overwritten). Null-safe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_aggr_release_children(base: *mut u8, meta: *const i64) {
    // An aggregate in region storage is reclaimed, children and all, by its
    // region's pop, which may already have run.
    if base.is_null() || meta.is_null() || in_region_arena(base) {
        return;
    }
    // SAFETY: `base` and `meta` are this shim's arguments, non-null (checked above), with `base`
    // laid out as `meta` describes (C-ABI contract).
    unsafe {
        visit_guarded_children(base, meta, |child| {
            gos_rt_rc_release(child);
        });
    }
}

/// Retain the guarded children held in the aggregate slots at `base`
/// (a stack aggregate that was just whole-copied). Null-safe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_aggr_retain_children(base: *mut u8, meta: *const i64) {
    if base.is_null() || meta.is_null() {
        return;
    }
    // SAFETY: `base` and `meta` are this shim's arguments, non-null (checked above), with `base`
    // laid out as `meta` describes (C-ABI contract).
    unsafe {
        visit_guarded_children(base, meta, |child| {
            gos_rt_rc_retain(child);
        });
    }
}

/// Heap-box a multi-slot aggregate that is a user-enum variant payload:
/// allocate an RC cell carrying `meta` (an `RC_KIND_STRUCT` child-word list),
/// copy `size` bytes from `src`, and retain every RC child the box now
/// co-owns. The enum's variant meta lists this box's slot as a child, so the
/// enum's release frees the box; the box's own release walk then reclaims its
/// `String` / RC-node children exactly once. The retain balances the source
/// aggregate's scope-end teardown release, so the box keeps a live reference
/// even after the constructing frame returns. Inside a `region { … }` the
/// bytes are bump-allocated and freed wholesale at pop, so the box is
/// meta-less and its children are not retained (region objects never run the
/// per-node teardown walk).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_enum_box_aggr(
    size: u64,
    meta: *const i64,
    src: *const u8,
) -> *mut u8 {
    let in_region = region_active();
    // SAFETY: `meta` is this shim's argument, null or a live meta table (C-ABI contract).
    let payload = unsafe { gos_rt_rc_alloc(size, if in_region { std::ptr::null() } else { meta }) };
    if payload.is_null() || src.is_null() {
        return payload;
    }
    // SAFETY: `payload` is a fresh block of `size` bytes, and `src` is this shim's `size`-byte
    // argument (C-ABI contract).
    unsafe { std::ptr::copy_nonoverlapping(src, payload, size as usize) };
    if in_region {
        return payload;
    }
    // SAFETY: `payload` is the fresh copy, laid out as `meta` describes.
    unsafe { share_copied_children(payload) };
    payload
}

/// Takes a share of every child the freshly copied node `payload` names, so
/// it holds its fields alongside the value it was copied from.
///
/// # Safety
/// `payload` is a live heap node whose payload is a copy laid out as its meta
/// describes.
unsafe fn share_copied_children(payload: *mut u8) {
    // SAFETY: `payload` is laid out as its meta describes (this function's contract).
    unsafe {
        visit_children_raw(payload, |c| {
            gos_rt_rc_retain(c);
        });
        // The copy co-owns any Vec child alongside its source.
        visit_vec_children(payload, |v| {
            crate::c_abi::vec::vec_retain_header(v.cast());
        });
        retain_weak_children(payload);
        clone_map_children(payload);
    }
}

/// The box a `Frozen` value, or an `impl Drop` type's record, is shared
/// through: a counted node holding a copy of the `size`-byte record at `src`,
/// laid out as `meta` describes, with a share of each of its counted fields.
/// The caller holds the node's one share.
///
/// With a nonzero `glue`, the box belongs to an `impl Drop` type: when its last
/// share goes, `glue` runs the type's `drop` over it at the next cleanup
/// point, and the release after that gives the fields back. Such a box is
/// never region storage, so a region's exit cannot free it unseen.
///
/// # Safety
/// `src` must name `size` readable bytes laid out for `meta`, a static layout,
/// and a nonzero `glue` is the address of a compiled function taking the box.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_drop_box_new(
    size: u64,
    meta: *const i64,
    src: *const u8,
    glue: usize,
) -> *mut u8 {
    if glue == 0 {
        // SAFETY: this shim's caller passes `meta` and `src` as `gos_rt_enum_box_aggr` takes them.
        let payload = unsafe { gos_rt_enum_box_aggr(size, meta, src) };
        // A box without drop glue is a `Frozen` value, which nothing writes, so
        // every thread reads the maps it holds without taking their locks.
        if !payload.is_null() && !meta.is_null() {
            // SAFETY: `payload` is the record just boxed, laid out as `meta` describes.
            unsafe {
                visit_layout_entry_slots(payload, meta, 0, |kind, _slot, child| {
                    if kind == gossamer_abi::rc::RC_CHILD_MAP && !child.is_null() {
                        crate::c_abi::map::map_freeze(&*child.cast());
                    }
                });
            }
        }
        return payload;
    }
    // A box whose `drop` must run lives on the heap even inside a region,
    // which would free it at its exit without running anything. One word
    // past the record holds the order the box was made in, which a
    // collection that finds boxes in a dead cycle drops them in.
    // SAFETY: `meta` is a live static layout (this shim's contract).
    let payload = unsafe { rc_alloc_global(size + DROP_STAMP_BYTES, meta) };
    if payload.is_null() {
        return payload;
    }
    // SAFETY: the block spans the record and the stamp word after it.
    unsafe {
        payload
            .add(size as usize)
            .cast::<u64>()
            .write_unaligned(next_drop_stamp());
    }
    if !src.is_null() {
        // SAFETY: `payload` is a fresh block of `size` bytes and `src` names
        // `size` readable bytes laid out for `meta` (this shim's contract).
        unsafe {
            std::ptr::copy_nonoverlapping(src, payload, size as usize);
            share_copied_children(payload);
        }
    }
    // SAFETY: `payload` is the fresh box this call made, and `glue` the
    // compiled drop glue (this shim's contract).
    unsafe { arm_drop_box(payload, glue, size) };
    payload
}

/// Heap-box a multi-slot aggregate the way [`gos_rt_enum_box_aggr`] does, for
/// a source that hands the box its own share of every child: the source is
/// read for the last time here and its child words are zeroed after the call,
/// so the box takes the counts the source held instead of minting new ones.
///
/// Inside a `region { … }` the box is region storage, which holds its
/// children without a count. The shares the source handed over then live in a
/// cell of their own that the region gives back at pop, the point the box's
/// storage goes away.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_enum_box_aggr_take(
    size: u64,
    meta: *const i64,
    src: *const u8,
) -> *mut u8 {
    if region_active() {
        // SAFETY: the arguments are this shim's own, passed through (C-ABI contract).
        let boxed = unsafe { gos_rt_enum_box_aggr(size, meta, src) };
        if src.is_null() || meta.is_null() {
            return boxed;
        }
        // SAFETY: `meta` is a live meta table (C-ABI contract).
        let shares = unsafe { rc_alloc_global(size, meta) };
        if !shares.is_null() {
            // SAFETY: `shares` is a fresh block of `size` bytes, and `src` is this shim's
            // `size`-byte argument (C-ABI contract).
            unsafe { std::ptr::copy_nonoverlapping(src, shares, size as usize) };
            // A child the region allocated carries no count, so the cell keeps
            // and gives back only the shares of children on the heap.
            // SAFETY: `shares` is the live cell just filled, laid out as `meta` describes, and
            // each slot the walk hands over is a child word inside it.
            unsafe {
                visit_entry_slots(shares, |_, slot, child| {
                    if !slot.is_null() && in_region_arena(child) {
                        slot.cast::<u64>().write_unaligned(0);
                    }
                });
            }
            region_release_at_pop(shares);
        }
        return boxed;
    }
    // SAFETY: `meta` is this shim's argument, null or a live meta table (C-ABI contract).
    let payload = unsafe { gos_rt_rc_alloc(size, meta) };
    if payload.is_null() || src.is_null() {
        return payload;
    }
    // SAFETY: `payload` is a fresh block of `size` bytes, and `src` is this shim's `size`-byte
    // argument (C-ABI contract).
    unsafe { std::ptr::copy_nonoverlapping(src, payload, size as usize) };
    payload
}

/// Makes the node `*slot` names one that slot alone holds, and each vector
/// the node holds one the node alone holds, so a write through a `&mut` view
/// of the node's payload reaches no other holder.
///
/// A node with another holder is copied: the slot takes a fresh node of
/// `size` payload bytes carrying a share of every child, and the old node
/// gives up the slot's share. A vector the node shares is replaced by a copy
/// of its own the same way, since a write through the view reaches its
/// storage. The slot's tag bits are kept.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_rc_make_unique(slot: *mut u64, size: u64) {
    if slot.is_null() {
        return;
    }
    // SAFETY: `slot` is this shim's argument, the live word a `&mut` names (C-ABI contract).
    let word = unsafe { slot.read() };
    let node = untag_rc(word as *mut u8);
    if node.is_null() || is_odd_string_repr(node) || in_region_arena(node) {
        return;
    }
    // SAFETY: `node` is the live counted node the slot holds.
    let h = unsafe { header_ptr(node) };
    // SAFETY: `h` is the header of the live node `node`.
    let held_elsewhere = unsafe { strong_count(h) > 1 || is_shared(h) };
    // SAFETY: `node` is a live counted node (checked above).
    let node = if held_elsewhere && unsafe { is_copy_blob(node) } {
        // A carrier's payload is a copy blob, which the slot's holders give
        // back by its owner mark, so its copy is a copy blob too.
        // SAFETY: `h` is the header of the live node `node`.
        let meta = unsafe { meta_of(h) };
        // SAFETY: `node` holds `size` payload bytes laid out for `meta`; the
        // copy retains the children it now shares.
        let copy = unsafe { gos_rt_rc_alloc_copy(size, meta, node) };
        if copy.is_null() {
            return;
        }
        // SAFETY: the slot is live, and its reference of `node` passes to `copy`.
        unsafe {
            slot.write(copy as u64 | (word & 6));
            gos_rt_rc_release(node);
        }
        copy
    } else if held_elsewhere {
        // SAFETY: `h` is the header of the live node `node`.
        let meta = unsafe { meta_of(h) };
        // SAFETY: `meta` is the node's own meta table.
        let copy = unsafe { rc_alloc_global(size, meta) };
        if copy.is_null() {
            return;
        }
        // SAFETY: both nodes hold `size` payload bytes, and the headers are live.
        unsafe {
            std::ptr::copy_nonoverlapping(node, copy, size as usize);
            // The copy is a value of its own, so a pending `drop` stays with
            // the box it was armed on.
            if !is_armed(h) {
                (*header_ptr(copy)).disc = (*h).disc;
            }
            visit_children_raw(copy, |c| {
                gos_rt_rc_retain(c);
            });
            visit_vec_children(copy, |v| {
                crate::c_abi::vec::vec_retain_header(v.cast());
            });
            retain_weak_children(copy);
            clone_map_children(copy);
            slot.write(copy as u64 | (word & 6));
            gos_rt_rc_release(node);
        }
        copy
    } else {
        node
    };
    // SAFETY: `node` is the live node the slot alone holds now.
    unsafe {
        visit_entry_slots(node, |kind, at, child| {
            if kind != gossamer_abi::rc::RC_CHILD_VEC || at.is_null() || child.is_null() {
                return;
            }
            let vec = child.cast::<crate::c_abi::vec::GosVec>();
            if crate::c_abi::vec::vec_rc(&*vec) <= 1 {
                return;
            }
            let own = crate::c_abi::string::gos_rt_vec_clone(vec);
            at.cast::<*mut crate::c_abi::vec::GosVec>()
                .write_unaligned(own);
            crate::c_abi::map::gos_rt_vec_free(vec);
        });
    }
}

/// Copy a by-value aggregate's slot bytes into the RC cell a `Weak` observes:
/// allocate a headered cell carrying `meta` (an `RC_KIND_STRUCT` child-word
/// list), copy `size` bytes from `src`, and retain every RC child the cell now
/// co-owns. The caller's frame owns the returned strong reference and releases
/// it at scope end, at which point the outstanding weak count keeps the cell
/// allocated until the last `Weak` is released.
///
/// The cell is a copy blob, so each `Option` holding an upgraded value retains
/// and releases it through the slot helpers.
///
/// It is always allocated globally, never bump-allocated in an enclosing
/// `arena { … }`: weak liveness is per-object, and a region block reclaims its
/// slab wholesale without individual accounting.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_rc_weak_cell(
    size: u64,
    meta: *const i64,
    src: *const u8,
) -> *mut u8 {
    let total = (size as usize).saturating_add(RC_HEADER_SIZE);
    // A blob is told apart by its layout, so a value of plain words has one too.
    let meta = if meta.is_null() {
        LEAF_BLOB_META.as_ptr()
    } else {
        meta
    };
    let Some(meta_id) = meta_intern(meta) else {
        return std::ptr::null_mut();
    };
    let h = owner_blob_header(total, true);
    if h.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: `h` is the header of a fresh zeroed block.
    unsafe {
        (*h).strong = 1;
        (*h).weak = AtomicU8::new(0);
        (*h).disc = COPY_BLOB_DISC;
        (*h).meta_id = meta_id;
    }
    rc_live_inc();
    crate::c_abi::ledger::rc_alloc(size as usize, 0, false, false);
    // SAFETY: the payload begins one header past the block's header.
    let payload = unsafe { h.cast::<u8>().add(RC_HEADER_SIZE) };
    if src.is_null() {
        return payload;
    }
    // SAFETY: `src` addresses `size` bytes of the source aggregate's slots and
    // the fresh cell cannot overlap it.
    unsafe { std::ptr::copy_nonoverlapping(src, payload, size as usize) };
    // SAFETY: the header's meta describes the payload words just written.
    unsafe {
        visit_children_raw(payload, |c| {
            gos_rt_rc_retain(c);
        });
        visit_vec_children(payload, |v| {
            crate::c_abi::vec::vec_retain_header(v.cast());
        });
        retain_weak_children(payload);
        clone_map_children(payload);
    }
    payload
}

/// Retain every RC child `payload` names through its header meta - a `String`
/// (`gos_rt_str_retain`) or RC-node (`gos_rt_rc_retain`) child. Used after a
/// multi-slot aggregate enum payload is materialised by value into a match
/// binding: the binding co-owns the box's children, so its scope-end teardown
/// release is balanced by this retain. `payload` is the box pointer; its
/// children are the same pointers the binding now aliases. Null-safe; a
/// region-arena box is left untouched.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_rc_retain_children(payload: *mut u8) {
    let base = untag_rc(payload);
    if base.is_null() || in_region_arena(base) {
        return;
    }
    // SAFETY: `base` is non-null and outside the region arena (checked above), this shim's live
    // counted argument (C-ABI contract).
    unsafe {
        visit_children_raw(base, |c| {
            gos_rt_rc_retain(c);
        });
        // The binding co-owns any Vec child alongside the box.
        visit_vec_children(base, |v| {
            crate::c_abi::vec::vec_retain_header(v.cast());
        });
        retain_weak_children(base);
    }
}

/// Zero the `(disc, payload)` word pairs a guarded meta names within the
/// aggregate slots at `base`. Entry-block initialisation: without it the
/// first release-before-reassignment walk would read stack garbage, and a
/// garbage word that happens to equal a live copy-blob address would be
/// spuriously released. Null-safe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_aggr_zero_guarded(base: *mut u8, meta: *const i64) {
    if base.is_null() || meta.is_null() {
        return;
    }
    // SAFETY: `meta` is this shim's `i64` argument, non-null (checked above), live for the call
    // (C-ABI contract).
    let entry_count = unsafe { *meta.add(1) };
    for i in 0..entry_count.max(0) {
        // SAFETY: `meta` is this shim's `i64` argument, non-null (checked above), live for the
        // call (C-ABI contract).
        let gate = unsafe { *meta.add(2 + (i as usize) * 3) };
        // SAFETY: `meta` is this shim's `i64` argument, non-null (checked above), live for the
        // call (C-ABI contract).
        let disc_word = unsafe { *meta.add(3 + (i as usize) * 3) };
        // SAFETY: `meta` is this shim's `i64` argument, non-null (checked above), live for the
        // call (C-ABI contract).
        let payload_word = unsafe { *meta.add(4 + (i as usize) * 3) };
        if gate >= 0 && disc_word >= 0 {
            // Write a discriminant that fails every gate (no entry gates
            // on a negative disc), so an accidental read of the
            // not-yet-assigned field never sees a live payload. For the
            // Option/Result encoding -1 is no valid variant; the real
            // first assignment overwrites it.
            // SAFETY: `disc_word` names a word inside `base`, laid out as `meta` describes (C-ABI
            // contract).
            unsafe { *(base.add(disc_word as usize * 8) as *mut i64) = -1 };
        }
        // SAFETY: `payload_word` names a word inside `base`, laid out as `meta` describes (C-ABI
        // contract).
        unsafe { *(base.add(payload_word as usize * 8) as *mut i64) = 0 };
    }
}

/// The two-word carrier an `Option` field held in one word at `slot` stands
/// for: zero is `None`, any other word the `Some` payload. The compiled tiers
/// inline the same decode.
///
/// # Safety
/// `slot` must address one readable word.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_niche_option_load(slot: *const i64) -> i128 {
    // SAFETY: `slot` addresses one word (C-ABI contract).
    let [disc, payload] = unsafe { crate::c_abi::desc_cmp::niche_carrier(slot.cast()) };
    i128::from(disc as u64) | (i128::from(payload as u64) << 64)
}

/// Stores the two-word carrier `value` into an `Option` field held in one
/// word at `slot`: the `Some` payload, or zero for `None`.
///
/// # Safety
/// `slot` must address one writable word.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_niche_option_store(slot: *mut i64, value: i128) {
    let disc = value as i64;
    let payload = (value >> 64) as i64;
    // SAFETY: `slot` addresses one word (C-ABI contract).
    unsafe { slot.write_unaligned(if disc == 0 { payload } else { 0 }) };
}

/// Release the payload of the by-value `{disc, payload}` Option/Result at
/// `slot` when it carries a validated copy-blob owner. Companion to
/// [`gos_rt_option_slot_retain`]; used when an option holder dies, is
/// overwritten, or an owning field slot is replaced. Null-safe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_option_slot_release(slot: *const i64) {
    // A slot or payload in region storage is reclaimed by its region's pop,
    // which may already have run: the addresses decide before either is read.
    if slot.is_null() || in_region_arena(slot.cast()) {
        return;
    }
    // SAFETY: `slot` is this shim's two-word carrier argument, non-null (checked above; C-ABI
    // contract).
    let payload = unsafe { slot_payload(slot) };
    // SAFETY: `payload` is non-null, a candidate the blob probe accepts.
    if !payload.is_null() && unsafe { is_copy_blob(payload) } {
        // SAFETY: `payload` is a copy blob whose share the slot held.
        unsafe { gos_rt_rc_release(payload) };
        // Null the payload word so a second release of the same slot
        // (consumption-site release + the unconditional return-sweep)
        // is a no-op instead of a double-free - the same null-out
        // discipline the local-release pass uses. A later allocation can
        // reuse this address, so the explicit null-out
        // remains the second-release guard for this slot.
        // SAFETY: `slot` is this shim's `i64` argument, non-null (checked above), live for the
        // call (C-ABI contract).
        unsafe { *slot.add(1).cast_mut() = 0 };
    }
}

/// The payload word of the two-word carrier at `slot`, as the pointer compiled
/// code stored there as an integer.
///
/// # Safety
/// `slot` addresses two readable words.
unsafe fn slot_payload(slot: *const i64) -> *mut u8 {
    // SAFETY: as this function's contract states.
    let word = unsafe { *slot.add(1) };
    std::ptr::with_exposed_provenance_mut(word as usize)
}

/// Moves the copy blob in the by-value `{disc, payload}` Option/Result at
/// `slot` to the binding its payload words were just copied into: the binding
/// takes the blob's child references, the slot's payload word is cleared, and
/// the blob itself is freed when nothing else holds it. Answers 1 when it
/// moved them, 0 when the payload is not a counted blob, so the binding still
/// needs references of its own. Null-safe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_option_slot_take(slot: *mut i64) -> i64 {
    if slot.is_null() || in_region_arena(slot.cast()) {
        return 0;
    }
    // SAFETY: `slot` is this shim's two-word carrier argument, non-null (checked above; C-ABI
    // contract).
    let payload = unsafe { slot_payload(slot) };
    // SAFETY: `payload` is non-null, a candidate the blob probe accepts.
    if payload.is_null() || !unsafe { is_copy_blob(payload) } {
        return 0;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        // The slot is emptied first, so no later release of it reaches the blob.
        // SAFETY: `slot` is this shim's argument, non-null (checked above), live for the call.
        unsafe { *slot.add(1) = 0 };
        // SAFETY: `payload` is a copy blob whose reference the slot held and whose words the
        // binding now holds.
        unsafe { release_blob_moved(payload) };
        1
    }
    // The wasm runtime frees blobs only through their release, so the binding keeps
    // references of its own and the slot's later release gives the blob back.
    #[cfg(target_arch = "wasm32")]
    {
        0
    }
}

/// Retain the payload of the by-value `{disc, payload}` Option/Result at
/// `slot` when the discriminant reads 0 (`Some`/`Ok`) and the payload is a
/// copy-blob owner. Used when an aliased option value is stored into
/// an owning aggregate slot. Null-safe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_option_slot_retain(slot: *const i64) {
    if slot.is_null() {
        return;
    }
    // SAFETY: `slot` is this shim's two-word carrier argument, non-null (checked above; C-ABI
    // contract).
    let payload = unsafe { slot_payload(slot) };
    // SAFETY: `payload` is non-null, a candidate the blob probe accepts.
    if !payload.is_null() && unsafe { is_copy_blob(payload) } {
        // SAFETY: `payload` is a live copy blob.
        unsafe { gos_rt_rc_retain(payload) };
    }
}

/// Release the payload of the by-value `{disc, payload}` Option/Result at
/// `slot` only when it is `Some` / `Ok` and the payload is a copy-blob owner:
/// an `Err` payload that is not a copy blob is given back through its own
/// kind, and may already be gone when the slot is. Null-safe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_option_slot_release_ok(slot: *const i64) {
    // SAFETY: `slot` is non-null (checked first) and this shim's two-word carrier argument (C-ABI
    // contract).
    if slot.is_null() || unsafe { *slot } != 0 {
        return;
    }
    // SAFETY: `slot` is this shim's argument, live for the call (C-ABI contract); non-null,
    // checked above.
    unsafe { gos_rt_option_slot_release(slot) };
}

/// Release the payload of the by-value `{disc, payload}` Result at `slot` only
/// when it is `Err` and the payload is a copy-blob owner: an `Ok` payload that
/// is not a copy blob may be a number, which names no memory. Null-safe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_option_slot_release_err(slot: *const i64) {
    // SAFETY: `slot` is non-null (checked first) and this shim's two-word carrier argument (C-ABI
    // contract).
    if slot.is_null() || unsafe { *slot } == 0 {
        return;
    }
    // SAFETY: `slot` is this shim's argument, live for the call (C-ABI contract); non-null,
    // checked above.
    unsafe { gos_rt_option_slot_release(slot) };
}

/// Retain the payload of the by-value `{disc, payload}` Result at `slot` only
/// when it is `Err` and the payload is a copy-blob owner. Companion to
/// [`gos_rt_option_slot_release_err`]. Null-safe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_option_slot_retain_err(slot: *const i64) {
    // SAFETY: `slot` is non-null (checked first) and this shim's two-word carrier argument (C-ABI
    // contract).
    if slot.is_null() || unsafe { *slot } == 0 {
        return;
    }
    // SAFETY: `slot` is this shim's argument, live for the call (C-ABI contract); non-null,
    // checked above.
    unsafe { gos_rt_option_slot_retain(slot) };
}

/// Retain the payload of the by-value `{disc, payload}` Option/Result at
/// `slot` only when it is `Some` / `Ok` and the payload is a copy-blob owner.
/// Used when a combinator answers its receiver's value unchanged, so the
/// answer holds the same blob: an `Err` arm there is the combinator's own
/// fresh error, which the answer already owns. Null-safe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_option_slot_retain_ok(slot: *const i64) {
    // SAFETY: `slot` is non-null (checked first) and this shim's two-word carrier argument (C-ABI
    // contract).
    if slot.is_null() || unsafe { *slot } != 0 {
        return;
    }
    // SAFETY: `slot` is this shim's argument, live for the call (C-ABI contract); non-null,
    // checked above.
    unsafe { gos_rt_option_slot_retain(slot) };
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod take_tests {
    use super::*;
    use crate::c_abi::gos_rt_vec_free;
    use crate::c_abi::vec::{gos_rt_vec_new, vec_rc};

    static TWO_VECS: [i64; 6] = [
        RC_KIND_STRUCT,
        1,
        0,
        2,
        gossamer_abi::rc::RC_CHILD_VEC << gossamer_abi::rc::RC_CHILD_KIND_SHIFT,
        (gossamer_abi::rc::RC_CHILD_VEC << gossamer_abi::rc::RC_CHILD_KIND_SHIFT) | 1,
    ];

    fn boxed_pair() -> (
        *mut crate::c_abi::GosVec,
        *mut crate::c_abi::GosVec,
        *mut u8,
    ) {
        let a = gos_rt_vec_new(8);
        let b = gos_rt_vec_new(8);
        let blob = counted_words(&[a as i64, b as i64], &TWO_VECS);
        (a, b, blob)
    }

    fn count(v: *mut crate::c_abi::GosVec) -> u16 {
        // SAFETY: each test reads a vector's count only before its last free.
        vec_rc(unsafe { &*v })
    }

    #[test]
    fn a_taken_box_hands_its_vectors_over_and_empties_the_slot() {
        let (a, b, blob) = boxed_pair();
        let mut slot = [0, blob as i64];
        // SAFETY: `slot` is a two-word carrier holding the box's reference.
        assert_eq!(unsafe { gos_rt_option_slot_take(slot.as_mut_ptr()) }, 1);
        assert_eq!(slot[1], 0);
        assert_eq!((count(a), count(b)), (1, 1));
        // SAFETY: as above; an emptied slot releases nothing.
        unsafe { gos_rt_option_slot_release(slot.as_ptr()) };
        assert_eq!((count(a), count(b)), (1, 1));
        // SAFETY: the binding's references, given back once.
        unsafe {
            gos_rt_vec_free(a);
            gos_rt_vec_free(b);
        }
    }

    #[test]
    fn a_box_held_elsewhere_gives_the_binding_references_of_its_own() {
        let (a, b, blob) = boxed_pair();
        // SAFETY: `blob` is live; this is a second holder's reference.
        unsafe { gos_rt_rc_retain(blob) };
        let mut slot = [0, blob as i64];
        // SAFETY: `slot` is a two-word carrier holding one of the box's references.
        assert_eq!(unsafe { gos_rt_option_slot_take(slot.as_mut_ptr()) }, 1);
        assert_eq!(slot[1], 0);
        assert_eq!((count(a), count(b)), (2, 2));
        // SAFETY: the second holder's reference, its last.
        unsafe { gos_rt_rc_release(blob) };
        assert_eq!((count(a), count(b)), (1, 1));
        // SAFETY: the binding's references, given back once.
        unsafe {
            gos_rt_vec_free(a);
            gos_rt_vec_free(b);
        }
    }

    #[test]
    fn a_slot_without_a_counted_box_is_left_as_it_is() {
        let mut slot = [1, 0];
        // SAFETY: `slot` is a two-word carrier with no payload.
        assert_eq!(unsafe { gos_rt_option_slot_take(slot.as_mut_ptr()) }, 0);
        assert_eq!(slot, [1, 0]);
        // SAFETY: a null slot is accepted.
        assert_eq!(unsafe { gos_rt_option_slot_take(std::ptr::null_mut()) }, 0);
    }
}
