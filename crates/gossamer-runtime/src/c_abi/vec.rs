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

use rustc_hash::FxHashMap;

use super::*;
use kind_ops::{self, Kind};

pub(crate) mod mapped;

/// A vector returned on one branch remains this frame's on other branches.
///
/// # Safety
/// `owned` is null or this frame's live vector share; `returned` is the live
/// allocation transferred to the caller. Equal pointers transfer that share.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_free_unless_returned(
    owned: *mut GosVec,
    returned: *mut GosVec,
) {
    if owned != returned {
        // SAFETY: the unequal `owned` is the frame's remaining share.
        unsafe { gos_rt_vec_free(owned) };
    }
}

// ---------------------------------------------------------------
// Vec runtime - a `{ elem_bytes, len, cap, ptr }` struct
// ---------------------------------------------------------------

// A vector whose element kind says STRING holds strings this runtime
// allocated, so its teardown frees them through the typed entry point: the
// untyped one re-derives what the kind already records, by asking the
// allocator whether the bytes in front of each body may be read.

/// Element kind tag carried in the `GosVec` header so
/// `gos_rt_vec_free` can free element payloads instead of just the
/// backing byte buffer. Default `0` (primitive) preserves the
/// shallow-free behaviour every existing call site assumes; typed
/// vecs created via `gos_rt_vec_new_typed` opt in to deep free.
///
/// Encoding is deliberately small (one byte) so the field fits in
/// the existing 4-byte padding between `elem_bytes` (u32) and
/// `ptr` (8-byte aligned pointer). Adding it does not change the
/// struct size, the offset of `ptr`, or the offset of `len` - all
/// of which the codegen reads at fixed offsets.
pub mod vec_elem_kind {
    /// Element payload is a primitive value owning no other heap
    /// memory (i64, f64, u8, bool, etc.). Shallow free of the
    /// backing buffer is correct.
    pub const PRIMITIVE: u8 = 0;
    /// Element is a `*mut c_char` cstring; each element is freed
    /// via `gos_rt_str_free` before the buffer itself is reclaimed.
    pub const STRING: u8 = 1;
    /// Element is a `*mut GosVec`; each element is recursively
    /// freed via `gos_rt_vec_free`.
    pub const VEC: u8 = 2;
    /// Element is a `*mut GosMap`; each element is freed via
    /// `gos_rt_map_free`.
    pub const MAP: u8 = 3;
    /// Element is a `*mut GosError`; each element is freed via
    /// `gos_rt_error_free`.
    pub const ERROR: u8 = 4;
    /// Element is a multi-slot struct/tuple stored inline whose option
    /// payload words may hold copy-blob pointers. The per-type guarded
    /// meta lives in the Vec's versioned owner carrier; `gos_rt_vec_free`
    /// releases each element's guarded children, and `gos_rt_vec_push`
    /// retains them when the element bytes are copied in.
    pub const AGGR_GUARDED: u8 = 5;
    /// Element is a multi-slot struct/tuple stored inline whose slots
    /// embed heap pointers (runtime strings / nested vecs) OWNED by the
    /// vec. The per-vec slot layout lives in the versioned owner carrier
    /// ([`super::vec::vec_slot_children`]); `gos_rt_vec_free` deep-frees
    /// each live child even when the vec was never iterated (the
    /// early-`break` path), and `gos_rt_vec_push` retains the copied
    /// slot's children. Set via [`super::vec::vec_set_slot_children`] by
    /// runtime materializer shims - never by codegen.
    pub const AGGR_OWNED: u8 = 6;
    /// Slot-child kind (NOT a vec-level `elem_kind`): the slot word holds
    /// a reference-counted heap node - a user enum or struct pointer
    /// (possibly tag-bit-encoded) - retained via `gos_rt_rc_retain` and
    /// released via `gos_rt_rc_release`, both of which mask the low tag
    /// bits and walk the node's own child meta. Used inside `AGGR_OWNED`
    /// slot-children layouts for an aggregate element's enum/struct
    /// fields.
    pub const RC_NODE: u8 = 7;
    /// Element is a reference-counted heap node pointer (a payload-bearing
    /// user enum, possibly tag-bit-encoded) OWNED by the vec: a push moves
    /// the frame's share in (the MIR treats `gos_rt_vec_push` as consuming,
    /// same as `STRING` elements), `gos_rt_vec_free` releases each element
    /// via `gos_rt_rc_release`, and a storage duplication (clone / slice)
    /// retains each copied element so both storages own their shares. Set
    /// via [`super::vec::gos_rt_vec_mark_rc_elems`], emitted by the MIR
    /// lowering right after constructing a vec of payload-enum elements.
    pub const RC_ENUM: u8 = 8;
    /// Element is an aggregate - a struct, tuple, or fixed array - held
    /// inline in the storage whose slots own no heap children, and which
    /// occupies a single slot. Its slot address is the value, so a read
    /// that hands the element to the program copies the slot block out;
    /// the width alone cannot say this, since a one-word scalar element
    /// is the value itself. Shallow free of the buffer is correct.
    pub const AGGR_FLAT: u8 = 10;
    /// Slot-child kind (NOT a vec-level `elem_kind`): the slot word holds
    /// a `*mut GosSet`. A `GosSet` carries no count of its holders, so a
    /// copied slot takes a table of its own via `gos_rt_set_clone` and the
    /// vec's teardown frees the one it holds via `gos_rt_set_free` - the
    /// same contract [`MAP`] carries inside an `AGGR_OWNED` layout.
    pub const SET: u8 = 11;
    /// Element is a `*mut GosJson` handle into a parsed document. Each handle
    /// holds a share of the document's tree, so `gos_rt_vec_free` gives every
    /// one back - without it a vector of children keeps the whole document
    /// alive for as long as the program runs.
    pub const JSON: u8 = 12;
    /// Slot-child kind: the slot word holds a `*mut GosDeque` (a `Deque`,
    /// `Queue`, or `Stack`). The header carries no count of its holders, so a
    /// copied slot takes a store of its own via `gos_rt_deque_clone` and the
    /// vec's teardown frees the one it holds via `gos_rt_deque_free`.
    pub const DEQUE: u8 = 13;
    /// Slot-child kind: the slot word holds a heap (`MinHeap` / `MaxHeap`), a
    /// `GosVec` written in place, so a copied slot takes a heap of its own via
    /// `gos_rt_vec_clone` and the vec's teardown frees the one it holds.
    pub const HEAP: u8 = 14;
    /// Slot-child kind: the slot word holds a share of a lazy iterator handle.
    /// Its holders advance one cursor, so a copied slot takes a share and the
    /// teardown gives one back.
    pub const ITER: u8 = 15;
    /// Slot-child kind: as [`ITER`], for the two-word pair state `zip` and
    /// `enumerate` build.
    pub const ITER_PAIR: u8 = 16;
    /// Element is a `Weak` reference holding one weak share of its target:
    /// a push moves the frame's weak share in, a copy of the storage takes
    /// one per element, and `gos_rt_vec_free` gives each back. Also a
    /// slot-child kind, for a `Weak` field of an `AGGR_OWNED` element.
    pub const WEAK: u8 = 17;
    /// Element is a one-, two-, or four-byte two's-complement integer
    /// (`i8`, `i16`, `i32`) that a read sign-extends to the word compiled
    /// code computes in. Owns nothing, as [`PRIMITIVE`]; a narrow element of
    /// any other kind is unsigned and zero-extends.
    pub const SIGNED: u8 = 18;
    /// Element is a four-byte `f32`. Compiled code carries an `f32` as the
    /// `f64` holding the same value, so a read widens it to that `f64`'s
    /// bits and a write narrows them back. Owns nothing, as [`PRIMITIVE`].
    pub const F32: u8 = 19;
}

/// The elements of a non-empty float vec as `f64`s: borrowed where they are
/// already words, widened where the vec packs `f32`s.
///
/// Reached from the sequence shims, which are native-only.
///
/// # Safety
/// `v` holds `len` initialised elements of `elem_bytes` at a non-null `ptr`.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) unsafe fn vec_f64_elems(v: &GosVec) -> std::borrow::Cow<'_, [f64]> {
    let len = usize::try_from(v.len).unwrap_or(0);
    if vec_packs_f32(v) {
        let bits = (0..len).map(|i| {
            // SAFETY: `i` is below the vec's length (contract).
            let word = unsafe { vec_elem_load_i64(v, i as i64) };
            f64::from_bits(word as u64)
        });
        return std::borrow::Cow::Owned(bits.collect());
    }
    // SAFETY: a vec of word floats holds `len` initialised `f64`s at `ptr` (contract).
    std::borrow::Cow::Borrowed(unsafe { std::slice::from_raw_parts(v.ptr.cast::<f64>(), len) })
}

/// Whether `v` holds its elements as four-byte `f32`s.
pub(crate) fn vec_packs_f32(v: &GosVec) -> bool {
    v.elem_kind == vec_elem_kind::F32 && v.elem_bytes == 4
}

/// The word compiled code carries for the `f32` with `bits`: the bits of the
/// `f64` holding the same value.
pub(crate) fn f32_bits_to_word(bits: u32) -> i64 {
    f64::from(f32::from_bits(bits)).to_bits() as i64
}

/// The `f32` bits of the value a word carrying an `f32` holds.
pub(crate) fn word_to_f32_bits(word: i64) -> u32 {
    (f64::from_bits(word as u64) as f32).to_bits()
}

#[repr(C)]
pub struct GosVec {
    pub len: i64,
    pub cap: i64,
    pub elem_bytes: u32,
    /// Element-kind tag (see [`vec_elem_kind`]) so `gos_rt_vec_free`
    /// can deep-free pointer-bearing element types. Sits in the
    /// padding before `ptr` so the struct layout (size, ptr offset,
    /// len offset) is unchanged from prior 0.5 releases.
    pub elem_kind: u8,
    /// Header flags (was `_reserved[0]`, struct offset 21), a small
    /// bitfield: `VEC_REGION_FLAG` when this header and its buffer live
    /// in an arena slab (so `gos_rt_vec_free` skips them), and
    /// `VEC_SPLIT_FLAG` when `ptr` points at a separately-allocated
    /// buffer rather than the inline one that rides with the header (so
    /// `gos_rt_vec_free` knows to reclaim that buffer on its own). The
    /// two are mutually exclusive: region vecs never split.
    pub region_flag: std::sync::atomic::AtomicU8,
    /// Strong refcount of a non-region Vec - an actual `AtomicU16` so its
    /// atomic loads/stores are sound. (A prior `[u8; 3]` reinterpret-cast to
    /// `AtomicU16` tripped Miri's Stacked-Borrows model: a read-only,
    /// single-byte-provenance pointer cannot be retagged for atomic
    /// read-write access.) Same offset (22) and size as the bytes it
    /// replaces, so `ptr` stays at offset 24 and the layout is unchanged.
    pub rc: std::sync::atomic::AtomicU16,
    pub ptr: SyncRawPtr<u8>,
    /// What only some vectors carry: their element layout, or the record of
    /// a lazy iterator watching them (see [`SideWord`]).
    pub side: SideWord,
}

// The header is one 40-byte allocator block on the 64-bit targets compiled
// code runs on, which reads the fields before `side` at fixed offsets.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<GosVec>() == 40);

/// Low bit of a side word that names a [`VecOwner`] rather than a layout.
const SIDE_OWNER_TAG: usize = 1;

/// A header's side word: null, the static element layout of a vector whose
/// elements hold counted children, or, tagged in its low bit, the
/// [`VecOwner`] of a vector a lazy iterator has watched, which keeps the
/// layout it displaced.
///
/// A layout is a blob compiled code emits or a [`SlotLayout`] the runtime
/// declares: the guarded element meta of an [`vec_elem_kind::AGGR_GUARDED`]
/// vector, and the slot children `[count, (gate, disc_word, word, kind) *
/// count]` of any other. One atomic word holds both, so a thread reading a
/// shared vector's layout never finds an owner half installed.
#[repr(transparent)]
#[derive(Debug)]
pub struct SideWord(std::sync::atomic::AtomicPtr<u8>);

impl SideWord {
    /// A side word naming nothing.
    #[must_use]
    pub const fn none() -> Self {
        Self(std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()))
    }

    /// A side word naming the static layout `layout`.
    pub(crate) fn with_layout(layout: *const i64) -> Self {
        Self(std::sync::atomic::AtomicPtr::new(layout.cast_mut().cast()))
    }

    /// The owner a tagged `word` names.
    ///
    /// # Safety
    /// `word` was read from a live header's side word and carries the tag.
    unsafe fn owner_at<'a>(word: *mut u8) -> &'a VecOwner {
        // SAFETY: a tagged word names the owner of its header, which lives
        // as long as the header (contract).
        unsafe { &*word.map_addr(|at| at & !SIDE_OWNER_TAG).cast::<VecOwner>() }
    }

    /// The static element layout, read through the owner when there is one;
    /// null when the vector has none.
    #[inline]
    pub(crate) fn layout(&self) -> *const i64 {
        let word = self.0.load(std::sync::atomic::Ordering::Acquire);
        if word.addr() & SIDE_OWNER_TAG == 0 {
            return word.cast_const().cast();
        }
        // SAFETY: `word` is this live header's tagged side word.
        let owner = unsafe { Self::owner_at(word) };
        owner
            .layout
            .load(std::sync::atomic::Ordering::Acquire)
            .cast_const()
    }

    /// The owner of a watched vector.
    #[inline]
    fn owner(&self) -> Option<&VecOwner> {
        let word = self.0.load(std::sync::atomic::Ordering::Acquire);
        // SAFETY: a tagged `word` is this live header's side word.
        (word.addr() & SIDE_OWNER_TAG != 0).then(|| unsafe { Self::owner_at(word) })
    }

    /// [`Self::set_layout`] where the caller has the header to itself, so
    /// no other thread can install an owner meanwhile.
    pub(crate) fn set_layout_mut(&mut self, layout: *const i64) {
        let word = *self.0.get_mut();
        if word.addr() & SIDE_OWNER_TAG != 0 {
            // SAFETY: `word` is this live header's tagged side word.
            let owner = unsafe { Self::owner_at(word) };
            owner
                .layout
                .store(layout.cast_mut(), std::sync::atomic::Ordering::Release);
            return;
        }
        *self.0.get_mut() = layout.cast_mut().cast();
    }

    /// Names `layout` as the vector's static element layout.
    pub(crate) fn set_layout(&self, layout: *const i64) {
        let layout = layout.cast_mut();
        let mut word = self.0.load(std::sync::atomic::Ordering::Acquire);
        if word == layout.cast() {
            return;
        }
        loop {
            if word.addr() & SIDE_OWNER_TAG != 0 {
                // SAFETY: `word` is this live header's tagged side word.
                let owner = unsafe { Self::owner_at(word) };
                owner
                    .layout
                    .store(layout, std::sync::atomic::Ordering::Release);
                return;
            }
            match self.0.compare_exchange_weak(
                word,
                layout.cast(),
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(seen) => word = seen,
            }
        }
    }

    /// The owner of this vector, installed first when it has none.
    #[cfg(not(target_arch = "wasm32"))]
    fn watch(&self) -> &VecOwner {
        let mut word = self.0.load(std::sync::atomic::Ordering::Acquire);
        loop {
            if word.addr() & SIDE_OWNER_TAG != 0 {
                // SAFETY: `word` is this live header's tagged side word.
                return unsafe { Self::owner_at(word) };
            }
            let owner = new_vec_owner(word.cast_const().cast());
            let tagged = owner.cast::<u8>().map_addr(|at| at | SIDE_OWNER_TAG);
            match self.0.compare_exchange(
                word,
                tagged,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            ) {
                // SAFETY: `owner` is installed and lives as long as the header.
                Ok(_) => return unsafe { &*owner },
                Err(seen) => {
                    // SAFETY: `owner` was never published.
                    drop(unsafe { Box::from_raw(owner) });
                    word = seen;
                }
            }
        }
    }

    /// Frees the owner this word names, if any, leaving the layout it kept.
    ///
    /// # Safety
    /// The header holding this word is being freed and is held alone.
    unsafe fn release_owner(&self) {
        let word = self.0.load(std::sync::atomic::Ordering::Acquire);
        if word.addr() & SIDE_OWNER_TAG == 0 {
            return;
        }
        let owner = word.map_addr(|at| at & !SIDE_OWNER_TAG).cast::<VecOwner>();
        // SAFETY: `owner` is the record `watch` boxed for this header, which
        // nothing reads once the header goes.
        let owner = unsafe { Box::from_raw(owner) };
        self.0.store(
            owner
                .layout
                .load(std::sync::atomic::Ordering::Acquire)
                .cast(),
            std::sync::atomic::Ordering::Release,
        );
    }
}

/// The record of a vector a lazy iterator has watched: its allocation
/// identity and structural mutation count, which a borrowed iterator
/// snapshots, and the static layout its side word held before.
#[derive(Debug)]
pub struct VecOwner {
    /// Advanced by every structural mutation; compiled code that grows or
    /// shrinks a vector inline advances it through
    /// [`gos_rt_vec_note_mutation`].
    mutation_generation: std::sync::atomic::AtomicU64,
    /// Unique allocation identity, taken when the record is made.
    generation: u64,
    layout: std::sync::atomic::AtomicPtr<i64>,
}

#[cfg(not(target_arch = "wasm32"))]
static NEXT_VEC_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Identities a goroutine claims in one go, so a vector's allocation identity
/// stays unique across the process without a read-modify-write on every
/// construction.
#[cfg(not(target_arch = "wasm32"))]
const VEC_GENERATION_BLOCK: u64 = 1 << 16;

#[cfg(not(target_arch = "wasm32"))]
thread_local! {
    /// The identities this thread still holds: the next one to hand out and
    /// the end of its claimed block.
    static VEC_GENERATIONS: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
}

#[cfg(not(target_arch = "wasm32"))]
fn next_vec_generation() -> u64 {
    VEC_GENERATIONS.with(|held| {
        let (next, end) = held.get();
        if next < end {
            held.set((next + 1, end));
            return next;
        }
        let base = NEXT_VEC_GENERATION
            .fetch_add(VEC_GENERATION_BLOCK, std::sync::atomic::Ordering::Relaxed);
        held.set((base + 1, base + VEC_GENERATION_BLOCK));
        base
    })
}

#[cfg(not(target_arch = "wasm32"))]
fn new_vec_owner(layout: *const i64) -> *mut VecOwner {
    let owner = Box::into_raw(Box::new(VecOwner {
        mutation_generation: std::sync::atomic::AtomicU64::new(0),
        generation: next_vec_generation(),
        layout: std::sync::atomic::AtomicPtr::new(layout.cast_mut()),
    }));
    crate::c_abi::ledger::vec_owner_alloc(std::mem::size_of::<VecOwner>(), || {
        // SAFETY: `owner` is the block `Box::into_raw` just returned.
        unsafe { allocator_usable_bytes(owner.cast(), std::mem::size_of::<VecOwner>()) }
    });
    owner
}

/// Allocation capacity returned by the allocator that owns runtime Vec
/// storage. The runtime deliberately uses the system allocator under TSan,
/// Miri, fuzzing, and wasm, where a mimalloc query would be invalid; those
/// configurations report the exact requested layout size instead.
///
/// # Safety
///
/// `ptr` is a live block from the global allocator, or a mapped buffer of
/// `requested` bytes.
#[inline]
unsafe fn allocator_usable_bytes(ptr: *const u8, requested: usize) -> usize {
    if mapped::is_mapped(requested) {
        // SAFETY: a buffer of this size is one `mapped::map` or `remap` answered.
        return unsafe { mapped::usable(ptr) };
    }
    #[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
    {
        let _ = requested;
        // SAFETY: `ptr` was just returned by the process-wide mimalloc-backed
        // global allocator and remains live for this query.
        unsafe { libmimalloc_sys::mi_usable_size(ptr.cast_mut().cast()) }
    }
    #[cfg(any(tsan, miri, fuzzing, target_arch = "wasm32"))]
    {
        let _ = ptr;
        requested
    }
}

/// [`allocator_usable_bytes`] for an element buffer [`alloc_vec_buffer`]
/// answered.
///
/// # Safety
///
/// `data` is a live buffer [`alloc_vec_buffer`] answered for `bytes`.
#[inline]
unsafe fn buffer_usable_bytes(data: *const u8, bytes: usize) -> usize {
    // SAFETY: the caller's contract.
    unsafe { allocator_usable_bytes(data, bytes) }
}

/// Generation of this Vec allocation, or zero for one no lazy iterator has
/// watched. A diagnostic and testing hook.
#[must_use]
pub fn vec_owner_generation(v: &GosVec) -> u64 {
    v.side.owner().map_or(0, |owner| owner.generation)
}

/// The identity and structural mutation count a borrowed iterator checks:
/// zero for a vector no lazy iterator has watched. Lazy iterators, its
/// readers, are not built for wasm.
#[cfg(not(target_arch = "wasm32"))]
#[must_use]
pub(crate) fn vec_mutation_stamp(v: &GosVec) -> (u64, u64) {
    v.side.owner().map_or((0, 0), |owner| {
        (
            owner.generation,
            owner
                .mutation_generation
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    })
}

/// Gives a heap vector the owner its mutations are counted in, so a borrowed
/// iterator over it can tell when it changes. A region, frame, or window
/// header, and a string view, keeps none: the first is freed wholesale, the
/// next two own no record of their own, and a view is never resized; an
/// iterator over one checks its length alone.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn track_vec_mutations(v: &GosVec) {
    if vec_is_region(v) || vec_is_frame(v) || vec_is_window(v) || vec_is_str_view(v) {
        return;
    }
    v.side.watch();
    if vec_flags(v) & VEC_SIDE_FLAG == 0 {
        v.region_flag
            .fetch_or(VEC_SIDE_FLAG, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Mark a structural mutation of a live Vec header. A push needs none: it
/// changes the length, which a borrowed iterator checks as well.
#[inline]
pub(crate) fn bump_vec_mutation_generation(v: &mut GosVec) {
    use std::sync::atomic::Ordering::Relaxed;
    if let Some(owner) = v.side.owner() {
        // Only the thread holding the vector changes it, so no update is lost.
        let generation = owner.mutation_generation.load(Relaxed);
        owner
            .mutation_generation
            .store(generation.wrapping_add(1), Relaxed);
    }
}

/// Frees the owner `v` keeps for lazy iterators as its header goes.
///
/// # Safety
///
/// `v` is a header being freed, held alone.
pub(crate) unsafe fn drop_vec_side(v: &mut GosVec) {
    if vec_flags(v) & VEC_SIDE_FLAG == 0 {
        return;
    }
    v.region_flag
        .fetch_and(!VEC_SIDE_FLAG, std::sync::atomic::Ordering::Relaxed);
    // SAFETY: the header is being freed, held alone (contract).
    unsafe { v.side.release_owner() };
}

/// Records a structural mutation of the vector at `v`, for compiled code
/// that grows or shrinks one inline and finds `VEC_SIDE_FLAG` set.
///
/// # Safety
///
/// `v` is a live `Vec` the caller is writing.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_note_mutation(v: *mut GosVec) {
    if v.is_null() {
        return;
    }
    // SAFETY: `v` is live and written by this caller (contract).
    bump_vec_mutation_generation(unsafe { &mut *v });
}

/// `region_flag` bit marking a GosVec (and its backing buffer) as
/// arena-region-allocated: both live in region slabs, so `gos_rt_vec_free`
/// must skip them (they are freed wholesale at `arena_pop`).
const VEC_REGION_FLAG: u8 = 1;

/// `region_flag` bit marking a non-region GosVec whose `ptr` points at a
/// separately-allocated element buffer (grown past the inline capacity)
/// rather than the inline buffer that rides with the header. Set on the
/// first grow, or at construction for a capacity larger than the inline
/// buffer holds. `gos_rt_vec_free` reclaims that separate buffer only for
/// a split vec; an inline vec's buffer is freed with the header block.
const VEC_SPLIT_FLAG: u8 = 2;

/// `region_flag` bit marking a header whose side word names a [`VecOwner`]: a
/// vector a lazy iterator has watched. Compiled code tests it before recording
/// a mutation.
pub(crate) const VEC_SIDE_FLAG: u8 = gossamer_abi::VEC_SIDE_FLAG;

/// Header was allocated as `Box<GosVec>` without an unused inline buffer.
const VEC_COMPACT_HEADER_FLAG: u8 = 8;

/// `region_flag` bit marking a view of another vector's storage. Alone, a
/// borrowing view whose header lives in its caller's stack frame: it owns
/// neither its header nor its buffer, so `gos_rt_vec_free` leaves it alone.
/// With [`VEC_COMPACT_HEADER_FLAG`], a mutable window: a compact header whose
/// `ptr` points into another vec's buffer, which owns its header only; the
/// elements, the buffer, and the side record stay the parent's.
const VEC_FRAME_FLAG: u8 = 16;

/// The flags of a window header (see [`VEC_FRAME_FLAG`]).
const VEC_WINDOW_FLAGS: u8 = VEC_FRAME_FLAG | VEC_COMPACT_HEADER_FLAG;

/// `region_flag` bit marking a read-only view of a string's bytes: a compact
/// header whose `ptr` is the string's body. The view
/// owns its header and a share of that string, which keeps the bytes alive;
/// compiled code builds one only for a `Vec<u8>` it never writes.
const VEC_STR_VIEW_FLAG: u8 = 32;

/// `region_flag` bit marking a header whose buffer copies may share (see
/// [`vec_share`]): the one flag a write tests before it writes in place. A
/// write that finds it set and the buffer held alone clears it.
pub(crate) const VEC_SHARED_FLAG: u8 = 128;

/// The flags of a header [`vec_share`] makes: a compact header over a buffer
/// other headers hold too.
const VEC_SHARED_COPY_FLAGS: u8 = VEC_SPLIT_FLAG | VEC_COMPACT_HEADER_FLAG | VEC_SHARED_FLAG;

/// The flags that decide whether copies may share a header's buffer: they may
/// when it is split and none of the others but [`VEC_SHARED_FLAG`] is set.
const VEC_SHAREABLE_FLAGS: u8 =
    VEC_SHARED_FLAG | VEC_SPLIT_FLAG | VEC_REGION_FLAG | VEC_FRAME_FLAG | VEC_STR_VIEW_FLAG;

/// `region_flag` bit marking a header allocated in one block with its
/// element buffer: `[GosVec][buffer]` (with a size word between them where the
/// allocator needs one, see [`TAIL_SIZE_WORD`]). While the vec is not split,
/// `ptr` addresses that buffer; a grow past it splits the vec like an inline
/// one, and the tail is reclaimed with the header.
const VEC_TAIL_FLAG: u8 = 64;

/// Whether a tail block stores its buffer size after the header. mimalloc
/// frees a block without its size, so those builds skip the word and small
/// vecs fit a smaller size class. The other builds free through the system
/// allocator, which needs the size, and `cap` and `elem_bytes` can change
/// after a split, so they store it.
const TAIL_SIZE_WORD: bool = cfg!(any(tsan, miri, fuzzing, target_arch = "wasm32"));

/// Bytes ahead of a tail buffer: the header, and the size word where
/// [`TAIL_SIZE_WORD`] keeps one.
const TAIL_PREFIX_BYTES: usize = std::mem::size_of::<GosVec>() + if TAIL_SIZE_WORD { 8 } else { 0 };

// A caller reserving a header in its own frame sizes and aligns the slot by
// the ABI's figures.
const _: () = assert!(std::mem::size_of::<GosVec>() <= gossamer_abi::VEC_HEADER_BYTES);
const _: () = assert!(std::mem::align_of::<GosVec>() <= 8);

/// Element words held inline, immediately after the [`GosVec`] header, in a
/// single [`InlineVec`] allocation. Five words keeps the header and its
/// buffer in one 80-byte block; `inline-vec-words-8` remains available for
/// explicit A/B checks and wins when Cargo's `--all-features` also enables the
/// compatibility `inline-vec-words-6` flag, which leaves the default. The
/// trailing buffer is private to this runtime allocation; compiled code reads
/// only the header.
#[cfg(feature = "inline-vec-words-8")]
const INLINE_BUF_WORDS: usize = 8;
#[cfg(not(feature = "inline-vec-words-8"))]
const INLINE_BUF_WORDS: usize = 5;
const INLINE_BUF_BYTES: usize = INLINE_BUF_WORDS * 8;

/// A non-region `GosVec` header physically followed by its initial element
/// buffer, allocated as one `Box<InlineVec>`. `repr(C)` keeps `header` at
/// offset 0 so a `*mut GosVec` and a `*mut InlineVec` share an address and
/// every codegen path that reads header fields at fixed offsets is
/// unaffected. While the element count stays within the inline buffer,
/// `header.ptr` points into `buf` (one allocation, header and first
/// elements in one cache line); a push past the inline capacity moves `ptr`
/// to a separately-allocated buffer and sets [`VEC_SPLIT_FLAG`], after which
/// `buf` is unused space reclaimed with the header.
#[repr(C)]
pub(crate) struct InlineVec {
    pub(crate) header: GosVec,
    buf: [u64; INLINE_BUF_WORDS],
}

/// Inline element capacity for a given element width (how many elements of
/// `elem_bytes` fit in [`INLINE_BUF_BYTES`]). Zero for a zero or oversized
/// element width, which then always uses a separate buffer.
#[inline]
fn inline_cap(elem_bytes: u32) -> i64 {
    if elem_bytes == 0 || elem_bytes as usize > INLINE_BUF_BYTES {
        0
    } else {
        (INLINE_BUF_BYTES / elem_bytes as usize) as i64
    }
}

/// The ownership flags of `v`'s header. A copy sharing the buffer sets
/// [`VEC_SHARED_FLAG`] on the header it copies while other threads may read
/// that header, so the flags are read atomically.
#[inline]
pub(crate) fn vec_flags(v: &GosVec) -> u8 {
    v.region_flag.load(std::sync::atomic::Ordering::Relaxed)
}

/// Whether elements of `kind` can hold vectors. A vector of such elements
/// keeps them in a buffer of its own, never in the storage riding with its
/// header, so a copy can share the buffer and copy nested vectors one level
/// at a time, as they are written.
#[inline]
pub(crate) fn elem_kind_nests(kind: u8) -> bool {
    matches!(
        kind,
        vec_elem_kind::VEC | vec_elem_kind::AGGR_OWNED | vec_elem_kind::AGGR_GUARDED
    )
}

/// Moves `vec`'s elements out of the storage riding with its header into a
/// buffer of their own (see [`elem_kind_nests`]). Called while the vector is
/// still its builder's alone.
#[inline]
pub(crate) fn vec_move_to_buffer(vec: &mut GosVec) {
    if vec_is_split(vec)
        || vec_is_region(vec)
        || vec_is_window(vec)
        || vec_is_frame(vec)
        || vec_is_str_view(vec)
        || vec.cap <= 0
        || vec.ptr.is_null()
    {
        return;
    }
    let bytes = checked_buffer_bytes(vec.cap as usize, vec.elem_bytes as usize);
    let buf = alloc_vec_buffer(bytes);
    crate::c_abi::ledger::vec_split_alloc(bytes, || {
        // SAFETY: `buf` is the buffer `alloc_vec_buffer` just answered.
        unsafe { buffer_usable_bytes(buf, bytes) }
    });
    let live = vec.len.max(0) as usize * vec.elem_bytes as usize;
    if live > 0 {
        // SAFETY: both hold at least `live` bytes and do not overlap.
        unsafe { std::ptr::copy_nonoverlapping(vec.ptr.as_ptr(), buf, live) };
    }
    vec.ptr = SyncRawPtr::new(buf);
    *vec.region_flag.get_mut() |= VEC_SPLIT_FLAG;
}

/// Whether a copy of `v` can share its buffer: a buffer of its own, in no
/// region, under a header that owns it.
fn vec_buffer_shareable(v: &GosVec) -> bool {
    vec_is_split(v)
        && !vec_is_region(v)
        && !vec_is_window(v)
        && !vec_is_frame(v)
        && !vec_is_str_view(v)
        && !v.ptr.is_null()
        && v.elem_kind != vec_elem_kind::AGGR_GUARDED
}

/// `vec_unshare` for compiled code, which calls it before a write that
/// reaches a vector through another vector's element, and before the element
/// stores it lowers inline.
///
/// # Safety
///
/// `v` is null or a live `Vec` the caller is about to write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_unshare(v: *mut GosVec) {
    ffi_entry!({
        // SAFETY: forwarded from the caller.
        unsafe { vec_unshare(v) };
    });
}

/// [`gos_rt_vec_unshare`] for the nested vector element `index` of `v`,
/// which compiled code calls ahead of a loop that writes through that
/// element on every turn: a vector whose elements are not vectors, or an
/// index outside it, is left as it is. `v` already holds its buffer alone.
///
/// # Safety
///
/// `v` is null or a live `Vec` the caller is about to write through.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_unshare_at(v: *mut GosVec, index: i64) {
    ffi_entry!({
        // SAFETY: `v` is null or live (caller).
        let Some(vec) = (unsafe { v.as_ref() }) else {
            return;
        };
        if vec.elem_kind != vec_elem_kind::VEC
            || vec.elem_bytes != 8
            || vec.ptr.is_null()
            || !(0..vec.len).contains(&index)
        {
            return;
        }
        // SAFETY: `index` is below the length of a vector of one-word vector
        // elements.
        let child = unsafe { slot_read_word(vec.ptr.add(index as usize * 8)) };
        // SAFETY: a non-null element of a `VEC`-kind vector is a live `Vec`.
        unsafe { vec_unshare(child.cast()) };
    });
}

/// [`gos_rt_vec_unshare`] for `v` and every vector its elements hold, which
/// compiled code calls on a copy made while an iterator walks a vector nested
/// in the original: the original then keeps the elements the iterator reads.
///
/// # Safety
///
/// `v` is null or a live `Vec` the caller holds as its own copy.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_unshare_deep(v: *mut GosVec) {
    ffi_entry!({
        // SAFETY: forwarded from the caller.
        unsafe { vec_unshare_deep(v) };
    });
}

/// # Safety
///
/// As [`gos_rt_vec_unshare_deep`].
unsafe fn vec_unshare_deep(v: *mut GosVec) {
    // SAFETY: `v` is null or live (caller).
    unsafe { vec_unshare(v) };
    // SAFETY: `v` is null or live (caller).
    let Some(vec) = (unsafe { v.as_ref() }) else {
        return;
    };
    if vec.ptr.is_null() {
        return;
    }
    let len = vec.len.max(0) as usize;
    if vec.elem_kind == vec_elem_kind::VEC && vec.elem_bytes == 8 {
        for i in 0..len {
            // SAFETY: `i` is below the length of a vector of one-word vector
            // elements, each null or a live `Vec` that `v` now holds.
            unsafe { vec_unshare_deep(slot_read_word(vec.ptr.add(i * 8)).cast()) };
        }
        return;
    }
    let Some(children) = vec_slot_children(vec) else {
        return;
    };
    for i in 0..len {
        // SAFETY: `i` is below `v`'s length.
        let slot = unsafe { vec.ptr.add(i * vec.elem_bytes as usize) };
        // SAFETY: `children` describes `v`'s slots, and each live `VEC` child
        // is a live `Vec` that `v` now holds.
        unsafe {
            visit_slot_children(slot, children, |child, kind| {
                if kind == vec_elem_kind::VEC {
                    vec_unshare_deep(child.cast());
                }
            });
        }
    }
}

/// Whether no copy shares `v`'s buffer (see [`vec_share`]).
pub(crate) fn vec_holds_buffer_alone(v: &GosVec) -> bool {
    vec_flags(v) & VEC_SHARED_FLAG == 0
        || !vec_buffer_shareable(v)
        || buffer_holders(v.ptr.as_const_ptr()) == 1
}

/// Whether sharing `v`'s buffer is cheaper than copying its elements one by
/// one. True if the buffer is already shared, or the vector is long enough.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn vec_lends_cheaply(v: &GosVec) -> bool {
    const FIRST_SHARE_EARNED_BY: i64 = 8;
    vec_buffer_shareable(v)
        && !crate::c_abi::rc::region_is_active()
        && (vec_flags(v) & VEC_SHARED_FLAG != 0 || v.len >= FIRST_SHARE_EARNED_BY)
}

/// Whether copying `v` is cheaper than sharing its buffer. True for very short
/// vectors of plain data and strings, because the first share of a buffer
/// updates a table used by all threads.
fn vec_copies_cheaply(v: &GosVec) -> bool {
    const COPIED_BYTES: usize = 64;
    if vec_flags(v) & VEC_SHARED_FLAG != 0
        || checked_buffer_bytes(v.len.max(0) as usize, v.elem_bytes as usize) > COPIED_BYTES
    {
        return false;
    }
    match v.elem_kind {
        vec_elem_kind::PRIMITIVE
        | vec_elem_kind::SIGNED
        | vec_elem_kind::F32
        | vec_elem_kind::AGGR_FLAT
        | vec_elem_kind::STRING => true,
        vec_elem_kind::AGGR_OWNED => vec_slot_children(v).is_some_and(|children| {
            children
                .iter()
                .all(|child| child.kind == i64::from(vec_elem_kind::STRING))
        }),
        _ => false,
    }
}

/// A copy of `src` sharing its buffer, or `None` where a copy needs elements
/// of its own: one made in an open region, which frees its copies
/// wholesale, or of a vector whose buffer cannot be shared. Both vectors
/// then read the same elements until one writes, which gives the writer a
/// buffer of its own first (see [`vec_unshare`]).
///
/// # Safety
///
/// `src` is a live `Vec`.
pub(crate) unsafe fn vec_share(src: *const GosVec) -> Option<*mut GosVec> {
    // SAFETY: `src` is live (caller).
    let s = unsafe { &*src };
    // A header marked shared passed the tests of its shape on an earlier copy,
    // so one read of its flags settles them.
    let marked = vec_flags(s) & VEC_SHAREABLE_FLAGS == VEC_SHARED_FLAG | VEC_SPLIT_FLAG
        && s.elem_kind != vec_elem_kind::AGGR_GUARDED;
    if s.len <= 0
        || !(marked || (vec_buffer_shareable(s) && !vec_copies_cheaply(s)))
        || crate::c_abi::rc::region_is_active()
        || crate::c_abi::rc::in_region_arena(src.cast())
    {
        return None;
    }
    share_buffer(s.ptr.as_const_ptr());
    // The source's next write must find the buffer shared. Other threads may
    // read the source while it is copied, so the flag joins atomically, and
    // only when it is not set yet: a vector every worker copies would
    // otherwise take a write to its header line on each copy.
    if !marked && vec_flags(s) & VEC_SHARED_FLAG == 0 {
        s.region_flag
            .fetch_or(VEC_SHARED_FLAG, std::sync::atomic::Ordering::Relaxed);
    }
    let out = Box::into_raw(Box::new(GosVec {
        len: s.len,
        cap: s.cap,
        elem_bytes: s.elem_bytes,
        elem_kind: s.elem_kind,
        region_flag: std::sync::atomic::AtomicU8::new(VEC_SHARED_COPY_FLAGS),
        rc: std::sync::atomic::AtomicU16::new(1),
        ptr: s.ptr,
        side: SideWord::with_layout(s.side.layout()),
    }));
    if crate::c_abi::ledger::instrumentation_armed() {
        record_shared_copy(out);
    }
    Some(out)
}

/// Counts the header `out`, which [`vec_share`] just made, in the ledger.
#[cold]
#[inline(never)]
fn record_shared_copy(out: *mut GosVec) {
    crate::c_abi::ledger::vec_inc();
    crate::c_abi::ledger::vec_inline_alloc(std::mem::size_of::<GosVec>(), || {
        // SAFETY: `out` is the block `vec_share` just allocated.
        unsafe { allocator_usable_bytes(out.cast(), std::mem::size_of::<GosVec>()) }
    });
}

/// Frees `v` when it is a copy [`vec_share`] made and another header holds its
/// buffer, and answers whether it did. A copy that turns out to hold the
/// buffer alone is unmarked, so the caller frees the buffer with it.
///
/// # Safety
///
/// `v` is a live vector header this caller released the last share of.
#[inline]
pub(crate) unsafe fn free_shared_copy(v: *mut GosVec) -> bool {
    // SAFETY: `v` is live (contract).
    let header = unsafe { &*v };
    if vec_flags(header) != VEC_SHARED_COPY_FLAGS || crate::c_abi::rc::rc_check_enabled() {
        return false;
    }
    if release_buffer_share(header.ptr.as_const_ptr()) {
        header.region_flag.store(
            VEC_SHARED_COPY_FLAGS & !VEC_SHARED_FLAG,
            std::sync::atomic::Ordering::Relaxed,
        );
        return false;
    }
    crate::c_abi::ledger::vec_dec();
    // SAFETY: a header of these flags is a `Box<GosVec>` with no side record,
    // held by no one else (contract).
    drop(unsafe { Box::from_raw(v) });
    true
}

/// Gives `v` a buffer of its own before a write when its buffer is shared
/// with copies (see [`vec_share`]): the elements are copied, each taking a
/// share of its own as a copy's elements do, and `v` leaves the shared
/// buffer. A vector holding its buffer alone is left as it is.
///
/// # Safety
///
/// `v` is null or a live `Vec` the caller is about to write.
#[inline]
pub(crate) unsafe fn vec_unshare(v: *mut GosVec) {
    if v.is_null() {
        return;
    }
    // SAFETY: `v` is live (caller).
    let vec = unsafe { &*v };
    // Every write passes here, so the common answer - a buffer no copy ever
    // shared - takes one flag test, and only a buffer that may be shared
    // leaves the line.
    if vec_flags(vec) & VEC_SHARED_FLAG == 0 {
        return;
    }
    // The vector outlives a region open here unless it is in one, so its new
    // buffer and the copies of its elements come from the heap.
    if vec_flags(vec) & VEC_REGION_FLAG == 0 && crate::c_abi::rc::region_is_active() {
        // SAFETY: as this function's contract states.
        crate::c_abi::rc::outside_regions(|| unsafe { vec_separate(v) });
        return;
    }
    // SAFETY: as this function's contract states.
    unsafe { vec_separate(v) };
}

/// [`vec_unshare`] for a vector whose buffer copies may share.
///
/// # Safety
///
/// `v` is a live `Vec` the caller is about to write.
#[cold]
unsafe fn vec_separate(v: *mut GosVec) {
    // SAFETY: `v` is live (caller).
    let vec = unsafe { &*v };
    if !vec_buffer_shareable(vec) {
        return;
    }
    let old = vec.ptr;
    if buffer_holders(old.as_const_ptr()) == 1 {
        // Every copy has gone: the buffer is this vector's alone again.
        forget_buffer(old.as_const_ptr());
        vec.region_flag
            .fetch_and(!VEC_SHARED_FLAG, std::sync::atomic::Ordering::Relaxed);
        return;
    }
    let bytes = checked_buffer_bytes(vec.cap as usize, vec.elem_bytes as usize);
    let live = vec.len.max(0) as usize * vec.elem_bytes as usize;
    let buf = alloc_vec_buffer(bytes);
    crate::c_abi::ledger::vec_split_alloc(bytes, || {
        // SAFETY: `buf` is the buffer `alloc_vec_buffer` just answered.
        unsafe { buffer_usable_bytes(buf, bytes) }
    });
    if live > 0 {
        // SAFETY: both hold at least `live` bytes and do not overlap.
        unsafe { std::ptr::copy_nonoverlapping(old.as_const_ptr(), buf, live) };
    }
    // A view of the shared buffer as it stood, which the element walk reads
    // the layout from while `v` takes the new buffer.
    let shared = GosVec {
        len: vec.len,
        cap: vec.cap,
        elem_bytes: vec.elem_bytes,
        elem_kind: vec.elem_kind,
        region_flag: std::sync::atomic::AtomicU8::new(vec_flags(vec) & !VEC_SIDE_FLAG),
        rc: std::sync::atomic::AtomicU16::new(1),
        ptr: old,
        side: SideWord::with_layout(vec.side.layout()),
    };
    // SAFETY: `v` is live and written by this caller alone.
    unsafe { (*v).ptr = SyncRawPtr::new(buf) };
    // SAFETY: `v` is live; the flags are read afresh after the write above.
    unsafe { &(*v).region_flag }.fetch_and(!VEC_SHARED_FLAG, std::sync::atomic::Ordering::Relaxed);
    // SAFETY: `v` now holds raw copies of the shared buffer's elements, laid
    // out as `shared` describes.
    unsafe { vec_adopt_element_shares(&raw const shared, v) };
    if release_buffer_share(old.as_const_ptr()) {
        // Every other holder left while the copy was made: the shared buffer
        // and its elements are this vector's to release, as their one holder.
        shared.region_flag.store(
            vec_flags(&shared) & !VEC_SHARED_FLAG,
            std::sync::atomic::Ordering::Relaxed,
        );
        // SAFETY: `shared` describes a buffer no vector holds any longer.
        unsafe { crate::c_abi::map::vec_release_buffer(&shared) };
    }
}

/// Allocates a non-region `GosVec` as a single `Box<InlineVec>` (header +
/// contiguous inline element buffer). When `cap` fits the inline buffer,
/// `header.ptr` points into it and the vec is not split; otherwise a
/// separate `cap * elem_bytes` buffer is allocated, `header.ptr` points at
/// it, and [`VEC_SPLIT_FLAG`] is set. `len` initialises the header length;
/// the data region is left zeroed for the caller to fill. Increments the
/// vec ledger and sets the strong count to 1, symmetric with
/// [`super::map::gos_rt_vec_free`].
pub(crate) fn alloc_box_vec(elem_bytes: u32, elem_kind: u8, cap: i64, len: i64) -> *mut GosVec {
    let cap = cap.max(len).max(0);
    let icap = inline_cap(elem_bytes);
    // A capacity past the inline buffer is known now, so a buffer small enough
    // shares the header's block (see [`tail_block_fits`]). A grow past the
    // capacity splits the vec as one past the inline buffer would.
    let bytes = checked_buffer_bytes(cap as usize, elem_bytes as usize);
    let nests = elem_kind_nests(elem_kind);
    // A known capacity below the inline buffer's takes a smaller block of its
    // own: a two-element vec is a header and two words, not a header and
    // five.
    let smaller_than_inline =
        cap > 0 && TAIL_PREFIX_BYTES + bytes < std::mem::size_of::<InlineVec>();
    if (cap > icap || smaller_than_inline) && !nests && tail_block_fits(bytes) {
        let tail = alloc_tail_vec_with_cap(
            elem_bytes,
            elem_kind,
            len,
            cap,
            &mut TailPlacement::global(),
        );
        if !tail.is_null() {
            return tail;
        }
    }
    let (init_ptr, real_cap, flag) = if cap == 0 {
        // Room comes from the first push, as a buffer of its own.
        (SyncRawPtr::NULL, 0, 0u8)
    } else if cap <= icap && !nests {
        (SyncRawPtr::NULL, icap, 0u8)
    } else {
        let bytes = checked_buffer_bytes(cap as usize, elem_bytes as usize);
        (
            SyncRawPtr::new(alloc_vec_buffer(bytes)),
            cap,
            VEC_SPLIT_FLAG,
        )
    };
    crate::c_abi::ledger::vec_inc();
    if flag != 0 || nests || cap == 0 {
        let boxed = Box::new(GosVec {
            len,
            cap: real_cap,
            elem_bytes,
            elem_kind,
            region_flag: std::sync::atomic::AtomicU8::new(flag | VEC_COMPACT_HEADER_FLAG),
            rc: std::sync::atomic::AtomicU16::new(1),
            ptr: init_ptr,
            side: crate::c_abi::vec::SideWord::none(),
        });
        let boxed_ptr = Box::into_raw(boxed);
        crate::c_abi::ledger::vec_inline_alloc(std::mem::size_of::<GosVec>(), || {
            // SAFETY: `boxed_ptr` is the block `Box::into_raw` just returned.
            unsafe { allocator_usable_bytes(boxed_ptr.cast(), std::mem::size_of::<GosVec>()) }
        });
        if flag != 0 {
            crate::c_abi::ledger::vec_split_alloc(
                checked_buffer_bytes(cap as usize, elem_bytes as usize),
                || {
                    // SAFETY: `init_ptr` is the buffer `alloc_vec_buffer` answered above.
                    unsafe {
                        buffer_usable_bytes(
                            init_ptr.as_const_ptr(),
                            checked_buffer_bytes(cap as usize, elem_bytes as usize),
                        )
                    }
                },
            );
        }
        return boxed_ptr;
    }
    let boxed = Box::new(InlineVec {
        header: GosVec {
            len,
            cap: real_cap,
            elem_bytes,
            elem_kind,
            region_flag: std::sync::atomic::AtomicU8::new(flag),
            rc: std::sync::atomic::AtomicU16::new(1),
            ptr: init_ptr,
            side: crate::c_abi::vec::SideWord::none(),
        },
        buf: [0u64; INLINE_BUF_WORDS],
    });
    let boxed_ptr = Box::into_raw(boxed);
    crate::c_abi::ledger::vec_inline_alloc(std::mem::size_of::<InlineVec>(), || {
        // SAFETY: `boxed_ptr` is the block `Box::into_raw` just returned.
        unsafe { allocator_usable_bytes(boxed_ptr.cast(), std::mem::size_of::<InlineVec>()) }
    });
    if flag != 0 {
        crate::c_abi::ledger::vec_split_alloc(
            checked_buffer_bytes(cap as usize, elem_bytes as usize),
            || {
                // SAFETY: `init_ptr` is the buffer `alloc_vec_buffer` answered above.
                unsafe {
                    buffer_usable_bytes(
                        init_ptr.as_const_ptr(),
                        checked_buffer_bytes(cap as usize, elem_bytes as usize),
                    )
                }
            },
        );
    }
    if flag == 0 {
        // Inline: point `header.ptr` at this block's own contiguous buffer.
        // The self-pointer is derived from the raw allocation after
        // `into_raw`, not from a `&mut boxed.buf` borrow taken before it, so
        // its provenance spans the whole block and stays live across every
        // later `&mut *boxed_ptr` reborrow of the header. A borrow taken
        // before `into_raw` is narrower than the allocation and would be
        // invalidated when `into_raw` reasserts uniqueness over it.
        // SAFETY: `boxed_ptr` is the box `Box::into_raw` just returned, whose provenance covers
        // its header and inline buffer.
        unsafe {
            let bufptr = (&raw mut (*boxed_ptr).buf).cast::<u8>();
            (*boxed_ptr).header.ptr = SyncRawPtr::new(bufptr);
        }
    }
    boxed_ptr.cast::<GosVec>()
}

/// Whether a header and a buffer of `bytes` share one block.
///
/// Together they must be a small object: one allocation, and a walk from the
/// header reaches the first elements on the same line, with many such vecs
/// packed side by side in the small-object pages. A larger buffer keeps a
/// block of its own, so the headers of many such vecs stay packed together
/// rather than spread one per buffer, which a reader indexing large rows would
/// pay for in misses on every header it reads.
fn tail_block_fits(bytes: usize) -> bool {
    TAIL_PREFIX_BYTES + bytes <= crate::c_abi::rc::MI_SMALL_SIZE_MAX
}

/// True when this non-region GosVec's `ptr` is a separately-allocated
/// buffer (grown past the inline capacity) rather than the inline buffer
/// carried in the [`InlineVec`] header block. `gos_rt_vec_free` reclaims
/// that separate buffer only for a split vec.
#[inline]
pub(crate) fn vec_is_split(v: &GosVec) -> bool {
    vec_flags(v) & VEC_SPLIT_FLAG != 0
}

#[inline]
pub(crate) fn vec_has_compact_header(v: &GosVec) -> bool {
    vec_flags(v) & VEC_COMPACT_HEADER_FLAG != 0
}

/// True when this header was allocated in one block with a tail buffer
/// (see [`VEC_TAIL_FLAG`]).
#[inline]
pub(crate) fn vec_has_tail(v: &GosVec) -> bool {
    vec_flags(v) & VEC_TAIL_FLAG != 0
}

fn tail_layout(bytes: usize) -> std::alloc::Layout {
    // SAFETY: the alignment is a power of two and the size fits, since a buffer of `bytes`
    // already exists or is about to be allocated.
    unsafe { std::alloc::Layout::from_size_align_unchecked(TAIL_PREFIX_BYTES + bytes, 8) }
}

/// Allocates a non-region vec of exactly `len` elements whose header and
/// element buffer share one block, so a reader meets the header and the
/// first elements together. Answers null when the buffer is empty or would
/// be a page mapping of its own; the caller then allocates the usual way.
fn alloc_tail_vec(
    elem_bytes: u32,
    elem_kind: u8,
    len: i64,
    placement: &mut TailPlacement,
) -> *mut GosVec {
    alloc_tail_vec_with_cap(elem_bytes, elem_kind, len, len, placement)
}

/// [`alloc_tail_vec`] with room for `cap >= len` elements.
fn alloc_tail_vec_with_cap(
    elem_bytes: u32,
    elem_kind: u8,
    len: i64,
    cap: i64,
    placement: &mut TailPlacement,
) -> *mut GosVec {
    let bytes = checked_buffer_bytes(cap.max(len).max(0) as usize, elem_bytes as usize);
    // The free path calls mi_free directly, so a tail block must never be
    // large enough for the global allocator to map it.
    if bytes == 0 || mapped::is_mapped(TAIL_PREFIX_BYTES + bytes) {
        return std::ptr::null_mut();
    }
    let layout = tail_layout(bytes);
    let block = placement.alloc(layout);
    crate::c_abi::ledger::vec_inc();
    let header = block.cast::<GosVec>();
    // SAFETY: `block` holds `TAIL_PREFIX_BYTES + bytes` bytes: the header, any size word, and the
    // buffer, each written here before the vec is handed out.
    unsafe {
        header.write(GosVec {
            len,
            cap: cap.max(len),
            elem_bytes,
            elem_kind,
            region_flag: std::sync::atomic::AtomicU8::new(VEC_TAIL_FLAG),
            rc: std::sync::atomic::AtomicU16::new(1),
            ptr: SyncRawPtr::new(block.add(TAIL_PREFIX_BYTES)),
            side: crate::c_abi::vec::SideWord::none(),
        });
        if TAIL_SIZE_WORD {
            block
                .add(std::mem::size_of::<GosVec>())
                .cast::<u64>()
                .write(bytes as u64);
        }
    }
    crate::c_abi::ledger::vec_inline_alloc(layout.size(), || {
        // SAFETY: `block` is the live block just allocated.
        unsafe { allocator_usable_bytes(block, layout.size()) }
    });
    header
}

/// Where a run of rebuilt vecs takes its blocks. The allocator hands a fresh
/// request the block most recently freed in its size class, so a rebuild that
/// frees each old element after copying it would place the next copy where
/// the old one lay, and the rebuilt elements would sit where the scattered
/// originals did. Rebuilt elements come from a heap of their own, whose pages
/// the originals' blocks never return to, filled in the order the rebuild
/// visits, which is the order a reader walks them. The heap is made once and
/// serves every thread, so a rebuild costs only its blocks.
struct TailPlacement {
    #[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
    heap: *mut libmimalloc_sys::mi_heap_t,
}

impl TailPlacement {
    #[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
    fn new() -> Self {
        static HEAP: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let heap = *HEAP.get_or_init(|| {
            // SAFETY: creating a heap has no precondition; a null answer is handled in `alloc`.
            unsafe { libmimalloc_sys::mi_heap_new() }.expose_provenance()
        });
        Self {
            heap: std::ptr::with_exposed_provenance_mut(heap),
        }
    }

    // These builds allocate through the system allocator, which has no heaps.
    #[cfg(any(tsan, miri, fuzzing, target_arch = "wasm32"))]
    fn new() -> Self {
        Self {}
    }

    /// Blocks from the global allocator, for a single vec made where it is
    /// needed rather than one of a run rebuilt in order.
    fn global() -> Self {
        Self {
            #[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
            heap: std::ptr::null_mut(),
        }
    }

    /// A block of `layout`, freed later through the global allocator.
    fn alloc(&mut self, layout: std::alloc::Layout) -> *mut u8 {
        #[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
        if !self.heap.is_null() {
            // SAFETY: `heap` is the live placement heap, which any thread may
            // allocate from, and every block it answers is 8-aligned, which
            // `layout` asks for.
            let block = unsafe { libmimalloc_sys::mi_heap_malloc(self.heap, layout.size()) };
            if block.is_null() {
                crate::c_abi::panic::out_of_memory(layout.size());
            }
            return block.cast();
        }
        // SAFETY: the layout has a non-zero size.
        let block = unsafe { std::alloc::alloc(layout) };
        if block.is_null() {
            crate::c_abi::panic::out_of_memory(layout.size());
        }
        block
    }
}

/// Frees the block of a tail header, its buffer with it.
///
/// # Safety
/// `v` is a header [`alloc_tail_vec`] made, whose last reference the caller
/// gives up, with any split buffer already freed.
pub(crate) unsafe fn free_tail_header(v: *mut GosVec) {
    let block = v.cast::<u8>();
    #[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
    // SAFETY: a tail block is a mimalloc block, never a mapping (see
    // `alloc_tail_vec_with_cap`), whose last reference the caller gives up.
    unsafe {
        libmimalloc_sys::mi_free(block.cast());
    }
    #[cfg(any(tsan, miri, fuzzing, target_arch = "wasm32"))]
    {
        // SAFETY: a tail header is followed by the word recording its buffer's size (contract).
        let bytes = unsafe {
            block
                .add(std::mem::size_of::<GosVec>())
                .cast::<u64>()
                .read()
        } as usize;
        // SAFETY: `block` came from `std::alloc::alloc` with this same layout (contract).
        unsafe { std::alloc::dealloc(block, tail_layout(bytes)) };
    }
}

/// A copy of `src` whose header and element buffer share one block, or a
/// plain copy when that layout does not apply (an open region, an empty or
/// page-sized buffer).
///
/// # Safety
/// `src` is a live vec.
unsafe fn vec_clone_tail(src: *const GosVec, placement: &mut TailPlacement) -> *mut GosVec {
    // SAFETY: `src` is live (contract).
    let s = unsafe { &*src };
    let out = if crate::c_abi::rc::region_is_active() {
        std::ptr::null_mut()
    } else {
        alloc_tail_vec(s.elem_bytes, s.elem_kind, s.len, placement)
    };
    if out.is_null() {
        // SAFETY: `src` is live (contract).
        return unsafe { crate::c_abi::string::gos_rt_vec_clone(src) };
    }
    let bytes = s.len.max(0) as usize * s.elem_bytes as usize;
    if !s.ptr.is_null() {
        // SAFETY: `out`'s buffer holds `len` elements of the source's width, and the two do not
        // overlap.
        unsafe { std::ptr::copy_nonoverlapping(s.ptr.as_ptr(), (*out).ptr.as_ptr(), bytes) };
    }
    // SAFETY: `src` is live and `out` holds raw copies of its elements.
    unsafe { vec_adopt_element_shares(src, out) };
    out
}

/// True when this header views a string's bytes (see [`VEC_STR_VIEW_FLAG`]).
#[inline]
pub(crate) fn vec_is_str_view(v: &GosVec) -> bool {
    vec_flags(v) & VEC_STR_VIEW_FLAG != 0
}

/// Gives back what a string view owns: the share of its string and its header.
///
/// # Safety
/// `v` is a string view whose last reference the caller gives up.
pub(crate) unsafe fn free_str_view(v: *mut GosVec) {
    // SAFETY: `v` is a live string view (contract), whose `ptr` is the body of the string it
    // holds a share of.
    let text = unsafe { (*v).ptr.as_ptr() }.cast::<std::ffi::c_char>();
    // SAFETY: the view holds one share of `text`, given back here.
    unsafe { crate::c_abi::string::gos_rt_str_free(text) };
    // SAFETY: a string view's header is the compact `Box<GosVec>` `gos_rt_str_as_bytes_view`
    // made, freed only here.
    drop(unsafe { Box::from_raw(v) });
}

/// `s.as_bytes()` for a `Vec<u8>` compiled code only reads: a view of the
/// string's own bytes rather than a copy of them. A string is immutable, so
/// the view cannot be invalidated, and the view holds a share of it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_str_as_bytes_view(s: *const std::ffi::c_char) -> *mut GosVec {
    ffi_entry!({
        if s.is_null() {
            return crate::c_abi::gos_rt_vec_new(1);
        }
        // SAFETY: `s` is a live string body (C-ABI contract).
        let len = unsafe { crate::c_abi::gos_str_arg_len(s) };
        // SAFETY: `s` is live; the view takes a share of it, given back by `free_str_view`.
        unsafe { crate::c_abi::string::gos_rt_str_retain(s) };
        crate::c_abi::ledger::vec_inc();
        let view = Box::into_raw(Box::new(GosVec {
            len: len as i64,
            cap: len as i64,
            elem_bytes: 1,
            elem_kind: vec_elem_kind::PRIMITIVE,
            region_flag: std::sync::atomic::AtomicU8::new(
                VEC_COMPACT_HEADER_FLAG | VEC_STR_VIEW_FLAG,
            ),
            rc: std::sync::atomic::AtomicU16::new(1),
            ptr: SyncRawPtr::new(s.cast::<u8>().cast_mut()),
            side: crate::c_abi::vec::SideWord::none(),
        }));
        crate::c_abi::ledger::vec_inline_alloc(std::mem::size_of::<GosVec>(), || {
            // SAFETY: `view` is the block `Box::into_raw` just returned.
            unsafe { allocator_usable_bytes(view.cast(), std::mem::size_of::<GosVec>()) }
        });
        view
    })
}

/// `for i in 0..count { dst[dst_start + i] = src[src_start + i] }` over
/// vectors of scalars owning nothing, for a loop whose indices were proven in
/// range. Where `dst` and `src` share a buffer and the copy would overwrite
/// elements the loop has yet to read, it copies forward one element at a
/// time, as the loop does; otherwise it moves the block at once. Vectors that
/// hold their elements at different widths copy element by element.
///
/// # Safety
/// Both vectors are live, and the `count` elements from each start lie inside
/// its length.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_copy_range_unchecked(
    dst: *mut GosVec,
    dst_start: i64,
    src: *const GosVec,
    src_start: i64,
    count: i64,
) {
    ffi_entry!({
        // SAFETY: `dst` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(dst) };
        if count <= 0 {
            return;
        }
        // SAFETY: both are live vecs (contract).
        let (dst_ref, src_ref) = unsafe { (&*dst, &*src) };
        let same_layout = dst_ref.elem_bytes == src_ref.elem_bytes
            && vec_packs_f32(dst_ref) == vec_packs_f32(src_ref)
            && (dst_ref.elem_kind == vec_elem_kind::SIGNED)
                == (src_ref.elem_kind == vec_elem_kind::SIGNED);
        if same_layout {
            let stride = dst_ref.elem_bytes as usize;
            let bytes = count as usize * stride;
            // SAFETY: the ranges lie inside both buffers (contract).
            let (from, to) = unsafe {
                (
                    src_ref.ptr.as_ptr().add(src_start as usize * stride),
                    dst_ref.ptr.as_ptr().add(dst_start as usize * stride),
                )
            };
            let gap = (to as usize).wrapping_sub(from as usize);
            if to > from && gap < bytes {
                // The loop reads each element after the writes before it, so
                // a destination `gap` bytes ahead of its source repeats the
                // first `gap` bytes: copy them one disjoint block at a time.
                let mut done = 0;
                while done < bytes {
                    let block = gap.min(bytes - done);
                    // SAFETY: `done + block` stays inside both ranges, and a
                    // block of at most `gap` bytes does not overlap the block
                    // `gap` bytes before it.
                    unsafe { std::ptr::copy_nonoverlapping(from.add(done), to.add(done), block) };
                    done += block;
                }
            } else {
                // SAFETY: both ranges hold `bytes` bytes; `copy` allows overlap.
                unsafe { std::ptr::copy(from, to, bytes) };
            }
        } else {
            for i in 0..count {
                // SAFETY: the indices lie inside both lengths (contract).
                unsafe {
                    let value = vec_elem_load_i64(src_ref, src_start + i);
                    vec_elem_store_i64(dst_ref, dst_start + i, value);
                }
            }
        }
    });
}

/// `for i in 0..count { dst[start + i] = value }` over a vector of scalars
/// owning nothing, for a loop whose indices were proven in range.
///
/// # Safety
/// `dst` is live, and the `count` elements from `start` lie inside its length.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_fill_range_unchecked(
    dst: *mut GosVec,
    start: i64,
    count: i64,
    value: i64,
) {
    ffi_entry!({
        // SAFETY: `dst` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(dst) };
        if count <= 0 {
            return;
        }
        // SAFETY: `dst` is a live vec (contract).
        let dst_ref = unsafe { &*dst };
        if dst_ref.elem_bytes == 1 {
            // SAFETY: the range lies inside the buffer (contract).
            unsafe {
                std::ptr::write_bytes(
                    dst_ref.ptr.as_ptr().add(start as usize),
                    value as u8,
                    count as usize,
                );
            }
        } else {
            for i in 0..count {
                // SAFETY: the index lies inside the length (contract).
                unsafe { vec_elem_store_i64(dst_ref, start + i, value) };
            }
        }
    });
}

/// True when this header is a mutable window into another vec's buffer.
#[inline]
pub(crate) fn vec_is_window(v: &GosVec) -> bool {
    vec_flags(v) & VEC_WINDOW_FLAGS == VEC_WINDOW_FLAGS
}

/// The `[lo, hi)` a range names over `len` elements, clamped as a range read
/// clamps; `inclusive` is non-zero for `lo..=hi`.
pub fn clamped_window(len: i64, lo: i64, hi: i64, inclusive: i64) -> (i64, i64) {
    let hi = if inclusive != 0 {
        hi.saturating_add(1)
    } else {
        hi
    };
    let lo = lo.max(0).min(len);
    (lo, hi.max(lo).min(len))
}

/// The panic text for two mutable windows of one sequence that overlap, or
/// `None` when they are disjoint. Shared by every tier so the report matches.
pub fn window_overlap_message(len: i64, a: (i64, i64, i64), b: (i64, i64, i64)) -> Option<String> {
    let (a_lo, a_hi) = clamped_window(len, a.0, a.1, a.2);
    let (b_lo, b_hi) = clamped_window(len, b.0, b.1, b.2);
    (a_lo < a_hi && b_lo < b_hi && a_lo.max(b_lo) < a_hi.min(b_hi)).then(|| {
        format!("mutable windows [{a_lo}, {a_hi}) and [{b_lo}, {b_hi}) of one sequence overlap")
    })
}

/// Panics when two mutable windows passed to one call overlap. `len` is the
/// sequence's length; each window is `lo, hi, inclusive` as written.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn gos_rt_vec_windows_disjoint(
    len: i64,
    a_lo: i64,
    a_hi: i64,
    a_inclusive: i64,
    b_lo: i64,
    b_hi: i64,
    b_inclusive: i64,
) {
    ffi_entry_passthrough!({
        if let Some(message) =
            window_overlap_message(len, (a_lo, a_hi, a_inclusive), (b_lo, b_hi, b_inclusive))
        {
            crate::c_abi::panic::panic_text(&message);
        }
    });
}

/// `&mut v[lo..hi]` - a header aliasing the elements `[lo, hi)` of `v`, for a
/// `&mut [T]` argument or receiver. Writes through it land in `v`'s buffer.
/// Bounds clamp as [`gos_rt_vec_slice`]
/// clamps a range read. The checker keeps `v` exclusively borrowed while the
/// window lives, so `v` is neither resized nor freed under it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_window(v: *mut GosVec, lo: i64, hi: i64) -> *mut GosVec {
    ffi_entry!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        if v.is_null() {
            return crate::c_abi::gos_rt_vec_new(8);
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the
        // whole call.
        let parent = unsafe { &*v };
        let (lo, hi) = clamped_window(parent.len, lo, hi, 0);
        let ptr = if parent.ptr.is_null() {
            SyncRawPtr::NULL
        } else {
            // SAFETY: `lo` is clamped to the parent's length, so the offset stays inside (or one
            // past) its initialised elements.
            SyncRawPtr::new(unsafe {
                parent
                    .ptr
                    .as_ptr()
                    .add(lo as usize * parent.elem_bytes as usize)
            })
        };
        window_header(
            ptr,
            hi - lo,
            parent.elem_bytes,
            parent.elem_kind,
            parent.side.layout(),
        )
    })
}

/// A header over `len` elements at `ptr` that another vector or array owns. Its
/// release frees the header alone.
fn window_header(
    ptr: SyncRawPtr<u8>,
    len: i64,
    elem_bytes: u32,
    elem_kind: u8,
    layout: *const i64,
) -> *mut GosVec {
    crate::c_abi::ledger::vec_inc();
    let window = Box::into_raw(Box::new(GosVec {
        len,
        cap: len,
        elem_bytes,
        elem_kind,
        region_flag: std::sync::atomic::AtomicU8::new(VEC_WINDOW_FLAGS),
        rc: std::sync::atomic::AtomicU16::new(1),
        ptr,
        side: SideWord::with_layout(layout),
    }));
    crate::c_abi::ledger::vec_inline_alloc(std::mem::size_of::<GosVec>(), || {
        // SAFETY: `window` is the block `Box::into_raw` just returned.
        unsafe { allocator_usable_bytes(window.cast(), std::mem::size_of::<GosVec>()) }
    });
    window
}

/// Allocate a GosVec header from the active region if one is open (so it is
/// freed wholesale at pop and `gos_rt_vec_free` skips it), else from the
/// global allocator as a single `Box<InlineVec>` via [`alloc_box_vec`].
unsafe fn alloc_vec_header(mut v: GosVec) -> *mut GosVec {
    let p = crate::c_abi::rc::region_alloc_bytes(std::mem::size_of::<GosVec>());
    if p.is_null() {
        alloc_box_vec(v.elem_bytes, v.elem_kind, v.cap, v.len)
    } else {
        crate::c_abi::ledger::vec_region_alloc(std::mem::size_of::<GosVec>());
        *v.region_flag.get_mut() = VEC_REGION_FLAG;
        let hp = p.cast::<GosVec>();
        // SAFETY: `hp` is a fresh region block of a header's size.
        unsafe { std::ptr::write(hp, v) };
        hp
    }
}

/// Constructs a Vec with a requested capacity while preserving the active
/// region allocation path.  `alloc_box_vec` is deliberately the non-region
/// implementation (it uses a boxed inline header), so calling it directly
/// from `with_capacity` bypasses the arena even when the caller's loop is
/// regioned.  Start from the ordinary region-aware empty constructor, then
/// reserve the requested capacity through the shared growth path.
pub(crate) fn alloc_vec_with_capacity(elem_bytes: u32, elem_kind: u8, cap: i64) -> *mut GosVec {
    if cap < 0 {
        crate::c_abi::panic::panic_text("Vec::with_capacity: capacity must be non-negative");
    }
    if !crate::c_abi::rc::region_is_active() {
        return alloc_box_vec(elem_bytes, elem_kind, cap, 0);
    }
    // SAFETY: the header's pointer fields are null, so nothing it names needs to be live.
    let v = unsafe {
        alloc_vec_header(GosVec {
            len: 0,
            cap: 0,
            elem_bytes,
            elem_kind,
            region_flag: std::sync::atomic::AtomicU8::new(0),
            rc: std::sync::atomic::AtomicU16::new(0),
            ptr: SyncRawPtr::NULL,
            side: crate::c_abi::vec::SideWord::none(),
        })
    };
    if !v.is_null() && cap > 0 {
        // SAFETY: `v` is the non-null vec just made, not otherwise accessed.
        unsafe { vec_reserve_to(&mut *v, cap, Reserve::Exact) };
    }
    v
}

/// The guarded element meta of an [`vec_elem_kind::AGGR_GUARDED`] vec; null
/// for any other.
///
/// # Safety
///
/// `v` is null or a live `Vec`.
pub(crate) unsafe fn vec_elem_meta(v: *const GosVec) -> *const i64 {
    if v.is_null() {
        return std::ptr::null();
    }
    // SAFETY: callers only query live Vec headers.
    let v = unsafe { &*v };
    if v.elem_kind == vec_elem_kind::AGGR_GUARDED {
        v.side.layout()
    } else {
        std::ptr::null()
    }
}

/// Declared width of a mapped element, clamped to the widths the Vec storage
/// addresses. A zero or negative argument means the call site had no width to
/// declare, which reads back as the word-slot default.
///
/// A width past one word is a flat slot block - a tuple or struct result - and
/// the output vec strides by the whole block, because every reader addresses
/// such an element inline rather than through a handle.
pub(crate) fn mapped_stride(out_bytes: i64) -> u32 {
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
        flat_aggregate_kind(stride)
    } else {
        vec_elem_kind::PRIMITIVE
    };
    gos_rt_vec_new_typed(stride, kind)
}

/// One owned heap child inside each element slot of a vec whose elements
/// hold counted children. Laid out as one entry of a slot layout blob
/// (`[count, (gate, disc_word, word, kind) * count]`, four words), so a blob's
/// entries read as these in place on every target.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VecSlotChild {
    /// Discriminant value under which the child word holds a live
    /// pointer (`0` = Ok/Some side); negative means unconditional.
    pub gate: i64,
    disc_word: i64,
    word: i64,
    kind: i64,
}

impl VecSlotChild {
    /// A child at word `word` of a slot, live while the discriminant at
    /// `disc_word` equals `gate` (always, for a negative `gate`), freed and
    /// retained as `kind` - [`vec_elem_kind::STRING`], [`vec_elem_kind::VEC`],
    /// [`vec_elem_kind::MAP`] or [`vec_elem_kind::RC_NODE`] - says.
    #[must_use]
    pub const fn new(gate: i64, disc_word: usize, word: usize, kind: u8) -> Self {
        Self {
            gate,
            disc_word: disc_word as i64,
            word: word as i64,
            kind: kind as i64,
        }
    }

    /// The four words of this entry in a slot layout blob.
    #[must_use]
    pub(crate) fn words(&self) -> [i64; 4] {
        [self.gate, self.disc_word, self.word, self.kind]
    }

    /// Word index (8-byte units) of the discriminant within the slot.
    /// Ignored when `gate` is negative.
    #[must_use]
    pub fn disc_word(&self) -> usize {
        usize::try_from(self.disc_word).unwrap_or(0)
    }

    /// Word index of the child pointer within the slot.
    #[must_use]
    pub fn word(&self) -> usize {
        usize::try_from(self.word).unwrap_or(0)
    }

    /// The child's kind, which selects its free and retain routines.
    #[must_use]
    pub fn kind(&self) -> u8 {
        self.kind as u8
    }
}

/// A slot layout the runtime declares, laid out as the blob compiled code
/// emits, so a vector's side word names either the same way.
#[repr(C)]
#[derive(Debug)]
pub struct SlotLayout<const N: usize> {
    count: i64,
    children: [VecSlotChild; N],
}

impl<const N: usize> SlotLayout<N> {
    /// The layout of an element holding `children`.
    #[must_use]
    pub const fn new(children: [VecSlotChild; N]) -> Self {
        Self {
            count: N as i64,
            children,
        }
    }

    /// The layout as the blob a side word names.
    #[must_use]
    pub fn blob(&'static self) -> *const i64 {
        std::ptr::from_ref(self).cast()
    }
}

/// The slot children a layout blob names, read in place; `None` for a null
/// blob.
///
/// # Safety
/// `layout` is null or a slot layout blob, which lives as long as the
/// program.
unsafe fn layout_slot_children(layout: *const i64) -> Option<&'static [VecSlotChild]> {
    const _: () = assert!(std::mem::size_of::<VecSlotChild>() == 4 * 8);
    const _: () = assert!(std::mem::align_of::<VecSlotChild>() <= 8);
    if layout.is_null() {
        return None;
    }
    // SAFETY: a non-null blob starts with its count (contract).
    let count = usize::try_from(unsafe { *layout }).ok()?;
    // SAFETY: the blob holds `count` four-word entries after its count, laid
    // out as `VecSlotChild`, each word a valid value of its field.
    Some(unsafe { std::slice::from_raw_parts(layout.add(1).cast::<VecSlotChild>(), count) })
}

/// A blob naming `children`, made once per distinct layout and kept for the
/// life of the process; each thread remembers the blobs it has asked for, so
/// only a layout new to it takes the shared lock.
pub(crate) fn intern_slot_layout(children: &[VecSlotChild]) -> *const i64 {
    type Interned = FxHashMap<Box<[VecSlotChild]>, usize>;
    static SHARED: parking_lot::Mutex<Option<Interned>> = parking_lot::Mutex::new(None);
    thread_local! {
        static SEEN: std::cell::RefCell<Interned> = std::cell::RefCell::new(FxHashMap::default());
    }
    let shared = || {
        let mut table = SHARED.lock();
        let table = table.get_or_insert_with(FxHashMap::default);
        if let Some(&blob) = table.get(children) {
            return blob;
        }
        let mut words = Vec::with_capacity(1 + children.len() * 4);
        words.push(children.len() as i64);
        for child in children {
            words.extend([child.gate, child.disc_word, child.word, child.kind]);
        }
        let blob = Box::leak(words.into_boxed_slice())
            .as_ptr()
            .expose_provenance();
        table.insert(children.into(), blob);
        blob
    };
    let blob = SEEN
        .try_with(|seen| {
            if let Some(&blob) = seen.borrow().get(children) {
                return blob;
            }
            let blob = shared();
            seen.borrow_mut().insert(children.into(), blob);
            blob
        })
        .unwrap_or_else(|_| shared());
    std::ptr::with_exposed_provenance(blob)
}

/// Whether each element of `v` is one table handle - a `Set` or a deque - so
/// an element read answers the handle word, as a `Map` element's does.
pub(crate) fn vec_elem_is_handle(v: &GosVec) -> bool {
    matches!(vec_slot_children(v), Some([child])
        if child.gate == gossamer_abi::rc::SLOT_GATE_WHOLE_ELEMENT)
}

/// Slot-children layout of a vec whose elements hold counted children (an
/// `AGGR_OWNED` vec, or a region vec that records one), or `None` for any
/// other vec.
pub fn vec_slot_children(v: &GosVec) -> Option<&'static [VecSlotChild]> {
    if v.elem_kind == vec_elem_kind::AGGR_GUARDED {
        return None;
    }
    // SAFETY: a side word names null or a static layout blob.
    unsafe { layout_slot_children(v.side.layout()) }
}

/// Tags `v` as an [`vec_elem_kind::AGGR_OWNED`] vec and records where
/// the owned heap children live inside each element slot, so
/// `gos_rt_vec_free` deep-frees them even when the vec was never
/// (or only partially) iterated.
///
/// Materializer shims MUST call this AFTER their construction pushes:
/// a freshly `alloc_cstring`'d child's initial reference is the vec's
/// own share, while `gos_rt_vec_push` retains the children of every
/// slot pushed onto an already-tagged vec (the push-site source keeps
/// its own share, mirroring the `AGGR_GUARDED` contract).
///
/// No-op for null / region vecs (region storage is freed wholesale at
/// `arena_pop` and never walked).
///
/// # Safety
///
/// `v` is null or a live `Vec`.
pub unsafe fn vec_set_slot_children<const N: usize>(
    v: *mut GosVec,
    layout: &'static SlotLayout<N>,
) {
    // SAFETY: the caller's contract; the blob is static.
    unsafe { vec_own_slot_layout(v, layout.blob()) };
}

/// Calls `f` with each live, non-null child pointer (and its kind)
/// inside the element slot at `slot`, per the `AGGR_OWNED` layout.
unsafe fn visit_slot_children(
    slot: *const u8,
    children: &[VecSlotChild],
    mut f: impl FnMut(*mut u8, u8),
) {
    // SAFETY: this `unsafe fn`'s caller passes `slot` an element laid out as `children`
    // describes.
    unsafe { visit_slot_child_words(slot, children, |_, child, kind| f(child, kind)) };
}

/// Same walk as [`visit_slot_children`], but the callback also receives the
/// address of the slot word holding the child. A kind whose copy takes a value
/// of its own - [`vec_elem_kind::MAP`] - writes the new handle back through it.
unsafe fn visit_slot_child_words(
    slot: *const u8,
    children: &[VecSlotChild],
    mut f: impl FnMut(*mut u8, *mut u8, u8),
) {
    for c in children {
        if c.gate >= 0 {
            // SAFETY: each child entry names a word inside the element.
            let disc = unsafe { slot.add(c.disc_word() * 8).cast::<i64>().read_unaligned() };
            if disc != c.gate {
                continue;
            }
        }
        // Slots hold child pointers exposed as integers by the flat-slot
        // ABI; recover provenance before use.
        // SAFETY: each child entry names a word inside the element.
        let word = unsafe { slot.add(c.word() * 8).cast_mut() };
        // SAFETY: `word` is that word.
        let child = unsafe { slot_read_word(word) };
        if !child.is_null() {
            f(word, child, c.kind());
        }
    }
}

/// Retain the owned children of a slot copy handed OUT of the `AGGR_OWNED`
/// vec `v`, which now shares them with the vec.
///
/// A `GosMap` carries no reference count, so a map child cannot be shared: the
/// copy takes a table of its own and the new handle is written back into the
/// slot, leaving the vec's own table to the vec. The counted children are
/// retained, as a second owner of each.
pub(crate) unsafe fn vec_retain_slot_children(v: *const GosVec, slot: *mut u8) {
    // SAFETY: this `unsafe fn`'s caller passes `v` a live `Vec`.
    let Some(children) = vec_slot_children(unsafe { &*v }) else {
        return;
    };
    // SAFETY: `slot` is an element of `v`, laid out as its record says (caller).
    unsafe { retain_slot_children(children, slot) };
}

/// [`vec_retain_slot_children`] for an element laid out as `children` say.
///
/// # Safety
/// `slot` is an element laid out as `children` describe, which now shares
/// its children.
unsafe fn retain_slot_children(children: &[VecSlotChild], slot: *mut u8) {
    // SAFETY: `slot` is laid out as `children` describe (caller).
    unsafe {
        visit_slot_child_words(slot, children, |word, child, kind| match kind {
            vec_elem_kind::STRING => crate::c_abi::string::gos_rt_str_retain(child.cast()),
            vec_elem_kind::VEC => vec_retain_header(child.cast()),
            vec_elem_kind::RC_NODE => crate::c_abi::rc::gos_rt_rc_retain(child),
            vec_elem_kind::WEAK => crate::c_abi::rc::gos_rt_rc_weak_retain(child),
            vec_elem_kind::MAP => {
                let cloned = kind_ops::clone(Kind::Map, child.cast());
                slot_write_word(word, cloned);
            }
            vec_elem_kind::SET => {
                let cloned = kind_ops::clone(Kind::Set, child.cast());
                slot_write_word(word, cloned);
            }
            vec_elem_kind::DEQUE => {
                let cloned = kind_ops::clone(Kind::Deque, child.cast());
                slot_write_word(word, cloned);
            }
            vec_elem_kind::HEAP => {
                let cloned = crate::c_abi::gos_rt_vec_clone(child.cast());
                slot_write_word(word, cloned.cast::<u8>());
            }
            vec_elem_kind::JSON => {
                let cloned = kind_ops::clone(Kind::Json, child.cast());
                slot_write_word(word, cloned);
            }
            vec_elem_kind::ITER => crate::c_abi::rc::lazy_children::retain(child.cast(), false),
            vec_elem_kind::ITER_PAIR => crate::c_abi::rc::lazy_children::retain(child.cast(), true),
            _ => {}
        });
    }
}

/// Builds a borrowing `*mut GosVec` view over an array, for a `&[T]` /
/// `&Vec<T>` parameter fed a `&array`. Word-sized element layouts point
/// directly at the source array so mutable slice writes alias the caller's
/// storage. Fixed arrays store one word per element, so sub-word element
/// views use an 8-byte stride rather than the packed Vec stride.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_vec_borrow_arr(
    elem_bytes: u32,
    data: *const u8,
    len: i64,
) -> *mut GosVec {
    ffi_entry_passthrough!({
        if len < 0 {
            crate::c_abi::panic::panic_text("Vec length must be non-negative");
        }
        window_header(
            SyncRawPtr::new(data.cast_mut()),
            len,
            elem_bytes.max(8),
            vec_elem_kind::PRIMITIVE,
            std::ptr::null(),
        )
    })
}

/// True when this header is a borrowing view in its caller's stack frame.
pub(crate) fn vec_is_frame(v: &GosVec) -> bool {
    vec_flags(v) & VEC_WINDOW_FLAGS == VEC_FRAME_FLAG
}

/// The flags that tell whether a release of a header has anything to free.
const VEC_FREE_SHAPE_FLAGS: u8 = VEC_REGION_FLAG | VEC_WINDOW_FLAGS;

/// Bit `n` is set when a header whose shape flags are `n` has nothing to free:
/// a region header, freed with its region, or a view whose header sits in its
/// caller's frame.
const VEC_FREES_NOTHING_SHAPES: u32 = {
    assert!(VEC_FREE_SHAPE_FLAGS < 32);
    let mut shapes = 0u32;
    let mut flags = 0u8;
    while flags < 32 {
        if flags & VEC_REGION_FLAG != 0 || flags & VEC_WINDOW_FLAGS == VEC_FRAME_FLAG {
            shapes |= 1 << flags;
        }
        flags += 1;
    }
    shapes
};

/// Whether a release of `v` has nothing to free: a region header or a view in
/// its caller's frame. One read of the flags and one bit test answer both.
#[inline]
pub(crate) fn vec_frees_nothing(v: &GosVec) -> bool {
    let shape = vec_flags(v) & VEC_FREE_SHAPE_FLAGS;
    VEC_FREES_NOTHING_SHAPES >> shape & 1 != 0
}

/// Builds in `header` a borrowing view over `len` elements of `stride` bytes
/// at `data`, for a parameter the callee neither keeps nor resizes. The view
/// lives for the call it is passed to, in storage the caller reserved.
///
/// # Safety
///
/// `header` addresses [`gossamer_abi::VEC_HEADER_BYTES`] writable, 8-aligned
/// bytes that outlive every use of the answer, and `data` holds `len`
/// elements of `stride` bytes for as long.
unsafe fn init_frame_view(
    header: *mut GosVec,
    stride: u32,
    data: *const u8,
    len: i64,
) -> *mut GosVec {
    if len < 0 {
        crate::c_abi::panic::panic_text("Vec length must be non-negative");
    }
    // SAFETY: this `unsafe fn`'s caller passes `header` writable storage for one header.
    unsafe {
        header.write(GosVec {
            len,
            cap: len,
            elem_bytes: stride,
            elem_kind: vec_elem_kind::PRIMITIVE,
            region_flag: std::sync::atomic::AtomicU8::new(VEC_FRAME_FLAG),
            rc: std::sync::atomic::AtomicU16::new(1),
            ptr: SyncRawPtr::new(data.cast_mut()),
            side: crate::c_abi::vec::SideWord::none(),
        });
    }
    header
}

/// [`gos_rt_vec_borrow_arr`] with its header in storage the caller reserved,
/// so the view costs no allocation.
///
/// # Safety
///
/// As `init_frame_view`, with `data` a word-slot array.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_vec_borrow_arr_into(
    header: *mut GosVec,
    elem_bytes: u32,
    data: *const u8,
    len: i64,
) -> *mut GosVec {
    ffi_entry_passthrough!({
        // SAFETY: this shim's caller passes the storage and data the contract names.
        unsafe { init_frame_view(header, elem_bytes.max(8), data, len) }
    })
}

/// Release the owned children of the element slot at `slot` of the
/// `AGGR_OWNED` vec `v` (the slot is about to be overwritten).
pub(crate) unsafe fn vec_release_slot_children(v: *const GosVec, slot: *const u8) {
    // SAFETY: this `unsafe fn`'s caller passes `v` a live `Vec`.
    let Some(children) = vec_slot_children(unsafe { &*v }) else {
        return;
    };
    // SAFETY: `slot` is an element of `v`, laid out as its record says (caller).
    unsafe { release_slot_children(children, slot) };
}

/// [`vec_release_slot_children`] for an element laid out as `children` say.
///
/// # Safety
/// `slot` is an element laid out as `children` describe, whose child shares
/// it holds and gives back here.
unsafe fn release_slot_children(children: &[VecSlotChild], slot: *const u8) {
    // SAFETY: `slot` is laid out as `children` describe (caller).
    unsafe {
        visit_slot_children(slot, children, |child, kind| match kind {
            vec_elem_kind::STRING => crate::c_abi::string::gos_rt_str_free_typed(child.cast()),
            vec_elem_kind::VEC => crate::c_abi::map::gos_rt_vec_free(child.cast()),
            vec_elem_kind::MAP => {
                kind_ops::free(Kind::Map, child.cast());
            }
            vec_elem_kind::SET => {
                kind_ops::free(Kind::Set, child.cast());
            }
            vec_elem_kind::DEQUE => {
                kind_ops::free(Kind::Deque, child.cast());
            }
            vec_elem_kind::HEAP => crate::c_abi::map::gos_rt_vec_free(child.cast()),
            vec_elem_kind::JSON => {
                kind_ops::free(Kind::Json, child.cast());
            }
            vec_elem_kind::ITER => crate::c_abi::rc::lazy_children::drop_share(child.cast(), false),
            vec_elem_kind::ITER_PAIR => {
                crate::c_abi::rc::lazy_children::drop_share(child.cast(), true);
            }
            vec_elem_kind::RC_NODE => crate::c_abi::rc::gos_rt_rc_release(child),
            vec_elem_kind::WEAK => crate::c_abi::rc::gos_rt_rc_weak_release(child),
            _ => {}
        });
    }
}

/// Writes a slot-block element - a tuple, struct, or fixed array - to a
/// `Vec` at `idx`.
///
/// The word-sized setter stores one machine word, which for a multi-slot
/// element writes the first field and leaves the rest of the slot as it
/// was. This copies the whole slot, and hands over the element's
/// reference-counted children with it: the outgoing element's shares are
/// released and the incoming slot's are retained, so the vec holds
/// exactly one share of each child it now carries.
///
/// Invalid indexing is a bounds panic, exactly as the scalar setter and
/// an indexed read are; it is never silently ignored.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_vec_set_slots(v: *mut GosVec, idx: i64, slots: *const u8) {
    ffi_entry_passthrough!({
        // SAFETY: the C-ABI contract of this shim is `vec_set_slots`'s.
        unsafe { vec_set_slots(v, idx, slots, None) };
    });
}

/// [`gos_rt_vec_set_slots`] for an element whose slot children the static
/// layout blob `layout` describes (`[count, (gate, disc_word, word, kind) *
/// count]`, the blob [`gos_rt_vec_set_slot_children`] takes). A vector holding
/// such elements reads them from the blob rather than from its side record.
///
/// # Safety
/// As [`gos_rt_vec_set_slots`]; `layout` is null or a static layout blob that
/// describes the element type of `v`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_vec_set_slots_owned(
    v: *mut GosVec,
    idx: i64,
    slots: *const u8,
    layout: *const i64,
) {
    ffi_entry_passthrough!({
        // SAFETY: `layout` is null or a static layout blob (contract).
        let children = unsafe { layout_slot_children(layout) };
        // SAFETY: the C-ABI contract of this shim is `vec_set_slots`'s.
        unsafe { vec_set_slots(v, idx, slots, children) };
    });
}

/// The element store both shims share. `layout` names the slot children of an
/// owned-children element when the caller has them, so the vector's side
/// record is not read for them. Inlined into each shim, which settles which
/// source the walks read.
///
/// # Safety
/// `v` is null or a live `Vec`, and `slots` addresses one element of its
/// width; `layout`, when given, describes the element type of `v`.
#[allow(
    clippy::inline_always,
    reason = "each shim settles `layout`, which only a copy of the body per shim folds"
)]
#[inline(always)]
unsafe fn vec_set_slots(
    v: *mut GosVec,
    idx: i64,
    slots: *const u8,
    layout: Option<&[VecSlotChild]>,
) {
    // SAFETY: `v` is the vector being written, null or live (contract).
    unsafe { crate::c_abi::vec::vec_unshare(v) };
    if v.is_null() {
        crate::c_abi::panic::panic_oob_text("vec index", idx, 0);
    }
    // SAFETY: `v` is non-null (checked above) and this shim's live `Vec` argument, not
    // otherwise accessed during the call (C-ABI contract).
    let vec = unsafe { &mut *v };
    if idx < 0 || idx >= vec.len {
        crate::c_abi::panic::panic_oob_text("vec index", idx, vec.len);
    }
    let stride = vec.elem_bytes as usize;
    if slots.is_null() || vec.ptr.is_null() || stride == 0 {
        return;
    }
    let kind = vec.elem_kind;
    // One read of the side word serves both the release and the retain, and
    // an owned-children element whose layout the caller has needs none.
    let side = match (kind, layout) {
        (vec_elem_kind::AGGR_OWNED, Some(_)) => std::ptr::null(),
        (vec_elem_kind::AGGR_OWNED | vec_elem_kind::AGGR_GUARDED, _) => vec.side.layout(),
        _ => std::ptr::null(),
    };
    let meta = if kind == vec_elem_kind::AGGR_GUARDED {
        side
    } else {
        std::ptr::null()
    };
    let children = match (kind, layout) {
        (vec_elem_kind::AGGR_OWNED, Some(layout)) => Some(layout),
        // SAFETY: a side word names null or a static layout blob.
        (vec_elem_kind::AGGR_OWNED, None) => unsafe { layout_slot_children(side) },
        _ => None,
    };
    // SAFETY: `idx` is below the vec's length (checked above), so the element lies inside its
    // buffer.
    let destination = unsafe { vec.ptr.as_ptr().add(idx as usize * stride) };
    // SAFETY: `destination` is the element being overwritten, whose child shares it held.
    unsafe {
        match kind {
            vec_elem_kind::AGGR_OWNED => {
                if let Some(children) = children {
                    release_slot_children(children, destination);
                }
            }
            vec_elem_kind::AGGR_GUARDED if !meta.is_null() => {
                crate::c_abi::rc::gos_rt_aggr_release_children(destination, meta);
            }
            _ => {}
        }
        crate::c_abi::string::copy_small_bytes(slots, destination, stride);
        match kind {
            vec_elem_kind::AGGR_OWNED => {
                if let Some(children) = children {
                    retain_slot_children(children, destination);
                }
            }
            vec_elem_kind::AGGR_GUARDED if !meta.is_null() => {
                crate::c_abi::rc::gos_rt_aggr_retain_children(destination, meta);
            }
            _ if vec_is_region(vec) => vec_hold_slot_children(vec, destination),
            _ => {}
        }
    }
}

/// Release the owned children of every element of an `AGGR_OWNED`
/// vec. Called by `gos_rt_vec_free` before the buffer is reclaimed,
/// closing the early-`break` leak: slots the consumer never walked
/// still drop their strings / nested vecs here.
pub(crate) unsafe fn vec_release_owned_children(v: &GosVec) {
    if rc_trace_enabled() {
        trace_deep_free(v);
    }
    let Some(children) = vec_slot_children(v) else {
        return;
    };
    if v.ptr.is_null() {
        return;
    }
    let stride = v.elem_bytes as usize;
    if stride == 0 {
        return;
    }
    for i in 0..v.len.max(0) as usize {
        // SAFETY: `i` is below the vec's length, and each element holds the child shares its slot
        // children name.
        unsafe {
            visit_slot_children(v.ptr.add(i * stride), children, |child, kind| match kind {
                vec_elem_kind::STRING => crate::c_abi::string::gos_rt_str_free_typed(child.cast()),
                vec_elem_kind::VEC => crate::c_abi::map::gos_rt_vec_free(child.cast()),
                vec_elem_kind::MAP => {
                    kind_ops::free(Kind::Map, child.cast());
                }
                vec_elem_kind::SET => {
                    kind_ops::free(Kind::Set, child.cast());
                }
                vec_elem_kind::DEQUE => {
                    kind_ops::free(Kind::Deque, child.cast());
                }
                vec_elem_kind::HEAP => crate::c_abi::map::gos_rt_vec_free(child.cast()),
                vec_elem_kind::JSON => {
                    kind_ops::free(Kind::Json, child.cast());
                }
                vec_elem_kind::ITER => {
                    crate::c_abi::rc::lazy_children::drop_share(child.cast(), false);
                }
                vec_elem_kind::ITER_PAIR => {
                    crate::c_abi::rc::lazy_children::drop_share(child.cast(), true);
                }
                vec_elem_kind::RC_NODE => crate::c_abi::rc::gos_rt_rc_release(child),
                vec_elem_kind::WEAK => crate::c_abi::rc::gos_rt_rc_weak_release(child),
                _ => {}
            });
        }
    }
}

/// Increment a `GosVec`'s strong count by one. The `String`-field
/// counterpart `gos_rt_str_retain` bumps a shared string; this bumps a
/// shared `Vec`/`[T]` reached as a by-value struct field, so a struct copy
/// (`let b = a`) gives both owners a share and each `gos_rt_vec_free` at
/// their deaths balances. Null-safe; region and count-0 headers handled by
/// `vec_retain_header`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_retain(v: *mut GosVec) {
    ffi_entry!({
        // SAFETY: `v` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `vec_retain_header` accepts.
        unsafe { vec_retain_header(v) };
    });
}

/// Marks a Vec and every counted value reachable from it as shared before
/// the Vec is published to another goroutine: its header and its String and
/// node elements switch to atomic counting. Nested Vecs and aggregate-owned
/// element slots are walked recursively.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_mark_shared(v: *mut GosVec) {
    ffi_entry!({
        if v.is_null() {
            return;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        if !vec_is_region(vec) {
            vec_mark_header_shared(vec);
        }
        if vec.ptr.is_null() || vec.len <= 0 {
            return;
        }
        // SAFETY: `vec` is live, so the values its elements hold are.
        unsafe {
            visit_held(vec, |kind, child| {
                crate::c_abi::rc::mark_shared_child(kind, child);
            });
        }
    });
}

/// Calls `f` with each heap value in `v` and its child kind
/// ([`gossamer_abi::rc`]).
///
/// # Safety
/// `v` is live and not written during the call.
pub(crate) unsafe fn visit_held(v: &GosVec, mut f: impl FnMut(i64, *mut u8)) {
    use gossamer_abi::rc::RC_CHILD_RC;
    let stride = v.elem_bytes as usize;
    if v.ptr.is_null() || v.len <= 0 || stride == 0 {
        return;
    }
    let elements = (0..v.len as usize).map(|index| {
        // SAFETY: `index` is below the vector's length.
        unsafe { v.ptr.add(index * stride) }
    });
    if v.elem_kind == vec_elem_kind::AGGR_GUARDED {
        // SAFETY: `v` is live (the caller's contract).
        let meta = unsafe { vec_elem_meta(v) };
        if !meta.is_null() {
            for element in elements {
                // SAFETY: each element is laid out as `meta` describes.
                unsafe {
                    crate::c_abi::rc::copy_blob::visit_guarded_children(element, meta, |child| {
                        f(RC_CHILD_RC, child);
                    });
                }
            }
        }
        return;
    }
    if let Some(children) = vec_slot_children(v) {
        for element in elements {
            // SAFETY: each element is laid out as the vector's slot children describe.
            unsafe {
                visit_slot_children(element, children, |child, kind| {
                    if let Some(kind) = child_kind_of(kind) {
                        f(kind, child);
                    }
                });
            }
        }
        return;
    }
    if stride == 8
        && let Some(kind) = child_kind_of(v.elem_kind)
    {
        for element in elements {
            // SAFETY: the element is one word.
            let child = unsafe { slot_read_word(element) };
            if !child.is_null() {
                f(kind, child);
            }
        }
    }
}

/// The child kind ([`gossamer_abi::rc`]) for `elem_kind`, or `None` if it is
/// not a heap value.
pub(crate) fn child_kind_of(elem_kind: u8) -> Option<i64> {
    use gossamer_abi::rc;
    Some(match elem_kind {
        vec_elem_kind::STRING
        | vec_elem_kind::ERROR
        | vec_elem_kind::RC_NODE
        | vec_elem_kind::RC_ENUM => rc::RC_CHILD_RC,
        vec_elem_kind::VEC => rc::RC_CHILD_VEC,
        vec_elem_kind::MAP => rc::RC_CHILD_MAP,
        vec_elem_kind::SET => rc::RC_CHILD_SET,
        vec_elem_kind::DEQUE => rc::RC_CHILD_DEQUE,
        vec_elem_kind::HEAP => rc::RC_CHILD_HEAP,
        vec_elem_kind::ITER => rc::RC_CHILD_ITER,
        vec_elem_kind::ITER_PAIR => rc::RC_CHILD_ITER_PAIR,
        vec_elem_kind::WEAK => rc::RC_CHILD_WEAK,
        vec_elem_kind::JSON => rc::RC_CHILD_JSON,
        _ => return None,
    })
}

/// The size of a vector's header and buffer in bytes.
pub(crate) fn held_bytes(v: &GosVec) -> usize {
    let capacity = usize::try_from(v.cap.max(v.len)).unwrap_or(0);
    std::mem::size_of::<GosVec>() + capacity.saturating_mul(v.elem_bytes as usize)
}

/// Pins `v`. The counts of its header and buffer no longer change, and copies
/// share the buffer without being counted.
///
/// # Safety
///
/// `v` is a live vector.
pub(crate) unsafe fn vec_pin(v: *mut GosVec) {
    // SAFETY: `v` is live (the caller's contract).
    let vec = unsafe { &*v };
    if vec_is_region(vec) || vec_is_window(vec) || vec_is_frame(vec) || vec_is_str_view(vec) {
        return;
    }
    // A count at its ceiling stays there (see `vec_release_count`).
    vec_rc_atomic(vec).store(u16::MAX, std::sync::atomic::Ordering::Release);
    if vec_buffer_shareable(vec) {
        pin_buffer(vec.ptr.as_const_ptr());
        vec.region_flag
            .fetch_or(VEC_SHARED_FLAG, std::sync::atomic::Ordering::Release);
    }
}

/// Whether `GOS_RC_TRACE` was set at first use: prints one line per vec
/// retain and release so a leak's per-pointer balance can be read off a run.
/// The switch arms the shared instrumentation flag, so a program without any
/// tests that one byte and nothing else.
#[inline]
pub(crate) fn rc_trace_enabled() -> bool {
    crate::c_abi::ledger::instrumentation_armed() && rc_trace_requested()
}

#[cold]
#[inline(never)]
fn rc_trace_requested() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("GOS_RC_TRACE").is_some())
}

/// Prints one line of [`rc_trace_enabled`]'s trace.
// Out of line so that a retain or a release keeps no stack space for it.
#[cold]
#[inline(never)]
pub(crate) fn trace_count(what: &str, v: *const GosVec, old_rc: Option<u16>) {
    match old_rc {
        Some(old_rc) => eprintln!("{what} v={v:p} old_rc={old_rc}"),
        None => eprintln!("{what} v={v:p}"),
    }
}

/// Prints the line of [`rc_trace_enabled`]'s trace for the elements of `v`.
// Out of line for the reason `trace_count` is.
#[cold]
#[inline(never)]
fn trace_deep_free(v: &GosVec) {
    eprintln!(
        "VDEEPF  v={:p} children={} kind={}",
        std::ptr::from_ref(v),
        vec_slot_children(v).map_or(0, <[_]>::len),
        v.elem_kind
    );
}

/// Bump a non-region `GosVec`'s strong count by one (the header-RC
/// counterpart of `gos_rt_str_retain` for nested-vec children).
pub(crate) unsafe fn vec_retain_header(v: *mut GosVec) {
    if v.is_null() {
        return;
    }
    if rc_trace_enabled() {
        trace_count("VRETAIN", v, None);
    }
    // SAFETY: `v` is non-null (checked above), and this `unsafe fn`'s caller passes a live `Vec`.
    let vec = unsafe { &*v };
    if vec_is_region(vec) {
        return;
    }
    // A header that constructors never counted reads 0 and is treated as
    // held once, so a retain takes it to 2. A count at its ceiling stays
    // there ([`vec_release_count`]).
    let atomic = vec_rc_atomic(vec);
    let current = atomic.load(std::sync::atomic::Ordering::Relaxed);
    if current & VEC_RC_COUNT == VEC_RC_COUNT {
        return;
    }
    let next = |word: u16| (word & VEC_RC_THREADS) | ((word & VEC_RC_COUNT).max(1) + 1);
    if current & VEC_RC_THREADS == 0 {
        // Only the thread that holds a header nothing has marked shared
        // counts it, so a plain store cannot lose another holder's update.
        atomic.store(next(current), std::sync::atomic::Ordering::Relaxed);
        return;
    }
    // A header `GOS_RC_CHECK` kept reads as shared, so only this branch can
    // meet one.
    check_vec_live(vec, "retained");
    let _ = atomic.fetch_update(
        std::sync::atomic::Ordering::Relaxed,
        std::sync::atomic::Ordering::Relaxed,
        |word| (word & VEC_RC_COUNT != VEC_RC_COUNT).then(|| next(word)),
    );
}

/// Propagates ownership-bearing element kinds from `src` to `out`
/// after `out` received a raw copy of (some of) `src`'s slots.
/// String and RC-node children gain a retained share. Nested Vec children are
/// cloned and the copied slot is rewritten, preserving Vec value semantics
/// recursively instead of exposing a shared growable header. Covers `STRING`,
/// `VEC`, `RC_ENUM` and
/// `AGGR_OWNED` element kinds; `AGGR_GUARDED` keeps its dedicated
/// copy-blob path at the existing call sites. No-op for primitive /
/// region / null vecs.
/// Gives `out`, whose first `src.len` slots are a raw copy of `src`'s, its own
/// share of every element: guarded aggregates retain their copy-blob children
/// under the source's element metadata, and owned pointer slots retain or
/// clone through [`vec_share_owned_elements`].
pub(crate) unsafe fn vec_adopt_element_shares(src: *const GosVec, out: *mut GosVec) {
    if src.is_null() || out.is_null() {
        return;
    }
    // SAFETY: `src` is non-null (checked above), and this `unsafe fn`'s caller passes a live
    // `Vec`.
    let s = unsafe { &*src };
    if s.elem_kind == vec_elem_kind::AGGR_GUARDED {
        // SAFETY: this function's contract covers `src`, as `vec_elem_meta` requires.
        let meta = unsafe { vec_elem_meta(src) };
        if !meta.is_null() {
            // SAFETY: `out` is a live vec the caller made to hold `src`'s elements.
            unsafe { gos_rt_vec_set_elem_meta(out, meta) };
            // SAFETY: `out` is non-null (checked above), and this `unsafe fn`'s caller passes a
            // live `Vec`.
            let data = unsafe { (*out).ptr.as_ptr() };
            let stride = s.elem_bytes as usize;
            for i in 0..s.len.max(0) as usize {
                // SAFETY: `i` is below `src`'s length, which `out` matches, and each element is
                // laid out as `meta` describes.
                unsafe {
                    crate::c_abi::rc::gos_rt_aggr_retain_children(data.add(i * stride), meta);
                }
            }
        }
    }
    // SAFETY: this `unsafe fn`'s caller passes `src`, `out` live; each is checked above or
    // accepted null by `vec_share_owned_elements`.
    unsafe { vec_share_owned_elements(src, out) };
}

/// Gives each of the first `len` elements of `out`, one-word elements of
/// `kind` that it holds as raw copies, a share of its own: a count for a
/// string, node, or vector, a weak share for a `Weak`, and a copy of its own
/// for a map or a JSON handle, which carry no count.
///
/// # Safety
///
/// `out` is a live `Vec` of at least `len` elements of `kind`, accessed by
/// nothing else during the call.
unsafe fn take_word_element_shares(out: *mut GosVec, kind: u8, len: usize) {
    for i in 0..len {
        // Exposed-integer slot (flat-slot ABI); recover provenance.
        // SAFETY: `out` is live (this `unsafe fn`'s contract).
        let slot = unsafe { (*out).ptr.add(i * 8) };
        // SAFETY: `slot` is an element of `out` below its length.
        let child = unsafe { slot_read_word(slot) };
        if child.is_null() {
            continue;
        }
        match kind {
            // SAFETY: a non-null element of a `STRING` vec is a live string body.
            vec_elem_kind::STRING => unsafe {
                crate::c_abi::string::gos_rt_str_retain(child.cast());
            },
            // SAFETY: a non-null element of an `RC_ENUM` vec is a live node.
            vec_elem_kind::RC_ENUM => unsafe {
                crate::c_abi::rc::gos_rt_rc_retain(child);
            },
            // SAFETY: a non-null element of a `WEAK` vec is a block its weak share keeps
            // allocated.
            vec_elem_kind::WEAK => unsafe {
                crate::c_abi::rc::gos_rt_rc_weak_retain(child);
            },
            // A JSON handle carries no count, so the copy takes a box
            // of its own onto the same document.
            // SAFETY: a non-null element of a `JSON` vec is a live handle.
            vec_elem_kind::JSON => unsafe {
                let cloned = kind_ops::clone(Kind::Json, child.cast());
                slot_write_word(slot, cloned);
            },
            // A `GosMap` carries no reference count, so a map element
            // cannot be shared: the copy takes a table of its own and
            // the new handle goes back into the slot, leaving the
            // source's table to the source. Both vectors free their
            // elements, so one table under two of them is freed twice.
            // SAFETY: a non-null element of a `MAP` vec is a live `Map`, and `slot` is
            // its word in `out`.
            vec_elem_kind::MAP => unsafe {
                let cloned = kind_ops::clone(Kind::Map, child.cast());
                slot_write_word(slot, cloned);
            },
            // SAFETY: a non-null element of a container vec is a live `Vec`, and `slot`
            // is its word in `out`.
            _ => unsafe {
                let cloned = crate::c_abi::gos_rt_vec_clone(child.cast());
                slot_write_word(slot, cloned.cast::<u8>());
            },
        }
    }
}

pub(crate) unsafe fn vec_share_owned_elements(src: *const GosVec, out: *mut GosVec) {
    if src.is_null() || out.is_null() {
        return;
    }
    // SAFETY: `src` is non-null (checked above), and this `unsafe fn`'s caller passes a live
    // `Vec`.
    let s = unsafe { &*src };
    // A copy of narrow signed, `f32`, or plain aggregate elements reads them as
    // the source does.
    if matches!(
        s.elem_kind,
        vec_elem_kind::SIGNED | vec_elem_kind::F32 | vec_elem_kind::AGGR_FLAT
    ) {
        // SAFETY: `out` is non-null (checked above) and, by this function's caller, a live `Vec`
        // not otherwise accessed during the call.
        let o = unsafe { &mut *out };
        if o.elem_bytes == s.elem_bytes {
            o.elem_kind = s.elem_kind;
        }
        return;
    }
    // A region vec keeps its element kind and records its elements' layout
    // alone, so a copy of one reads the layout from that record.
    if s.elem_kind != vec_elem_kind::AGGR_OWNED
        && vec_is_region(s)
        && let Some(children) = vec_slot_children(s)
    {
        // SAFETY: `src` and `out` are live (this `unsafe fn`'s caller) and `out` holds raw
        // copies of `src`'s elements, laid out as `children` describe.
        unsafe { adopt_slot_children(src, out, children) };
        return;
    }
    match s.elem_kind {
        vec_elem_kind::STRING
        | vec_elem_kind::VEC
        | vec_elem_kind::RC_ENUM
        | vec_elem_kind::WEAK
        | vec_elem_kind::MAP
        | vec_elem_kind::JSON
            if s.elem_bytes == 8 =>
        {
            // SAFETY: `out` is non-null (checked above), and this `unsafe fn`'s caller passes a
            // live `Vec` not otherwise accessed during the call.
            unsafe { (*out).elem_kind = s.elem_kind };
            // SAFETY: `out` is non-null (checked above), and this `unsafe fn`'s caller passes a
            // live `Vec`.
            let len = unsafe { (*out).len.max(0) as usize };
            // SAFETY: `out` is live and holds raw copies of elements of kind `s.elem_kind`.
            unsafe { take_word_element_shares(out, s.elem_kind, len) };
        }
        vec_elem_kind::AGGR_OWNED => {
            if rc_trace_enabled() {
                eprintln!(
                    "VSHARE  src={src:p} out={out:p} children={}",
                    vec_slot_children(s).map_or(0, <[_]>::len)
                );
            }
            if let Some(children) = vec_slot_children(s) {
                // SAFETY: `src` and `out` are live (this `unsafe fn`'s caller) and `out` holds
                // raw copies of `src`'s elements, laid out as `children` describe.
                unsafe { adopt_slot_children(src, out, children) };
            } else {
                // Layout unknown (cannot happen for live vecs; defensive):
                // fall back to a shallow copy that never double-frees.
                // SAFETY: `out` is non-null (checked above), and this `unsafe fn`'s caller passes
                // a live `Vec` not otherwise accessed during the call.
                let o = unsafe { &mut *out };
                o.elem_kind = vec_elem_kind::PRIMITIVE;
            }
        }
        _ => {}
    }
}

/// Gives `out`, whose slots are raw copies of `src`'s elements laid out as
/// `children` describe, its own share of every heap child those elements
/// hold. A region vec keeps the shares its region gives back at pop, with a
/// copy of each nested vector, as a value copy needs; any other vec takes
/// them as an owned vec does.
///
/// # Safety
///
/// `src` and `out` are live `Vec`s, and `out`'s first `len` slots are raw
/// copies of `src`'s elements.
#[inline]
unsafe fn adopt_slot_children(src: *const GosVec, out: *mut GosVec, children: &[VecSlotChild]) {
    // SAFETY: `src` is live (caller).
    let s = unsafe { &*src };
    // SAFETY: `out` is live (caller) and not otherwise borrowed here.
    if vec_is_region(unsafe { &*out }) {
        // SAFETY: as above; the record is written before any element is read.
        let o = unsafe { &mut *out };
        if vec_slot_children(o).is_none() {
            record_region_slot_layout(o, s.side.layout());
        }
        let (data, stride, len) = (o.ptr.as_ptr(), o.elem_bytes as usize, o.len.max(0) as usize);
        if stride == 0 || data.is_null() {
            return;
        }
        for i in 0..len {
            // SAFETY: element `i` of `out` lies below its length, laid out as its record says.
            unsafe { hold_slot_children(out, data.add(i * stride), SlotVecs::Copied) };
        }
        return;
    }
    // A vector taking a buffer of its own already carries the layout `src`
    // reads it from.
    let layout = s.side.layout();
    // SAFETY: `out` is a live `Vec` (this `unsafe fn`'s caller).
    let installed = unsafe {
        let o = &*out;
        o.elem_kind == vec_elem_kind::AGGR_OWNED && o.side.layout() == layout
    };
    if !installed {
        // SAFETY: a side word names null or a static layout blob.
        let named = unsafe { layout_slot_children(layout) };
        if named.is_some_and(|named| std::ptr::eq(named, children)) {
            // SAFETY: this function's contract covers `out`; `layout` is the
            // static blob `src` names.
            unsafe { vec_own_slot_layout(out, layout) };
        } else {
            // SAFETY: this function's contract covers `out`.
            unsafe { vec_own_slot_children(out, children) };
        }
    }
    // SAFETY: `out` is a live `Vec` (this `unsafe fn`'s caller).
    let (data, stride, len) = unsafe {
        let o = &*out;
        (o.ptr.as_ptr(), o.elem_bytes as usize, o.len.max(0) as usize)
    };
    if stride == 0 || data.is_null() {
        return;
    }
    for i in 0..len {
        // SAFETY: `i` is below `out`'s length.
        let slot = unsafe { data.add(i * stride) };
        // SAFETY: `slot` is an element laid out as `children` describe.
        unsafe { copy_slot_children(children, slot) };
    }
}

/// Copies the children of the element at `slot`, which is a raw copy of another
/// element.
/// Strings and heap nodes are shared by adding a reference. Vectors, maps, and
/// sets are mutable, so they are copied and the slot is updated. A JSON handle
/// can only have one owner, so the element gets a new handle to the same
/// document.
///
/// # Safety
/// `slot` is an element laid out as `children` describe.
unsafe fn copy_slot_children(children: &[VecSlotChild], slot: *mut u8) {
    // SAFETY: `slot` is an element laid out as `children` describe.
    unsafe {
        visit_slot_child_words(slot, children, |word, child, kind| match kind {
            vec_elem_kind::STRING => {
                crate::c_abi::string::gos_rt_str_retain(child.cast());
            }
            vec_elem_kind::VEC => {
                let cloned = crate::c_abi::gos_rt_vec_clone(child.cast());
                slot_write_word(word, cloned.cast::<u8>());
            }
            vec_elem_kind::MAP => {
                let cloned = kind_ops::clone(Kind::Map, child.cast());
                slot_write_word(word, cloned);
            }
            vec_elem_kind::SET => {
                let cloned = kind_ops::clone(Kind::Set, child.cast());
                slot_write_word(word, cloned);
            }
            vec_elem_kind::DEQUE => {
                let cloned = kind_ops::clone(Kind::Deque, child.cast());
                slot_write_word(word, cloned);
            }
            vec_elem_kind::HEAP => {
                let cloned = crate::c_abi::gos_rt_vec_clone(child.cast());
                slot_write_word(word, cloned.cast::<u8>());
            }
            vec_elem_kind::JSON => {
                let cloned = kind_ops::clone(Kind::Json, child.cast());
                slot_write_word(word, cloned);
            }
            vec_elem_kind::ITER => {
                crate::c_abi::rc::lazy_children::retain(child.cast(), false);
            }
            vec_elem_kind::ITER_PAIR => {
                crate::c_abi::rc::lazy_children::retain(child.cast(), true);
            }
            vec_elem_kind::RC_NODE => crate::c_abi::rc::gos_rt_rc_retain(child),
            vec_elem_kind::WEAK => crate::c_abi::rc::gos_rt_rc_weak_retain(child),
            _ => {}
        });
    }
}

/// Tags a vec of `i8`, `i16`, or `i32` elements as signed, so a read of a
/// narrow element sign-extends (see [`vec_elem_kind::SIGNED`]). A vec whose
/// elements are whole words, or that already carries a kind, is left alone,
/// so a vec built signed is never written here.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_mark_signed_elems(v: *mut GosVec) {
    if v.is_null() {
        return;
    }
    // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
    let vec = unsafe { &mut *v };
    if vec.elem_kind == vec_elem_kind::PRIMITIVE && matches!(vec.elem_bytes, 1 | 2 | 4) {
        vec.elem_kind = vec_elem_kind::SIGNED;
    }
}

/// A copy of `v` holding a scalar of a packed element type at one word per
/// element, the layout the deques and scalar heaps keep. A vector already at
/// a word or wider, or of packed aggregates, is copied as it is.
///
/// # Safety
/// `v` is null or a live `GosVec`.
pub(crate) unsafe fn vec_word_copy(v: *const GosVec) -> *mut GosVec {
    // SAFETY: this `unsafe fn`'s caller passes `v` null or a live `Vec`.
    let Some(src) = (unsafe { VecView::of(v) }) else {
        return gos_rt_vec_new(8);
    };
    if src.width() >= 8 || vec_elem_is_inline_aggregate(src.header()) {
        // SAFETY: `v` is non-null here and live (this `unsafe fn`'s contract).
        return unsafe { crate::c_abi::string::gos_rt_vec_clone(v) };
    }
    let out = gos_rt_vec_with_capacity(8, src.header().len.max(0));
    for word in src.words() {
        // SAFETY: `out` is the fresh word vec made above, or null, which `gos_rt_vec_push_i64`
        // accepts.
        unsafe { gos_rt_vec_push_i64(out, word) };
    }
    out
}

/// Brings a vector whose element type packs to `width` bytes to that width,
/// so compiled code indexes it at a constant stride. Runtime shims carry
/// scalars as words and build such a vector with one word per element (an
/// `f32` as the `f64` holding its value); compiled code calls this where the
/// vector gets its element type. A vector already at `width` keeps its
/// elements. Either way a signed element type tags the vector signed (see
/// [`vec_elem_kind::SIGNED`]).
///
/// # Safety
///
/// `v` is null or a live `Vec` this frame holds.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_settle_narrow(v: *mut GosVec, width: i64, kind: i64) {
    if v.is_null() {
        return;
    }
    // SAFETY: `v` is a handle from compiled code, checked non-null above.
    let eb = unsafe { (*v).elem_bytes };
    if i64::from(eb) == 8 && matches!(width, 1 | 2 | 4) {
        // SAFETY: forwarded from the caller.
        unsafe { vec_pack_words(v, width as usize, kind == gossamer_abi::narrow_elem::F32) };
    }
    // SAFETY: as above; the packing has finished writing the header.
    let vec = unsafe { &mut *v };
    let tag = match kind {
        gossamer_abi::narrow_elem::SIGNED => vec_elem_kind::SIGNED,
        gossamer_abi::narrow_elem::F32 => vec_elem_kind::F32,
        _ => return,
    };
    if vec.elem_kind == vec_elem_kind::PRIMITIVE && i64::from(vec.elem_bytes) == width {
        vec.elem_kind = tag;
    }
}

/// Stores each element of `v`, the packed copy of an array a call borrowed
/// mutably, back into the array's one-word slots at `data`, as the word
/// compiled code carries for it.
///
/// # Safety
///
/// `v` is null or a live `Vec` of scalar elements; `data` is null or holds
/// at least `v`'s length of writable 8-byte slots.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_store_to_arr(v: *const GosVec, data: *mut u8) {
    if v.is_null() || data.is_null() {
        return;
    }
    // SAFETY: `v` is live (caller).
    let vec = unsafe { &*v };
    for i in 0..vec.len.max(0) {
        // SAFETY: `i` is below the length; slot `i` is writable (caller).
        unsafe {
            let word = vec_elem_load_i64(vec, i);
            data.add(i as usize * 8).cast::<i64>().write_unaligned(word);
        }
    }
}

/// Repacks the one-word elements of `v` to `width` bytes in place: the low
/// bytes of each integer word, or the `f32` an `f64` word holds. The buffer
/// keeps its bytes, so its capacity in elements grows by `8 / width`.
///
/// # Safety
///
/// `v` is a live `Vec` of one-word scalar elements this frame holds.
#[cold]
unsafe fn vec_pack_words(v: *mut GosVec, width: usize, float: bool) {
    // SAFETY: `v` is live (caller); a buffer copies share is copied first.
    unsafe { vec_unshare(v) };
    // SAFETY: `v` is live and, unshared, written here alone.
    let vec = unsafe { &mut *v };
    // A view's elements belong to the storage it views, which its own
    // element type lays out.
    if vec_is_window(vec) || vec_is_frame(vec) || vec_is_str_view(vec) {
        return;
    }
    let len = vec.len.max(0) as usize;
    let data = vec.ptr.as_ptr();
    for i in 0..len {
        // SAFETY: element `i` is one word in `len` words of the buffer; the
        // packed element `i` ends at or before word `i`'s end, so no write
        // reaches a word not yet read.
        unsafe {
            let word = data.add(i * 8).cast::<u64>().read_unaligned();
            let dst = data.add(i * width);
            match (width, float) {
                (4, true) => dst
                    .cast::<f32>()
                    .write_unaligned(f64::from_bits(word) as f32),
                (4, false) => dst.cast::<u32>().write_unaligned(word as u32),
                (2, _) => dst.cast::<u16>().write_unaligned(word as u16),
                _ => dst.write(word as u8),
            }
        }
    }
    vec.elem_bytes = width as u32;
    vec.cap = vec.cap.max(0) * (8 / width as i64);
}

/// Tags `v` as owning reference-counted enum-node elements
/// ([`vec_elem_kind::RC_ENUM`]): `gos_rt_vec_free` releases each element
/// and storage duplication retains each copy. Emitted by the MIR
/// lowering right after constructing a vec whose element type is a
/// payload-bearing user enum. Only a `PRIMITIVE` vec is re-tagged, so a
/// meta set by a materializer shim is never clobbered. No-op for null /
/// region vecs (region storage is freed wholesale and never walked).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_mark_rc_elems(v: *mut GosVec) {
    if v.is_null() {
        return;
    }
    // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
    let vec = unsafe { &mut *v };
    if vec_is_region(vec) || vec.elem_kind != vec_elem_kind::PRIMITIVE || vec.elem_bytes != 8 {
        return;
    }
    vec.elem_kind = vec_elem_kind::RC_ENUM;
}

/// Tags `v` as holding `Weak` elements ([`vec_elem_kind::WEAK`]): a push
/// moves the frame's weak share in, `gos_rt_vec_free` gives each back, and
/// storage duplication (clone / slice) takes one per copy. Emitted by the MIR
/// lowering right after constructing a vec of `Weak` elements. Only a
/// `PRIMITIVE` vec is re-tagged; no-op for null / region vecs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_mark_weak_elems(v: *mut GosVec) {
    if v.is_null() {
        return;
    }
    // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
    let vec = unsafe { &mut *v };
    if vec_is_region(vec) || vec.elem_kind != vec_elem_kind::PRIMITIVE || vec.elem_bytes != 8 {
        return;
    }
    vec.elem_kind = vec_elem_kind::WEAK;
}

/// Tags `v` as owning nested-vec elements ([`vec_elem_kind::VEC`]):
/// `gos_rt_vec_free` releases each element vec's share and storage
/// duplication (clone / slice / filter) retains each copy. Emitted by
/// the MIR lowering right after constructing a vec whose element type
/// is itself `Vec`/`[T]`; the pushes minted the container's shares.
/// Only a `PRIMITIVE` vec is re-tagged; no-op for null / region vecs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_mark_vec_elems(v: *mut GosVec) {
    if v.is_null() {
        return;
    }
    // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
    let vec = unsafe { &mut *v };
    if vec_is_region(vec) || vec.elem_kind != vec_elem_kind::PRIMITIVE || vec.elem_bytes != 8 {
        return;
    }
    vec.elem_kind = vec_elem_kind::VEC;
    vec_move_to_buffer(vec);
}

/// Tags `v` as owning `String` elements ([`vec_elem_kind::STRING`]):
/// `gos_rt_vec_free` releases each element and storage duplication retains
/// each copy. Emitted by the MIR lowering after a runtime shim whose callback
/// answered each element as a fresh share. Only a `PRIMITIVE` vec is
/// re-tagged; no-op for null / region vecs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_mark_str_elems(v: *mut GosVec) {
    if v.is_null() {
        return;
    }
    // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
    let vec = unsafe { &mut *v };
    if vec_is_region(vec) || vec.elem_kind != vec_elem_kind::PRIMITIVE || vec.elem_bytes != 8 {
        return;
    }
    vec.elem_kind = vec_elem_kind::STRING;
}

/// Tags `v` as owning `Map` elements ([`vec_elem_kind::MAP`]): `gos_rt_vec_free`
/// frees each table and storage duplication copies each one. Emitted by the
/// MIR lowering after a runtime shim whose callback answered each element as a
/// table of its own. Only a `PRIMITIVE` vec is re-tagged; no-op for null /
/// region vecs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_mark_map_elems(v: *mut GosVec) {
    if v.is_null() {
        return;
    }
    // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
    let vec = unsafe { &mut *v };
    if vec_is_region(vec) || vec.elem_kind != vec_elem_kind::PRIMITIVE || vec.elem_bytes != 8 {
        return;
    }
    vec.elem_kind = vec_elem_kind::MAP;
}

/// Tags `v` as owning `json::Value` elements ([`vec_elem_kind::JSON`]):
/// `gos_rt_vec_free` frees each handle and storage duplication copies each
/// one. Only a `PRIMITIVE` vec is re-tagged; no-op for null / region vecs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_mark_json_elems(v: *mut GosVec) {
    if v.is_null() {
        return;
    }
    // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
    let vec = unsafe { &mut *v };
    if vec_is_region(vec) || vec.elem_kind != vec_elem_kind::PRIMITIVE || vec.elem_bytes != 8 {
        return;
    }
    vec.elem_kind = vec_elem_kind::JSON;
}

/// Width of the header prefix every inline element access reads: length at
/// offset 0, element width at 16, and the data pointer at 24.
pub const VEC_HEADER_PREFIX_BYTES: usize = 32;

/// A vector of copies of the header prefix of each nested-vector element of
/// `v`, one [`VEC_HEADER_PREFIX_BYTES`]-wide primitive element per row, with a
/// null row copied as zeros (an empty row).
///
/// The address of element `i` serves as row `i`'s handle for reading its
/// length and elements: the copy names the same length and the same element
/// storage the row does for as long as no row is resized and `v` itself is not
/// changed, which the compiler proves for the loop nest that builds the table.
/// A reader then reaches a row's elements from the table without first loading
/// the row's own header.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_header_table(v: *const GosVec) -> *mut GosVec {
    ffi_entry!({
        let len = if v.is_null() {
            0
        } else {
            // SAFETY: `v` is non-null and this shim's live `Vec` argument (C-ABI contract).
            unsafe { (*v).len.max(0) }
        };
        let table = {
            alloc_box_vec(
                VEC_HEADER_PREFIX_BYTES as u32,
                vec_elem_kind::PRIMITIVE,
                len,
                len,
            )
        };
        if len == 0 || table.is_null() {
            return table;
        }
        // SAFETY: `v` is non-null (its length was read above) and live.
        let rows = unsafe { (*v).ptr };
        // SAFETY: `table` is the non-null vec just made.
        let out = unsafe { (*table).ptr };
        for i in 0..len as usize {
            // SAFETY: `i` is below the row vec's length.
            let row = unsafe { slot_read_word(rows.add(i * 8)) }.cast::<u8>();
            // SAFETY: `table` holds `len` prefixes of `VEC_HEADER_PREFIX_BYTES` bytes.
            let dst = unsafe { out.add(i * VEC_HEADER_PREFIX_BYTES) };
            if row.is_null() {
                // SAFETY: `dst` addresses one prefix of the table.
                unsafe { std::ptr::write_bytes(dst, 0, VEC_HEADER_PREFIX_BYTES) };
            } else {
                // SAFETY: a non-null row is a live `Vec` header of at least the prefix's size,
                // and `dst` one prefix of the table.
                unsafe { std::ptr::copy_nonoverlapping(row, dst, VEC_HEADER_PREFIX_BYTES) };
            }
        }
        table
    })
}

/// Whether a walk of `vec`'s nested vectors in index order already meets
/// their headers and their element storage at ascending addresses, each
/// element's storage in its header's block, which is what a rebuild would
/// produce, so rebuilding gains nothing.
///
/// # Safety
///
/// `vec` is a live vec whose 8-byte elements are null or live `Vec` handles.
unsafe fn elements_in_reading_order(vec: &GosVec) -> bool {
    // Elements a rebuild already gave one block each stay as they are.
    let rebuilt = (0..vec.len.max(0) as usize).all(|i| {
        // SAFETY: `i` is below the vec's length, so its 8-byte slot is in bounds.
        let child = unsafe { slot_read_word(vec.ptr.add(i * 8)) }.cast::<GosVec>();
        // SAFETY: a non-null element of this nested vec is a live `Vec`.
        child.is_null() || unsafe { vec_has_tail(&*child) && !vec_is_split(&*child) }
    });
    if rebuilt {
        return true;
    }
    let mut last_header = 0usize;
    let mut last_buffer = 0usize;
    for i in 0..vec.len.max(0) as usize {
        // SAFETY: `i` is below the vec's length, so its 8-byte slot is in bounds.
        let child = unsafe { slot_read_word(vec.ptr.add(i * 8)) }.cast::<GosVec>();
        if child.is_null() {
            continue;
        }
        // SAFETY: a non-null element of this nested vec is a live `Vec`.
        let buffer = unsafe { (*child).ptr.as_const_ptr() } as usize;
        let header = child as usize;
        // SAFETY: as above.
        let apart = unsafe { vec_is_split(&*child) };
        if apart || header <= last_header || (buffer != 0 && buffer <= last_buffer) {
            return false;
        }
        last_header = header;
        last_buffer = last_buffer.max(buffer);
    }
    true
}

/// Rebuilds every nested-vector element of `v` small enough to share a block
/// with its header (see `tail_block_fits`) in index order, in place.
///
/// A `Vec<Vec<T>>` grown element by element has its element storage scattered
/// across the heap in the order the pushes happened to allocate, and a walk of
/// it pays that order in cache misses. Rebuilding each element hands the
/// allocator the elements in the order a reader visits them, each header and
/// its exact-size buffer in one block, so reaching an element's data costs one
/// miss rather than two, at a peak cost of one element rather than a second
/// copy of the whole structure.
///
/// Each element is replaced by a copy of itself and the original is released,
/// which is what a whole-container copy does to each element - so the value is
/// the one the program already had, and any other name for an element keeps
/// the element it named. A vector whose elements are not nested vectors is
/// left alone: their storage is the one contiguous buffer it already is.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_compact_elems(v: *mut GosVec) {
    // SAFETY: `v` is this shim's vector, null or live, which it writes.
    unsafe { crate::c_abi::vec::vec_unshare(v) };
    if v.is_null() {
        return;
    }
    // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
    let vec = unsafe { &mut *v };
    if vec_is_region(vec)
        || vec.elem_kind != vec_elem_kind::VEC
        || vec.elem_bytes != 8
        || vec.ptr.is_null()
    {
        return;
    }
    // SAFETY: `vec` is the live nested vec checked above.
    if unsafe { elements_in_reading_order(vec) } {
        return;
    }
    let mut placement = TailPlacement::new();
    for i in 0..vec.len.max(0) as usize {
        // Exposed-integer slot (flat-slot ABI); recover provenance.
        // SAFETY: `i` is below the vec's length.
        let slot = unsafe { vec.ptr.add(i * 8) };
        // SAFETY: `slot` is that element's word.
        let child = unsafe { slot_read_word(slot) }.cast::<GosVec>();
        if child.is_null() {
            continue;
        }
        // SAFETY: a non-null element of this nested vec is a live `Vec`.
        let bytes = unsafe {
            checked_buffer_bytes((*child).len.max(0) as usize, (*child).elem_bytes as usize)
        };
        if !tail_block_fits(bytes) {
            continue;
        }
        // SAFETY: a non-null element of this nested vec is a live `Vec`.
        let fresh = unsafe { vec_clone_tail(child, &mut placement) };
        if fresh.is_null() {
            continue;
        }
        // SAFETY: `slot` is the element's word.
        unsafe { slot_write_word(slot, fresh.cast::<u8>()) };
        // SAFETY: `child` is the element the vec owned alone, now replaced by its compact copy.
        unsafe { crate::c_abi::map::gos_rt_vec_free(child) };
    }
}

/// Tags `v` as holding guarded aggregate elements and records the
/// per-type meta used to retain/release their copy-blob children.
/// Emitted by the MIR lowering right after constructing a vec whose
/// element type carries a guarded meta. No-op for null / region vecs
/// (region storage is freed wholesale and never walked).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_set_elem_meta(v: *mut GosVec, meta: *const i64) {
    if v.is_null() || meta.is_null() {
        return;
    }
    // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
    let vec = unsafe { &mut *v };
    if vec_is_region(vec) {
        return;
    }
    vec.elem_kind = vec_elem_kind::AGGR_GUARDED;
    vec_move_to_buffer(vec);
    vec.side.set_layout(meta);
}

/// Tags `v` as an [`vec_elem_kind::AGGR_OWNED`] vec carrying inline
/// aggregate elements whose RC child pointers (strings, nested vecs,
/// user enum/struct heap nodes) the vec owns, recording where they sit
/// inside each element slot. Emitted by the MIR lowering right after
/// constructing such a vec. The `meta` blob is a static, codegen-owned
/// `i64` array: `[count, (gate, disc_word, word, kind) * count]`, with
/// `kind` a [`vec_elem_kind`] slot-child tag (`STRING` / `VEC` /
/// `RC_NODE`). No-op for null / region vecs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_set_slot_children(v: *mut GosVec, meta: *const i64) {
    if v.is_null() || meta.is_null() {
        return;
    }
    // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
    let vec = unsafe { &mut *v };
    if vec_is_region(vec) {
        record_region_slot_layout(vec, meta);
    } else {
        // SAFETY: `vec` is live; `meta` is a static layout blob (contract).
        unsafe { vec_own_slot_layout(vec, meta) };
    }
}

/// Records where the heap children of a region vec's elements live, so each
/// element stored into it takes the shares its region gives back at pop
/// ([`vec_hold_slot_children`]). The vec keeps its element kind: its region
/// frees it without a walk, so no path releases an element's children one by
/// one.
fn record_region_slot_layout(vec: &GosVec, layout: *const i64) {
    vec.side.set_layout(layout);
}

/// Takes the shares the element at `slot` of the region vec `v` needs of the
/// heap children it holds, given back when the vec's region pops. A table
/// child (map, set, deque, heap, JSON) takes a table of its own, as an owned
/// vec's copy does.
///
/// # Safety
/// `v` must be a live region vec and `slot` one of its elements.
pub(crate) unsafe fn vec_hold_slot_children(v: *const GosVec, slot: *mut u8) {
    // SAFETY: as this function's contract states.
    unsafe { hold_slot_children(v, slot, SlotVecs::Held) };
}

/// What an element of a region vec takes of a nested vector it holds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SlotVecs {
    /// A share of the vector stored into the element.
    Held,
    /// A copy of its own, for an element copied from another one.
    Copied,
}

/// [`vec_hold_slot_children`], with nested vectors held or copied as `vecs`
/// says.
///
/// # Safety
/// `v` must be a live region vec and `slot` one of its elements.
unsafe fn hold_slot_children(v: *const GosVec, slot: *mut u8, vecs: SlotVecs) {
    use crate::c_abi::rc::{HeldChild, region_hold};
    unsafe fn free_map(m: *mut u8) {
        // SAFETY: `m` is the table a region vec's element took as its own.
        unsafe { kind_ops::free(Kind::Map, m.cast()) };
    }
    unsafe fn free_set(m: *mut u8) {
        // SAFETY: `m` is the table a region vec's element took as its own.
        unsafe { kind_ops::free(Kind::Set, m.cast()) };
    }
    unsafe fn free_deque(m: *mut u8) {
        // SAFETY: `m` is the table a region vec's element took as its own.
        unsafe { kind_ops::free(Kind::Deque, m.cast()) };
    }
    unsafe fn free_json(m: *mut u8) {
        // SAFETY: `m` is the table a region vec's element took as its own.
        unsafe { kind_ops::free(Kind::Json, m.cast()) };
    }
    unsafe fn free_heap(m: *mut u8) {
        // SAFETY: `m` is the vector a region vec's element took as its own.
        unsafe { crate::c_abi::map::gos_rt_vec_free(m.cast()) };
    }
    unsafe fn drop_iter(it: *mut u8) {
        // SAFETY: `it` is the iterator whose share a region vec's element took.
        unsafe { crate::c_abi::rc::lazy_children::drop_share(it.cast(), false) };
    }
    unsafe fn drop_iter_pair(it: *mut u8) {
        // SAFETY: `it` is the iterator whose share a region vec's element took.
        unsafe { crate::c_abi::rc::lazy_children::drop_share(it.cast(), true) };
    }
    // SAFETY: this `unsafe fn`'s caller passes `v` a live `Vec`.
    let Some(children) = vec_slot_children(unsafe { &*v }) else {
        return;
    };
    let holder = v.cast::<u8>();
    // A copy for a vec an outer region holds goes to the heap, freed at that
    // region's pop, rather than to the innermost region, which pops first.
    let outer = !crate::c_abi::rc::region_holder_is_innermost(holder);
    let copy_of = |copy: &dyn Fn() -> *mut u8| {
        if outer {
            crate::c_abi::rc::outside_regions(copy)
        } else {
            copy()
        }
    };
    let own = |word: *mut u8, copy: *mut u8, free: unsafe fn(*mut u8)| {
        // SAFETY: `word` is the element's child word.
        unsafe { slot_write_word(word, copy) };
        if !copy.is_null() && !crate::c_abi::rc::in_region_arena(copy) {
            crate::c_abi::rc::region_give_back_with(holder, copy, free);
        }
    };
    // SAFETY: `slot` is an element of `v`, laid out as its slot children describe, each child
    // a live value of the kind recorded.
    unsafe {
        visit_slot_child_words(slot, children, |word, child, kind| match kind {
            vec_elem_kind::STRING => region_hold(holder, child, HeldChild::Str),
            vec_elem_kind::VEC if vecs == SlotVecs::Copied => own(
                word,
                copy_of(&|| crate::c_abi::gos_rt_vec_clone(child.cast()).cast()),
                free_heap,
            ),
            vec_elem_kind::VEC => region_hold(holder, child, HeldChild::Vec),
            vec_elem_kind::RC_NODE => region_hold(holder, child, HeldChild::Node),
            vec_elem_kind::WEAK => region_hold(holder, child, HeldChild::Weak),
            vec_elem_kind::MAP => own(
                word,
                copy_of(&|| kind_ops::clone(Kind::Map, child.cast())),
                free_map,
            ),
            vec_elem_kind::SET => own(
                word,
                copy_of(&|| kind_ops::clone(Kind::Set, child.cast())),
                free_set,
            ),
            vec_elem_kind::DEQUE => own(
                word,
                copy_of(&|| kind_ops::clone(Kind::Deque, child.cast())),
                free_deque,
            ),
            vec_elem_kind::JSON => own(
                word,
                copy_of(&|| kind_ops::clone(Kind::Json, child.cast())),
                free_json,
            ),
            vec_elem_kind::HEAP => own(
                word,
                copy_of(&|| crate::c_abi::gos_rt_vec_clone(child.cast()).cast()),
                free_heap,
            ),
            vec_elem_kind::ITER => {
                crate::c_abi::rc::lazy_children::retain(child.cast(), false);
                if !crate::c_abi::rc::in_region_arena(child) {
                    crate::c_abi::rc::region_give_back_with(holder, child, drop_iter);
                }
            }
            vec_elem_kind::ITER_PAIR => {
                crate::c_abi::rc::lazy_children::retain(child.cast(), true);
                if !crate::c_abi::rc::in_region_arena(child) {
                    crate::c_abi::rc::region_give_back_with(holder, child, drop_iter_pair);
                }
            }
            _ => {}
        });
    }
}

/// Takes the vec's own share of every heap child its present elements hold,
/// per the layout its element tag records. For a vec whose elements were
/// copied in from storage that keeps its own shares, such as an array a vec
/// is built from; a tag alone takes no shares. No-op for null / region vecs
/// and for elements without counted children.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_share_elements(v: *mut GosVec) {
    if v.is_null() {
        return;
    }
    // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
    let vec = unsafe { &*v };
    if vec_is_region(vec) || vec.ptr.is_null() {
        return;
    }
    let stride = vec.elem_bytes as usize;
    if stride == 0 {
        return;
    }
    if stride == 8
        && matches!(
            vec.elem_kind,
            vec_elem_kind::STRING
                | vec_elem_kind::VEC
                | vec_elem_kind::RC_ENUM
                | vec_elem_kind::WEAK
                | vec_elem_kind::MAP
                | vec_elem_kind::JSON
        )
    {
        // SAFETY: `v` is live and holds raw copies of its one-word elements.
        unsafe { take_word_element_shares(v, vec.elem_kind, vec.len.max(0) as usize) };
        return;
    }
    let base = vec.ptr.as_ptr();
    for i in 0..vec.len.max(0) as usize {
        // SAFETY: element `i` lies inside the vector's buffer of `len` elements.
        let slot = unsafe { base.add(i * stride) };
        match vec.elem_kind {
            // SAFETY: the slot is laid out as the recorded children describe.
            vec_elem_kind::AGGR_OWNED => unsafe { vec_retain_slot_children(v, slot) },
            vec_elem_kind::AGGR_GUARDED => {
                // SAFETY: the guarded meta was recorded for this element type.
                unsafe {
                    crate::c_abi::rc::gos_rt_aggr_retain_children(slot, vec_elem_meta(v));
                }
            }
            _ => return,
        }
    }
}

/// Declares that `v`'s elements own the counted words `children` names, so
/// each push takes a share of them and the vec's free gives those back. No-op
/// for a null or region vec, or when no word is counted.
///
/// # Safety
///
/// `v` is null or a live `Vec`.
pub(crate) unsafe fn vec_own_slot_children(v: *mut GosVec, children: &[VecSlotChild]) {
    if children.is_empty() {
        return;
    }
    // SAFETY: the caller's contract; an interned blob lives for the process.
    unsafe { vec_own_slot_layout(v, intern_slot_layout(children)) };
}

/// [`vec_own_slot_children`] for the children the static blob `layout`
/// names.
///
/// # Safety
///
/// `v` is null or a live `Vec`; `layout` is null or a static slot layout
/// blob.
pub(crate) unsafe fn vec_own_slot_layout(v: *mut GosVec, layout: *const i64) {
    if v.is_null() || layout.is_null() {
        return;
    }
    // SAFETY: callers hand a live header they hold alone.
    let vec = unsafe { &mut *v };
    if vec_is_region(vec) {
        return;
    }
    vec.elem_kind = vec_elem_kind::AGGR_OWNED;
    vec_move_to_buffer(vec);
    vec.side.set_layout_mut(layout);
}

/// Release the guarded children of every element of an
/// `AGGR_GUARDED` vec. Called by `gos_rt_vec_free` before the buffer
/// is reclaimed.
pub(crate) unsafe fn vec_release_guarded_elements(v: &GosVec) {
    // SAFETY: `v` is a live `Vec` (a reference).
    let meta = unsafe { vec_elem_meta(v) };
    if meta.is_null() || v.ptr.is_null() {
        return;
    }
    let stride = v.elem_bytes as usize;
    if stride == 0 {
        return;
    }
    for i in 0..v.len.max(0) as usize {
        // SAFETY: `i` is below the vec's length, and each element is laid out as `meta`
        // describes.
        unsafe {
            crate::c_abi::rc::gos_rt_aggr_release_children(v.ptr.add(i * stride), meta);
        }
    }
}

/// A header lending the `len` bytes at `data` to compiled code as a
/// `Vec<u8>` for the length of one call. The header owns neither the bytes
/// nor a share of them: it is marked as region storage, so `gos_rt_vec_free`
/// and the counting paths leave it and its bytes alone, and the lender frees
/// the header alone with [`end_bytes_view`].
#[must_use]
pub fn begin_bytes_view(data: *mut u8, len: usize) -> *mut GosVec {
    let len = i64::try_from(len).unwrap_or(i64::MAX);
    Box::into_raw(Box::new(GosVec {
        len,
        cap: len,
        elem_bytes: 1,
        elem_kind: vec_elem_kind::PRIMITIVE,
        region_flag: std::sync::atomic::AtomicU8::new(VEC_REGION_FLAG),
        rc: std::sync::atomic::AtomicU16::new(1),
        ptr: SyncRawPtr::new(data),
        side: crate::c_abi::vec::SideWord::none(),
    }))
}

/// Frees a header [`begin_bytes_view`] made, leaving the bytes it lent.
///
/// # Safety
///
/// `view` is a header `begin_bytes_view` answered, not freed before and not
/// used after.
pub unsafe fn end_bytes_view(view: *mut GosVec) {
    // SAFETY: `view` is the box `begin_bytes_view` leaked (this fn's contract).
    drop(unsafe { Box::from_raw(view) });
}

/// True when this GosVec was allocated inside an arena region.
#[inline]
pub fn vec_is_region(v: &GosVec) -> bool {
    vec_flags(v) & VEC_REGION_FLAG != 0
}

/// A live vec's elements for as long as the view is held.
///
/// Building one is the single audited step a shim takes from its handle
/// argument; every element read after it is bounds-checked safe code, so the
/// shim's `unsafe` is that one conversion.
#[derive(Clone, Copy)]
pub(crate) struct VecView<'a> {
    header: &'a GosVec,
}

impl<'a> VecView<'a> {
    /// The view of the vec `v` names, or `None` for null.
    ///
    /// # Safety
    /// `v` is null or a live `GosVec` whose buffer holds `len` initialized
    /// elements of `elem_bytes` each, which nothing writes for `'a` - what the
    /// C-ABI contract promises of a `Vec` argument.
    pub(crate) unsafe fn of(v: *const GosVec) -> Option<Self> {
        // SAFETY: this `unsafe fn`'s caller passes `v` null or live for `'a`.
        unsafe { v.as_ref() }.map(|header| Self { header })
    }

    /// The header the view reads.
    pub(crate) fn header(self) -> &'a GosVec {
        self.header
    }

    /// Number of elements.
    pub(crate) fn len(self) -> usize {
        usize::try_from(self.header.len).unwrap_or(0)
    }

    /// Bytes each element occupies.
    pub(crate) fn width(self) -> usize {
        self.header.elem_bytes as usize
    }

    /// Every element's bytes, back to back at the element width.
    pub(crate) fn buffer(self) -> &'a [u8] {
        let bytes = self.len() * self.width();
        if bytes == 0 {
            return &[];
        }
        // SAFETY: the constructor's contract makes the buffer hold `len` initialized elements of
        // `width` bytes, unchanged for `'a`, and a non-empty buffer is a live allocation.
        unsafe { std::slice::from_raw_parts(self.header.ptr.as_const_ptr(), bytes) }
    }

    /// The bytes of element `i`.
    ///
    /// # Panics
    /// When `i` is not below the length.
    pub(crate) fn elem(self, i: usize) -> &'a [u8] {
        assert!(
            i < self.len(),
            "vec view index {i} out of bounds for length {}",
            self.len()
        );
        let width = self.width();
        &self.buffer()[i * width..(i + 1) * width]
    }

    /// Element `i` as the word its slot holds: a narrower element extends by
    /// the vec's signedness, a wider one answers its first word, as
    /// [`vec_elem_load_i64`] reads it.
    pub(crate) fn word(self, i: usize) -> i64 {
        slot_word(self.elem(i), self.header.elem_kind)
    }

    /// Every element as the word its slot holds.
    pub(crate) fn words(self) -> impl Iterator<Item = i64> + Clone + 'a {
        let width = self.width();
        let kind = self.header.elem_kind;
        let zero_width = if width == 0 { self.len() } else { 0 };
        self.buffer()
            .chunks_exact(width.max(1))
            .map(move |elem| slot_word(elem, kind))
            .chain(std::iter::repeat_n(0, zero_width))
    }

    /// Element `i` as the address its slot word holds (a string body, a
    /// nested vec, a handle), with the provenance compiled code exposed
    /// when it stored it; null for an empty slot.
    pub(crate) fn pointer_at<T>(self, i: usize) -> *const T {
        std::ptr::with_exposed_provenance(self.word(i) as usize)
    }
}

/// The word an element's bytes hold in a vec of element kind `kind`: a
/// narrow `f32` widens to its `f64`, a narrower integer sign-extends when the
/// kind is [`vec_elem_kind::SIGNED`] and zero-extends otherwise, and a wider
/// element answers its first word. Each width is a fixed-size load.
fn slot_word(elem: &[u8], kind: u8) -> i64 {
    if let Some(word) = elem.first_chunk::<8>() {
        return i64::from_ne_bytes(*word);
    }
    if kind == vec_elem_kind::F32
        && let &[a, b, c, d] = elem
    {
        return f32_bits_to_word(u32::from_ne_bytes([a, b, c, d]));
    }
    match (elem, kind == vec_elem_kind::SIGNED) {
        (&[b], true) => i64::from(i8::from_ne_bytes([b])),
        (&[a, b], true) => i64::from(i16::from_ne_bytes([a, b])),
        (&[a, b, c, d], true) => i64::from(i32::from_ne_bytes([a, b, c, d])),
        (&[b], false) => i64::from(b),
        (&[a, b], false) => i64::from(u16::from_ne_bytes([a, b])),
        (&[a, b, c, d], false) => i64::from(u32::from_ne_bytes([a, b, c, d])),
        _ => {
            let mut word = [0u8; 8];
            word[..elem.len()].copy_from_slice(elem);
            i64::from_ne_bytes(word)
        }
    }
}

/// A live `Vec<String>`'s elements as text, for as long as the view is held.
#[derive(Clone, Copy)]
pub(crate) struct StrVecView<'a> {
    elems: VecView<'a>,
}

impl<'a> StrVecView<'a> {
    /// The text view of the `Vec<String>` `v` names, or `None` for null.
    ///
    /// # Safety
    /// As [`VecView::of`], and each element is null or a string body live for
    /// `'a` - what the C-ABI contract promises of a `Vec<String>` argument.
    pub(crate) unsafe fn of(v: *const GosVec) -> Option<Self> {
        // SAFETY: this `unsafe fn`'s caller passes `v` null or a live `Vec` for `'a`.
        unsafe { VecView::of(v) }.map(|elems| Self { elems })
    }

    /// Number of elements.
    pub(crate) fn len(self) -> usize {
        self.elems.len()
    }

    /// The bytes of element `i`; empty for an empty slot.
    pub(crate) fn bytes(self, i: usize) -> &'a [u8] {
        let body = self.elems.pointer_at::<std::ffi::c_char>(i);
        // SAFETY: the constructor's contract makes each element null or a string body live for
        // `'a`, and `gos_str_arg_bytes` answers empty for null.
        unsafe { crate::c_abi::gos_str_arg_bytes(body) }
    }

    /// The bytes of every element, empty for an empty slot.
    pub(crate) fn iter(self) -> impl Iterator<Item = &'a [u8]> + 'a {
        self.elems.words().map(|word| {
            let body = std::ptr::with_exposed_provenance::<std::ffi::c_char>(word as usize);
            // SAFETY: as for [`StrVecView::bytes`].
            unsafe { crate::c_abi::gos_str_arg_bytes(body) }
        })
    }

    /// Element `i` as owned text, replacing any ill-formed UTF-8.
    pub(crate) fn text(self, i: usize) -> String {
        String::from_utf8_lossy(self.bytes(i)).into_owned()
    }

    /// Whether element `i` is an empty slot rather than a string.
    pub(crate) fn is_null(self, i: usize) -> bool {
        self.elems.pointer_at::<std::ffi::c_char>(i).is_null()
    }

    /// Every element as owned text, an empty slot as the empty string.
    pub(crate) fn texts(self) -> impl Iterator<Item = String> + 'a {
        (0..self.len()).map(move |i| self.text(i))
    }
}

/// Reads element `idx` of `v` as an i64, honoring the header's
/// `elem_bytes`: a narrow element extends by the vec's signedness (see
/// [`vec_elem_kind::SIGNED`]), a word element reads the full 8 bytes.
/// `idx` must already be bounds-checked by the caller. 16-byte elements are
/// regex-internal and never reach the scalar helpers; reading their first
/// word is a safe fallback.
pub(crate) unsafe fn vec_elem_load_i64(v: &GosVec, idx: i64) -> i64 {
    // SAFETY: this `unsafe fn`'s caller passes `idx` below the vec's length.
    let p = unsafe { v.ptr.add((idx as usize) * (v.elem_bytes as usize)) };
    if vec_packs_f32(v) {
        // SAFETY: `p` addresses one 4-byte element.
        return f32_bits_to_word(unsafe { p.cast::<u32>().read_unaligned() });
    }
    let signed = v.elem_kind == vec_elem_kind::SIGNED;
    match (v.elem_bytes, signed) {
        // SAFETY: `p` addresses one 1-byte element.
        (1, true) => i64::from(unsafe { p.cast::<i8>().read() }),
        // SAFETY: `p` addresses one 2-byte element.
        (2, true) => i64::from(unsafe { p.cast::<i16>().read_unaligned() }),
        // SAFETY: `p` addresses one 4-byte element.
        (4, true) => i64::from(unsafe { p.cast::<i32>().read_unaligned() }),
        // SAFETY: `p` addresses one 1-byte element.
        (1, false) => i64::from(unsafe { p.read() }),
        // SAFETY: `p` addresses one 2-byte element.
        (2, false) => i64::from(unsafe { p.cast::<u16>().read_unaligned() }),
        // SAFETY: `p` addresses one 4-byte element.
        (4, false) => i64::from(unsafe { p.cast::<u32>().read_unaligned() }),
        _ => {
            debug_assert!(
                v.elem_bytes >= 8,
                "vec_elem_load_i64: unexpected elem_bytes {}",
                v.elem_bytes
            );
            // SAFETY: `p` addresses one element of at least 8 bytes.
            unsafe { p.cast::<i64>().read_unaligned() }
        }
    }
}

/// `true` when the element is a struct or tuple held inline in the storage,
/// so its slot address is the value and its slots may embed owned children.
/// A one-field struct occupies a single slot and is still one of these, which
/// is why the width alone does not answer the question.
pub(crate) fn vec_elem_is_inline_aggregate(v: &GosVec) -> bool {
    v.elem_bytes > 8
        || matches!(
            v.elem_kind,
            vec_elem_kind::AGGR_OWNED | vec_elem_kind::AGGR_GUARDED | vec_elem_kind::AGGR_FLAT
        )
}

/// The kind of a vector whose elements are plain aggregates `elem_bytes` wide.
/// One no wider than a word needs its kind to say so; a wider one is inline by
/// its width.
pub(crate) const fn flat_aggregate_kind(elem_bytes: u32) -> u8 {
    if elem_bytes <= 8 {
        vec_elem_kind::AGGR_FLAT
    } else {
        vec_elem_kind::PRIMITIVE
    }
}

/// The payload word for an element handed back as an owned value.
///
/// A word-wide element is the value itself. A wider one is a flat slot block
/// the caller addresses in place, so its words move into a counted blob: the
/// value has to stay readable across the next mutation of the storage it came
/// from, and the carrier holding it gives back the children those words own.
pub(crate) unsafe fn vec_elem_owned_payload_word(v: &GosVec, idx: i64) -> i64 {
    // SAFETY: this `unsafe fn`'s caller passes `idx` below the vec's length.
    unsafe { vec_elem_payload_blob(v, idx, false) }
}

/// The payload word for an element handed to the program while the vec keeps
/// its own.
///
/// An inline aggregate is copied into a counted blob as for an owned read.
/// Both holders are then live, so each of the copy's children gains a share.
pub(crate) unsafe fn vec_elem_shared_payload_word(v: &GosVec, idx: i64) -> i64 {
    // SAFETY: this `unsafe fn`'s caller passes `idx` below the vec's length.
    unsafe { vec_elem_payload_blob(v, idx, true) }
}

/// Copies element `idx` into the counted blob an `Option` carrier answers,
/// laid out by what the element's words own: the vec's guarded meta, its slot
/// children, or nothing for an element of scalars.
unsafe fn vec_elem_payload_blob(v: &GosVec, idx: i64, shared: bool) -> i64 {
    let stride = v.elem_bytes as usize;
    if stride == 0 || v.ptr.is_null() || !vec_elem_is_inline_aggregate(v) || vec_elem_is_handle(v) {
        // SAFETY: this `unsafe fn`'s caller passes `idx` below the vec's length.
        return unsafe { vec_elem_load_i64(v, idx) };
    }
    // SAFETY: `v` is a live `Vec` (a reference).
    let guarded = unsafe { vec_elem_meta(std::ptr::from_ref(v)) };
    let meta = match v.elem_kind {
        vec_elem_kind::AGGR_GUARDED if !guarded.is_null() => guarded,
        vec_elem_kind::AGGR_OWNED => vec_slot_children(v)
            .map_or(crate::c_abi::rc::LEAF_BLOB_META.as_ptr(), |children| {
                slot_children_blob_meta(children).as_ptr()
            }),
        _ => crate::c_abi::rc::LEAF_BLOB_META.as_ptr(),
    };
    // SAFETY: this `unsafe fn`'s caller passes `idx` below the vec's length.
    let src = unsafe { v.ptr.add((idx as usize) * stride) };
    let (copy, counted) =
        // SAFETY: `src` is one `stride`-byte element, laid out as `meta` describes.
        unsafe { crate::c_abi::rc::counted_element_copy(stride as u64, meta, src) };
    if copy.is_null() {
        return 0;
    }
    if shared && counted {
        match v.elem_kind {
            // SAFETY: `copy` is laid out as `guarded` describes.
            vec_elem_kind::AGGR_GUARDED if !guarded.is_null() => unsafe {
                crate::c_abi::rc::gos_rt_aggr_retain_children(copy, guarded);
            },
            // SAFETY: `copy` is laid out as `v`'s slot children describe.
            vec_elem_kind::AGGR_OWNED => unsafe {
                vec_retain_slot_children(std::ptr::from_ref(v), copy);
            },
            _ => {}
        }
    }
    copy as i64
}

/// A slot-children list with the counted-blob meta that names it.
type InternedSlotChildren = (Box<[VecSlotChild]>, &'static [i64]);

/// The counted-blob meta naming `children`. It is interned for the life of
/// the process because a copy taken out of a vec can outlive that vec.
fn slot_children_blob_meta(children: &[VecSlotChild]) -> &'static [i64] {
    thread_local! {
        static SEEN: std::cell::RefCell<Vec<InternedSlotChildren>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }
    static INTERNED: parking_lot::Mutex<Vec<InternedSlotChildren>> =
        parking_lot::Mutex::new(Vec::new());
    let find = |table: &[InternedSlotChildren]| {
        table
            .iter()
            .find(|(layout, _)| **layout == *children)
            .map(|(_, meta)| *meta)
    };
    if let Some(meta) = SEEN.with(|seen| find(&seen.borrow())) {
        return meta;
    }
    let meta = {
        let mut interned = INTERNED.lock();
        if let Some(meta) = find(&interned) {
            meta
        } else {
            let mut blob = Vec::with_capacity(2 + children.len() * 4);
            blob.push(gossamer_abi::rc::RC_KIND_SLOT_CHILDREN);
            blob.push(i64::try_from(children.len()).unwrap_or(i64::MAX));
            for child in children {
                blob.extend([
                    child.gate,
                    i64::try_from(child.disc_word()).unwrap_or(i64::MAX),
                    i64::try_from(child.word()).unwrap_or(i64::MAX),
                    i64::from(child.kind()),
                ]);
            }
            let meta: &'static [i64] = Box::leak(blob.into_boxed_slice());
            interned.push((children.into(), meta));
            meta
        }
    };
    SEEN.with(|seen| seen.borrow_mut().push((children.into(), meta)));
    meta
}

/// Writes `value` to element `idx` of `v`, truncating to the
/// header's `elem_bytes`. Same preconditions as
/// [`vec_elem_load_i64`].
/// Stores the one-word element `value` at `idx`, which must be in
/// `[0, v.len)`, with the vector's ownership of what its slots hold: the
/// outgoing handle or slot children are given back and, for a vector whose
/// slots own children (`AGGR_OWNED`), the incoming slot takes its own, as a
/// push does.
pub(crate) unsafe fn vec_store_owned_word(v: &GosVec, idx: i64, value: i64) {
    let owns_slot_children =
        v.elem_kind == vec_elem_kind::AGGR_OWNED && v.elem_bytes == 8 && !v.ptr.is_null();
    if owns_slot_children {
        // SAFETY: the caller passes `idx` in `[0, len)`, so the slot lies inside the buffer.
        let slot = unsafe { v.ptr.as_ptr().add(idx as usize * 8) };
        // SAFETY: `slot` addresses one 8-byte element.
        let held = unsafe { slot.cast::<i64>().read_unaligned() };
        if held == value {
            return;
        }
        // SAFETY: `slot` is an element of `v`, laid out as its slot children describe.
        unsafe { vec_release_slot_children(v, slot) };
        // SAFETY: as above.
        unsafe { slot.cast::<i64>().write_unaligned(value) };
        // SAFETY: as above; the stored word's children now take the vector's own share.
        unsafe { vec_retain_slot_children(v, slot) };
        return;
    }
    // SAFETY: the caller passes `idx` in `[0, len)`.
    unsafe { vec_release_owned_elem(v, idx) };
    // SAFETY: the caller passes `idx` in `[0, len)`.
    unsafe { vec_elem_store_i64(v, idx, value) };
}

/// Releases the element at `idx` before a store replaces it.
///
/// The stored handle always comes with an added reference, so `xs[0] = xs[0]`
/// releases one too.
pub(crate) unsafe fn vec_release_owned_elem(v: &GosVec, idx: i64) {
    if v.elem_bytes != 8 || v.ptr.is_null() || idx < 0 || idx >= v.len {
        return;
    }
    // SAFETY: `idx` is below the vec's length (checked above).
    let p = unsafe { v.ptr.add((idx as usize) * 8) };
    // SAFETY: `p` addresses one 8-byte element.
    let raw = unsafe { slot_read_word(p) }.expose_provenance();
    if raw == 0 {
        return;
    }
    let old: *mut u8 = std::ptr::with_exposed_provenance_mut(raw);
    match v.elem_kind {
        // SAFETY: a non-null element of a `STRING` vec is a string share the vec holds.
        vec_elem_kind::STRING => unsafe {
            crate::c_abi::string::gos_rt_str_free_typed(old.cast());
        },
        // SAFETY: a non-null element of a `VEC` vec is a `Vec` the vec owns.
        vec_elem_kind::VEC => unsafe { crate::c_abi::map::gos_rt_vec_free(old.cast()) },
        // SAFETY: a non-null element of a `MAP` vec is a `Map` the vec owns.
        vec_elem_kind::MAP => unsafe { kind_ops::free(Kind::Map, old.cast()) },
        // SAFETY: a non-null element of a `SET` vec is a `Set` the vec owns.
        vec_elem_kind::SET => unsafe { kind_ops::free(Kind::Set, old.cast()) },
        // SAFETY: a non-null element of an `RC_ENUM` or `ERROR` vec is a node share the vec
        // holds.
        vec_elem_kind::RC_ENUM | vec_elem_kind::ERROR => unsafe {
            crate::c_abi::rc::gos_rt_rc_release(old);
        },
        // SAFETY: a non-null element of a `WEAK` vec is a weak share the vec holds.
        vec_elem_kind::WEAK => unsafe { crate::c_abi::rc::gos_rt_rc_weak_release(old) },
        // SAFETY: a non-null element of a `JSON` vec is a handle the vec owns.
        vec_elem_kind::JSON => unsafe { kind_ops::free(Kind::Json, old.cast()) },
        _ => {}
    }
}

pub(crate) unsafe fn vec_elem_store_i64(v: &GosVec, idx: i64, value: i64) {
    // SAFETY: this `unsafe fn`'s caller passes `idx` below the vec's length.
    let p = unsafe { v.ptr.add((idx as usize) * (v.elem_bytes as usize)) };
    if vec_packs_f32(v) {
        // SAFETY: `p` addresses one 4-byte element.
        unsafe { p.cast::<u32>().write_unaligned(word_to_f32_bits(value)) };
        return;
    }
    match v.elem_bytes {
        // SAFETY: `p` addresses one 1-byte element.
        1 => unsafe { p.write(value as u8) },
        // SAFETY: `p` addresses one 2-byte element.
        2 => unsafe { p.cast::<u16>().write_unaligned(value as u16) },
        // SAFETY: `p` addresses one 4-byte element.
        4 => unsafe { p.cast::<u32>().write_unaligned(value as u32) },
        _ => {
            debug_assert!(
                v.elem_bytes >= 8,
                "vec_elem_store_i64: unexpected elem_bytes {}",
                v.elem_bytes
            );
            // SAFETY: `p` addresses one element of at least 8 bytes.
            unsafe { p.cast::<i64>().write_unaligned(value) };
        }
    }
}

/// Reads the child word a slot holds.
///
/// A slot is eight bytes wide on every target and holds its word
/// little-endian, while a pointer is the target's own width: read the eight
/// bytes, then narrow. Reading through `usize` instead would move four bytes
/// on a 32-bit target and leave the rest of the word unread.
///
/// # Safety
/// `slot` addresses eight readable bytes.
#[inline]
pub(crate) unsafe fn slot_read_word(slot: *const u8) -> *mut u8 {
    // SAFETY: this `unsafe fn`'s caller passes `slot` addressing one 8-byte word.
    let raw = unsafe { slot.cast::<u64>().read_unaligned() };
    std::ptr::with_exposed_provenance_mut(usize::try_from(raw).unwrap_or_default())
}

/// Writes `child` into a slot as the eight-byte word [`slot_read_word`]
/// reads back, zero-extended where a pointer is narrower than the slot.
///
/// # Safety
/// `slot` addresses eight writable bytes.
#[inline]
pub(crate) unsafe fn slot_write_word(slot: *mut u8, child: *mut u8) {
    let raw = child.expose_provenance() as u64;
    // SAFETY: this `unsafe fn`'s caller passes `slot` addressing one writable 8-byte word.
    unsafe { slot.cast::<u64>().write_unaligned(raw) };
}

/// The atomic refcount field. Interior-mutable, so a shared `&GosVec` can
/// update it without any pointer reinterpretation.
#[inline]
pub fn vec_rc_atomic(v: &GosVec) -> &std::sync::atomic::AtomicU16 {
    &v.rc
}

/// Takes one share off `v`'s count and answers the count it had, or `None`
/// when the count is at its ceiling: a header more holders retained than the
/// count can hold, or one pinned, is never reclaimed, since the count no
/// longer says how many remain. Answers 0, leaving the count at 0, for a
/// header released once too often. A header marked shared between threads
/// is counted down with a `Release` read-modify-write, as an `Arc` drop is;
/// any other only its own thread counts, with plain loads and stores.
pub fn vec_release_count(v: &GosVec) -> Option<u16> {
    let atomic = vec_rc_atomic(v);
    let current = atomic.load(std::sync::atomic::Ordering::Relaxed);
    let count = current & VEC_RC_COUNT;
    if count == VEC_RC_COUNT {
        return None;
    }
    if count == 0 {
        return Some(0);
    }
    if current & VEC_RC_THREADS == 0 {
        atomic.store(current - 1, std::sync::atomic::Ordering::Relaxed);
        return Some(count);
    }
    match atomic.fetch_update(
        std::sync::atomic::Ordering::Release,
        std::sync::atomic::Ordering::Relaxed,
        |word| {
            let count = word & VEC_RC_COUNT;
            (count != VEC_RC_COUNT && count != 0).then(|| word - 1)
        },
    ) {
        Ok(word) => Some(word & VEC_RC_COUNT),
        Err(word) if word & VEC_RC_COUNT == 0 => Some(0),
        Err(_) => None,
    }
}

/// The bit of a vector's count word marking a header other threads may count
/// too, set by [`gos_rt_vec_mark_shared`] before the header is published.
/// Once set, every count change is an atomic read-modify-write.
const VEC_RC_THREADS: u16 = 0x8000;

/// The holder count in a vector's count word. At this value it is a ceiling
/// the count stays at: a pinned header, or one with more holders than the
/// field holds.
const VEC_RC_COUNT: u16 = 0x7FFF;

/// The count word of a vector header `GOS_RC_CHECK` kept after its last
/// release: shared with no holders, which no live header is.
pub(crate) const VEC_CHECK_POISON: u16 = VEC_RC_THREADS;

/// Stops the program when `vec` is a header `GOS_RC_CHECK` kept after its
/// last release: `what` names the operation that reached it.
pub(crate) fn check_vec_live(vec: &GosVec, what: &str) {
    if crate::c_abi::rc::rc_check_enabled()
        && vec_rc_atomic(vec).load(std::sync::atomic::Ordering::Relaxed) == VEC_CHECK_POISON
    {
        report_released_vec(vec, what);
    }
}

#[cold]
#[inline(never)]
fn report_released_vec(vec: &GosVec, what: &str) -> ! {
    eprintln!(
        "gossamer: GOS_RC_CHECK: a Vec at {:p} was {what} after its last release\n{}",
        std::ptr::from_ref(vec),
        std::backtrace::Backtrace::force_capture()
    );
    crate::c_abi::rc::print_last_release(std::ptr::from_ref(vec).addr());
    std::process::abort()
}

/// Marks the header `vec` as counted from more than one thread. Only the
/// thread that holds a header nothing has marked yet reaches it, so the bit
/// is read and set with no other writer in between.
pub(crate) fn vec_mark_header_shared(vec: &GosVec) {
    let atomic = vec_rc_atomic(vec);
    let current = atomic.load(std::sync::atomic::Ordering::Relaxed);
    if current & VEC_RC_THREADS == 0 {
        atomic.store(
            current | VEC_RC_THREADS,
            std::sync::atomic::Ordering::Relaxed,
        );
    }
}

/// Strong refcount of a non-region Vec, stored in the `rc` atomic field. It
/// saturates at its ceiling, where it stays ([`vec_release_count`]). Region
/// Vecs ignore it (they are freed wholesale at region pop).
#[inline]
pub fn vec_rc(v: &GosVec) -> u16 {
    vec_rc_atomic(v).load(std::sync::atomic::Ordering::Relaxed) & VEC_RC_COUNT
}

#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_vec_new(elem_bytes: u32) -> *mut GosVec {
    ffi_entry!({
        // SAFETY: the header's pointer fields are null, so nothing it names needs to be live.
        unsafe {
            alloc_vec_header(GosVec {
                len: 0,
                cap: 0,
                elem_bytes,
                elem_kind: vec_elem_kind::PRIMITIVE,
                region_flag: std::sync::atomic::AtomicU8::new(0),
                rc: std::sync::atomic::AtomicU16::new(0),
                ptr: SyncRawPtr::NULL,
                side: crate::c_abi::vec::SideWord::none(),
            })
        }
    })
}

/// The header tag for a requested element kind.
///
/// An inline-aggregate kind describes elements whose heap children are
/// described by the vec's metadata carrier rather than by the tag, and the
/// carrier is attached after the elements are in place (see
/// [`vec_set_slot_children`]). Such a request builds the storage untagged
/// and is not a mistake; a tag outside the set is.
///
/// Every one-word owning kind - including [`vec_elem_kind::RC_ENUM`], whose
/// elements are reference-counted node pointers - is carried straight
/// through, so a vec built to hold owned elements is tagged for the deep
/// free from the moment it exists.
fn header_elem_kind(requested: u8, site: &str) -> u8 {
    match requested {
        vec_elem_kind::AGGR_GUARDED | vec_elem_kind::AGGR_OWNED => vec_elem_kind::PRIMITIVE,
        kind if kind <= vec_elem_kind::ERROR
            || kind == vec_elem_kind::RC_ENUM
            || kind == vec_elem_kind::WEAK
            || kind == vec_elem_kind::AGGR_FLAT
            || kind == vec_elem_kind::JSON
            || kind == vec_elem_kind::SIGNED
            || kind == vec_elem_kind::F32 =>
        {
            kind
        }
        other => {
            eprintln!("{site}: unknown elem_kind {other}; falling back to PRIMITIVE");
            vec_elem_kind::PRIMITIVE
        }
    }
}

/// `gos_rt_vec_new`-like constructor that records the element kind
/// in the header so `gos_rt_vec_free` can deep-free pointer-bearing
/// payloads. `elem_kind` must be a value from [`vec_elem_kind`];
/// out-of-range values fall back to `PRIMITIVE` with an `eprintln!`
/// warning.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_vec_new_typed(elem_bytes: u32, elem_kind: u8) -> *mut GosVec {
    ffi_entry!({
        let kind = header_elem_kind(elem_kind, "gos_rt_vec_new_typed");
        // SAFETY: the header's pointer fields are null, so nothing it names needs to be live.
        unsafe {
            alloc_vec_header(GosVec {
                len: 0,
                cap: 0,
                elem_bytes,
                elem_kind: kind,
                region_flag: std::sync::atomic::AtomicU8::new(0),
                rc: std::sync::atomic::AtomicU16::new(0),
                ptr: SyncRawPtr::NULL,
                side: crate::c_abi::vec::SideWord::none(),
            })
        }
    })
}

/// Allocates an uninitialised `bytes`-byte vec element buffer with 8-byte
/// alignment. Vec slots hold 8-byte words (`i64` / pointer), so the
/// buffer must be word-aligned for the slot accesses across the
/// runtime to be sound; a `Vec<u8>` (align 1) only happens to work
/// because the system allocator over-aligns. Backed by a leaked
/// `Vec<u64>`, or at [`mapped::MAPPED_BYTES`] and above by a page mapping
/// of its own; free with [`free_vec_buffer`] passing the same `bytes`.
///
/// Only slots below `GosVec.len` are readable. Spare capacity is never read
/// before `push` / copy initialises it, so reserving a large vector does not
/// need to touch every page up front.
pub(crate) fn alloc_vec_buffer(bytes: usize) -> *mut u8 {
    refuse_past_commit_limit(bytes);
    if mapped::is_mapped(bytes) {
        return mapped::map(bytes);
    }
    alloc_small_vec_buffer(bytes)
}

/// The holder counts of the buffers copies share, by buffer address. A buffer
/// without a count has one holder, so a buffer no copy ever shared costs
/// nothing here; [`VEC_SHARED_FLAG`] on every header holding a shared buffer
/// tells which buffers to look up. A shared buffer stays where it is until its
/// last holder releases it, since every write separates the writer first.
///
/// Counts live in a fixed table of atomic slots, so copies of one buffer made
/// on many threads at once take an atomic add each rather than a lock. A slot
/// counts holders minus one, and the buffer's last holder gives it back. An
/// address whose probe window is full keeps its count in its stripe of
/// [`SHARED_BUFFER_OVERFLOW`] instead, until its last share goes, so an
/// address always finds its count in one place.
struct SharedBufferSlot {
    /// The buffer address this slot counts, or 0 while unclaimed.
    key: std::sync::atomic::AtomicUsize,
    /// Holders beyond the first.
    extra: std::sync::atomic::AtomicUsize,
}

/// Slots in [`SHARED_BUFFER_SLOTS`]; a power of two. Miri tracks every atomic
/// location of the table, so it runs with a small one, which also sends
/// addresses to the overflow map sooner.
const SHARED_BUFFER_SLOT_COUNT: usize = if cfg!(miri) { 1 << 8 } else { 1 << 16 };

/// Slots an address may probe before its count goes to the overflow map.
const SHARED_BUFFER_PROBES: usize = 32;

static SHARED_BUFFER_SLOTS: [SharedBufferSlot; SHARED_BUFFER_SLOT_COUNT] = [const {
    SharedBufferSlot {
        key: std::sync::atomic::AtomicUsize::new(0),
        extra: std::sync::atomic::AtomicUsize::new(0),
    }
};
    SHARED_BUFFER_SLOT_COUNT];

/// Holder counts above one for addresses no slot could take, in stripes by
/// the address's probe window, so buffers of different stripes count without
/// waiting on one another. Addresses are keys no input chooses, so they take
/// the fast hash rather than one that resists chosen collisions.
struct OverflowStripe {
    counts: parking_lot::Mutex<Option<FxHashMap<usize, usize>>>,
    /// Addresses this stripe counts, so that a lookup finding no slot skips
    /// the lock while the stripe is empty.
    len: std::sync::atomic::AtomicUsize,
}

#[repr(align(64))]
struct PaddedStripe(OverflowStripe);

static SHARED_BUFFER_OVERFLOW: [PaddedStripe; SHARED_BUFFER_CLAIM_STRIPES] = [const {
    PaddedStripe(OverflowStripe {
        counts: parking_lot::Mutex::new(None),
        len: std::sync::atomic::AtomicUsize::new(0),
    })
};
    SHARED_BUFFER_CLAIM_STRIPES];

/// The overflow stripe of `address`, which is also the stripe of its claim
/// lock.
fn overflow_stripe(address: usize) -> &'static OverflowStripe {
    &SHARED_BUFFER_OVERFLOW[shared_buffer_window_start(address) % SHARED_BUFFER_CLAIM_STRIPES].0
}

/// The slot counting the buffer at `data`, or `None` when no slot counts it.
///
/// Only a holder of a buffer looks its address up, and a slot is given back
/// only by the buffer's last holder, so a slot found holding `data` keeps it
/// for as long as the caller holds the buffer. A slot given back leaves a gap
/// in the probe window, so the whole window is searched.
fn shared_buffer_slot(data: *const u8) -> Option<&'static SharedBufferSlot> {
    use std::sync::atomic::Ordering;
    let address = data as usize;
    shared_buffer_window(address).find(|slot| slot.key.load(Ordering::Acquire) == address)
}

/// The first slot of the probe window of `address`.
fn shared_buffer_window_start(address: usize) -> usize {
    // Buffers are word aligned, so the bits above the alignment carry the
    // address's entropy into the multiplicative hash, taken in 64 bits on
    // every target.
    let hash = ((address as u64) >> 4).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 48;
    (hash as usize) & (SHARED_BUFFER_SLOT_COUNT - 1)
}

/// The slots an address may be counted in, in probe order.
fn shared_buffer_window(address: usize) -> impl Iterator<Item = &'static SharedBufferSlot> {
    let start = shared_buffer_window_start(address);
    (0..SHARED_BUFFER_PROBES)
        .map(move |probe| &SHARED_BUFFER_SLOTS[(start + probe) & (SHARED_BUFFER_SLOT_COUNT - 1)])
}

/// Locks that order the first count of buffers whose probe windows start in
/// one stripe. Every holder of a buffer takes the stripe its address hashes
/// to, so two holders sharing one buffer at once count it in one place
/// between them; counting through a claimed slot takes no lock.
const SHARED_BUFFER_CLAIM_STRIPES: usize = 256;

static SHARED_BUFFER_CLAIMS: [parking_lot::Mutex<()>; SHARED_BUFFER_CLAIM_STRIPES] =
    [const { parking_lot::Mutex::new(()) }; SHARED_BUFFER_CLAIM_STRIPES];

/// A free slot claimed for the buffer at `data`, or `None` when its probe
/// window holds other addresses only. The caller holds the stripe lock of the
/// address and has found no count for it.
fn claim_shared_buffer_slot(data: *const u8) -> Option<&'static SharedBufferSlot> {
    use std::sync::atomic::Ordering;
    let address = data as usize;
    shared_buffer_window(address).find(|slot| {
        slot.key.load(Ordering::Relaxed) == 0
            && slot
                .key
                .compare_exchange(0, address, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
    })
}

/// The overflow count of the buffer at `data`, when it has one.
fn overflow_holders(data: *const u8) -> Option<usize> {
    let stripe = overflow_stripe(data as usize);
    if stripe.len.load(std::sync::atomic::Ordering::Acquire) == 0 {
        return None;
    }
    stripe
        .counts
        .lock()
        .as_ref()
        .and_then(|counts| counts.get(&(data as usize)).copied())
}

/// The number of vectors holding the buffer at `data`.
pub(crate) fn buffer_holders(data: *const u8) -> usize {
    if let Some(slot) = shared_buffer_slot(data) {
        return slot.extra.load(std::sync::atomic::Ordering::Acquire) + 1;
    }
    overflow_holders(data).unwrap_or(1)
}

/// Buffer holder counts at or above this are pinned and no longer change.
const BUFFER_PINNED_MIN: usize = 1 << (usize::BITS - 3);

/// The holder count given to a pinned buffer. A share or release already in
/// progress may still change it by one, so it sits well inside the pinned
/// range.
const BUFFER_PINNED: usize = BUFFER_PINNED_MIN << 1;

/// Pins the buffer at `data`, so it is never freed. If the buffer has no slot
/// in the shared table, it gets one extra holder that is never released
/// instead.
fn pin_buffer(data: *const u8) {
    share_buffer(data);
    if let Some(slot) = shared_buffer_slot(data) {
        slot.extra
            .store(BUFFER_PINNED, std::sync::atomic::Ordering::Release);
    }
}

/// Counts one more vector holding the buffer at `data`.
fn share_buffer(data: *const u8) {
    use std::sync::atomic::Ordering;
    if let Some(slot) = shared_buffer_slot(data) {
        // Pinned buffers are not counted, so cores do not compete for this line.
        if slot.extra.load(Ordering::Relaxed) < BUFFER_PINNED_MIN {
            slot.extra.fetch_add(1, Ordering::AcqRel);
        }
        return;
    }
    // A buffer without a slot is counted for the first time, or in the
    // overflow map. Its holders decide which under one lock, so they never
    // count it in two places.
    let address = data as usize;
    let stripe = shared_buffer_window_start(address) % SHARED_BUFFER_CLAIM_STRIPES;
    let _claim = SHARED_BUFFER_CLAIMS[stripe].lock();
    if let Some(slot) = shared_buffer_slot(data) {
        slot.extra.fetch_add(1, Ordering::AcqRel);
        return;
    }
    if overflow_holders(data).is_none()
        && let Some(slot) = claim_shared_buffer_slot(data)
    {
        slot.extra.fetch_add(1, Ordering::AcqRel);
        return;
    }
    let overflow = overflow_stripe(address);
    let mut counts = overflow.counts.lock();
    let count = counts
        .get_or_insert_with(FxHashMap::default)
        .entry(address)
        .or_insert_with(|| {
            overflow.len.fetch_add(1, Ordering::AcqRel);
            1
        });
    *count += 1;
}

/// Gives back the slot of a buffer its one holder keeps or frees: no other
/// holder is left to look the address up.
pub(crate) fn forget_buffer(data: *const u8) {
    use std::sync::atomic::Ordering;
    if let Some(slot) = shared_buffer_slot(data)
        && slot.extra.load(Ordering::Acquire) == 0
    {
        slot.key.store(0, Ordering::Release);
    }
}

/// Counts one vector fewer holding the buffer at `data`, answering whether it
/// was the last, whose to release the buffer is.
pub(crate) fn release_buffer_share(data: *const u8) -> bool {
    use std::sync::atomic::Ordering;
    if let Some(slot) = shared_buffer_slot(data) {
        let mut extra = slot.extra.load(Ordering::Acquire);
        loop {
            if extra == 0 {
                slot.key.store(0, Ordering::Release);
                return true;
            }
            if extra >= BUFFER_PINNED_MIN {
                return false;
            }
            match slot.extra.compare_exchange_weak(
                extra,
                extra - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return false,
                Err(now) => extra = now,
            }
        }
    }
    let overflow = overflow_stripe(data as usize);
    if overflow.len.load(Ordering::Acquire) == 0 {
        return true;
    }
    let mut counts = overflow.counts.lock();
    let Some(counts) = counts.as_mut() else {
        return true;
    };
    match counts.get_mut(&(data as usize)) {
        None => true,
        Some(count) if *count <= 2 => {
            counts.remove(&(data as usize));
            overflow.len.fetch_sub(1, Ordering::AcqRel);
            false
        }
        Some(count) => {
            *count -= 1;
            false
        }
    }
}

/// Whether a buffer of `bytes` lives in a page mapping of its own.
#[inline]
fn buffer_is_mapped(bytes: usize) -> bool {
    mapped::is_mapped(bytes)
}

/// Grows the mapped buffer at `data` from `old` to `new` bytes, keeping its
/// first `old` bytes and its count.
///
/// # Safety
///
/// `data` is a live mapped buffer [`alloc_vec_buffer`] answered for `old`
/// bytes, `new > old`, and `data` is not used after the call.
unsafe fn remap_vec_buffer(data: *mut u8, old: usize, new: usize) -> *mut u8 {
    // SAFETY: the caller's contract.
    unsafe { mapped::remap(data, old, new) }
}

/// Bytes the mapped buffer at `data` can hold.
///
/// # Safety
///
/// `data` is a live mapped buffer [`alloc_vec_buffer`] answered.
unsafe fn mapped_buffer_usable(data: *const u8) -> usize {
    // SAFETY: the caller's contract.
    unsafe { mapped::usable(data) }
}

/// [`alloc_vec_buffer`] for a vector growing geometrically, which keeps the
/// whole of a larger cached mapping to grow into (see
/// [`mapped::map_growing`]).
fn alloc_growing_vec_buffer(bytes: usize) -> *mut u8 {
    refuse_past_commit_limit(bytes);
    if mapped::is_mapped(bytes) {
        return mapped::map_growing(bytes);
    }
    alloc_small_vec_buffer(bytes)
}

/// Panics for a buffer of `bytes` the system can never back, before any
/// mapping is asked for, so the refusal is the same whichever allocator
/// would have served it.
fn refuse_past_commit_limit(bytes: usize) {
    if crate::memory_limit::exceeds_commit_limit(bytes as u128) {
        crate::c_abi::panic::out_of_memory(bytes);
    }
}

fn alloc_small_vec_buffer(bytes: usize) -> *mut u8 {
    let words = bytes.div_ceil(8).max(1);
    let mut buf: Vec<u64> = Vec::new();
    if buf.try_reserve_exact(words).is_err() {
        crate::c_abi::panic::out_of_memory(bytes);
    }
    let ptr = buf.as_mut_ptr().cast::<u8>();
    std::mem::forget(buf);
    ptr
}

/// Returns to the kernel the freed large buffers whose purge delay expired.
pub(crate) fn purge_mapped_buffers() {
    mapped::purge_expired();
}

/// Starts the thread that applies the allocator's purge delay to freed
/// memory the program holds outside the allocator, unless one is running, and
/// wakes it.
pub(crate) fn ensure_memory_purger() {
    mapped::ensure_purger();
    mapped::wake_purger();
}

/// Byte size of `count` elements of `elem_bytes` each. A Vec whose
/// byte size overflows the address space cannot be allocated: the
/// wrapping product would size a short buffer while the header still
/// records the oversized `cap`, so subsequent pushes write past the
/// allocation. Matching the VM's `capacity overflow` panic keeps the
/// three tiers identical instead of corrupting the heap.
#[inline]
fn checked_buffer_bytes(count: usize, elem_bytes: usize) -> usize {
    count.checked_mul(elem_bytes).unwrap_or_else(|| {
        // The raise exits the process (main goroutine) or unwinds (spawned
        // goroutine); this arm never returns.
        crate::c_abi::panic::panic_text("capacity overflow");
    })
}

/// Frees a buffer from [`alloc_vec_buffer`]. `bytes` must equal the
/// value passed at allocation; every GosVec buffer is sized
/// `cap * elem_bytes`, stable across the buffer's life.
pub(crate) unsafe fn free_vec_buffer(ptr: *mut u8, bytes: usize) {
    if mapped::is_mapped(bytes) {
        // SAFETY: a buffer of this size came from `mapped::map` or `remap`.
        unsafe { mapped::unmap(ptr) };
        return;
    }
    let words = bytes.div_ceil(8).max(1);
    // SAFETY: `ptr` came from `alloc_vec_buffer(bytes)`, so the same
    // capacity reconstructs its `Vec<u64>` allocation exactly. Length is zero
    // because spare capacity may be uninitialised.
    drop(unsafe { Vec::<u64>::from_raw_parts(ptr.cast::<u64>(), 0, words) });
}

#[unsafe(no_mangle)]
pub extern "C-unwind" fn gos_rt_vec_with_capacity(elem_bytes: u32, cap: i64) -> *mut GosVec {
    ffi_entry_passthrough!({
        // Header + reserved element buffer in one `Box<InlineVec>` (or a
        // separate buffer for a capacity larger than the inline slot). Only
        // initialized slots below len are readable; spare split capacity is
        // intentionally not zero-filled.
        alloc_vec_with_capacity(elem_bytes, vec_elem_kind::PRIMITIVE, cap)
    })
}

/// Constructs a primitive Vec containing `count` copies of `value`.
///
/// Runtime-sized `[value; count]` expressions used to reserve capacity and
/// execute the ordinary checked push path once per element. The final length
/// and capacity are already known, so constructing the initialized buffer in
/// one runtime call avoids repeated header traffic and branches.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_vec_repeat_primitive(
    elem_bytes: u32,
    count: i64,
    value: i64,
) -> *mut GosVec {
    ffi_entry_passthrough!({
        if count < 0 {
            crate::c_abi::panic::panic_text("array repeat count must be non-negative");
        }
        if !matches!(elem_bytes, 1 | 2 | 4 | 8) {
            crate::c_abi::panic::panic_text("invalid primitive array element width");
        }
        let vec = alloc_vec_with_capacity(elem_bytes, vec_elem_kind::PRIMITIVE, count);
        if vec.is_null() {
            return vec;
        }
        let bytes = checked_buffer_bytes(count as usize, elem_bytes as usize);
        if bytes != 0 {
            // SAFETY: `vec` is the non-null vec made above with room for `count` elements.
            let data = unsafe { (*vec).ptr.as_ptr() };
            let encoded = value.to_ne_bytes();
            let width = elem_bytes as usize;
            let pattern = &encoded[..width];
            if pattern.iter().all(|byte| *byte == pattern[0]) {
                // Every byte of the element is the same, so the whole buffer is
                // one fill - the case a zeroed or byte-repeating element takes.
                // SAFETY: `data` holds `bytes` bytes, the buffer's size.
                unsafe { std::ptr::write_bytes(data, pattern[0], bytes) };
            } else {
                // Every width divides a word, so the element repeated across a
                // word fills the buffer with word stores, which only write; a
                // copy of the filled part into the rest would read it back too.
                let mut word = [0u8; 8];
                for chunk in word.chunks_exact_mut(width) {
                    chunk.copy_from_slice(pattern);
                }
                let word = u64::from_ne_bytes(word);
                let words = bytes / 8;
                // SAFETY: `data` is a vec buffer, 8-aligned, holding `bytes` bytes, the first
                // `words * 8` of them as whole words.
                unsafe { std::slice::from_raw_parts_mut(data.cast::<u64>(), words) }.fill(word);
                // SAFETY: the bytes past the last whole word are below `bytes`, and the word's
                // leading bytes are whole elements, since every width divides 8.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        word.to_ne_bytes().as_ptr(),
                        data.add(words * 8),
                        bytes - words * 8,
                    );
                }
            }
        }
        // SAFETY: `vec` is the vec made above, whose `count` elements are now written.
        unsafe { (*vec).len = count };
        vec
    })
}

/// `gos_rt_vec_with_capacity` variant that records the element
/// kind in the header so `gos_rt_vec_free` can deep-free
/// pointer-bearing payloads. See [`vec_elem_kind`] for the tag
/// encoding. Out-of-range tags fall back to `PRIMITIVE` with an
/// `eprintln!` warning.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn gos_rt_vec_with_capacity_typed(
    elem_bytes: u32,
    cap: i64,
    elem_kind: u8,
) -> *mut GosVec {
    ffi_entry_passthrough!({
        let kind = header_elem_kind(elem_kind, "gos_rt_vec_with_capacity_typed");
        alloc_vec_with_capacity(elem_bytes, kind, cap)
    })
}

/// Builds a fresh `*mut GosVec` from a stack/heap array.
/// `Box::into_raw`s the resulting GosVec header.
///
/// Used at the binding-call boundary to convert a Gossamer
/// `[T; N]` array literal (or similarly-shaped value) into the
/// `*mut GosVec` shape the binding's C-ABI thunk expects for a
/// `Vec<T>` parameter.
///
/// The source is the inline `[T; N]` layout - one 8-byte slot per
/// element - so a sub-word element (`bool` / `u8`, canonical stride 1)
/// repacks from each slot's low byte; a flat `len * elem_bytes`
/// memcpy would read the first slots' spare bytes as elements.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_vec_from_arr(
    elem_bytes: u32,
    data: *const u8,
    len: i64,
) -> *mut GosVec {
    ffi_entry_passthrough!({
        if len < 0 {
            crate::c_abi::panic::panic_text("Vec length must be non-negative");
        }
        let n = checked_buffer_bytes(len as usize, elem_bytes as usize);
        // Header + element buffer in one `Box<InlineVec>` (inline for a
        // small array, else a separate buffer); `ptr` lands at the data
        // region either way, so the copy target is uniform.
        let v = alloc_box_vec(elem_bytes, vec_elem_kind::PRIMITIVE, len, len);
        if n > 0 && !data.is_null() {
            let eb = elem_bytes as usize;
            if eb < 8 {
                // SAFETY: `v` is the vec made above.
                let dst = unsafe { (*v).ptr.as_ptr() };
                let count = len as usize;
                // SAFETY: in every arm, the source holds `count` 8-byte slots and the vec `count`
                // elements of `eb` bytes.
                unsafe {
                    match eb {
                        1 => pack_slot_low_bytes(data, dst, count),
                        2 => pack_slot_prefixes::<2>(data, dst, count),
                        4 => pack_slot_prefixes::<4>(data, dst, count),
                        _ => {
                            for i in 0..count {
                                std::ptr::copy_nonoverlapping(data.add(i * 8), dst.add(i * eb), eb);
                            }
                        }
                    }
                }
            } else {
                // SAFETY: `data` is this shim's array argument of `n` bytes, and the vec holds
                // `n` bytes (C-ABI contract).
                unsafe { std::ptr::copy_nonoverlapping(data, (*v).ptr.as_ptr(), n) };
            }
        }
        v
    })
}

/// Copies the first `EB` bytes of each of `count` 8-byte slots at `src` into
/// `count` packed `EB`-byte elements at `dst`. The width is a constant so each
/// copy compiles to a plain load and store the loop can vectorise.
///
/// # Safety
/// `src` must hold `count` 8-byte slots and `dst` room for `count * EB` bytes,
/// not overlapping.
#[inline]
unsafe fn pack_slot_prefixes<const EB: usize>(src: *const u8, dst: *mut u8, count: usize) {
    for i in 0..count {
        // SAFETY: `i` is below `count` (caller contract).
        unsafe { std::ptr::copy_nonoverlapping(src.add(i * 8), dst.add(i * EB), EB) };
    }
}

/// [`pack_slot_prefixes`] for one-byte elements, gathering eight slots into one
/// eight-byte store so the gather vectorises.
///
/// # Safety
/// `src` must hold `count` 8-byte slots and `dst` room for `count` bytes, not
/// overlapping.
unsafe fn pack_slot_low_bytes(src: *const u8, dst: *mut u8, count: usize) {
    let groups = count / 8;
    for g in 0..groups {
        let mut group = [0u8; 8];
        for (j, byte) in group.iter_mut().enumerate() {
            // SAFETY: slot `g * 8 + j` is below `count` (caller contract).
            *byte = unsafe { *src.add((g * 8 + j) * 8) };
        }
        // SAFETY: bytes `g * 8 .. g * 8 + 8` lie below `count` (caller contract).
        unsafe { dst.add(g * 8).cast::<[u8; 8]>().write_unaligned(group) };
    }
    for i in groups * 8..count {
        // SAFETY: `i` is below `count` (caller contract).
        unsafe { *dst.add(i) = *src.add(i * 8) };
    }
}

/// Builds a fresh `*mut GosVec` from a packed native array. LLVM stores direct
/// fixed `[u8; N]` arrays as `[N x i8]`, so this helper copies `len *
/// elem_bytes` contiguous bytes instead of applying the legacy word-slot
/// repack used by [`gos_rt_vec_from_arr`].
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_vec_from_packed_arr(
    elem_bytes: u32,
    data: *const u8,
    len: i64,
) -> *mut GosVec {
    ffi_entry_passthrough!({
        if len < 0 {
            crate::c_abi::panic::panic_text("Vec length must be non-negative");
        }
        let n = checked_buffer_bytes(len as usize, elem_bytes as usize);
        let v = alloc_box_vec(elem_bytes.max(1), vec_elem_kind::PRIMITIVE, len, len);
        if n > 0 && !data.is_null() {
            // SAFETY: `data` is this shim's array argument of `n` bytes, and the vec holds `n`
            // bytes (C-ABI contract).
            unsafe { std::ptr::copy_nonoverlapping(data, (*v).ptr.as_ptr(), n) };
        }
        v
    })
}

/// Converts a flat 2-level nested array `[Array{T,inner_len}; outer_len]` into
/// a `Vec<*mut GosVec>` where every inner flat array has been promoted to a
/// heap-allocated `GosVec`. Needed when a `[[T]]` literal is coerced at a
/// call site that expects `Vec<Vec<T>>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_nested_arr_to_vec(
    inner_elem_bytes: i64,
    inner_len: i64,
    raw: *const u8,
    outer_len: i64,
) -> *mut GosVec {
    ffi_entry!({
        // Outer Vec holds pointer-sized elements (*mut GosVec).
        let outer = gos_rt_vec_new(8);
        if raw.is_null() || outer_len <= 0 || inner_len <= 0 || inner_elem_bytes <= 0 {
            return outer;
        }
        // Rows use the inline word-per-slot layout (`inner_len` 8-byte
        // slots each), independent of the element's canonical stride;
        // `gos_rt_vec_from_arr` repacks each row's sub-word elements.
        let stride = checked_buffer_bytes(inner_len as usize, 8);
        for i in 0..(outer_len as usize) {
            // SAFETY: `raw` is this shim's argument of `outer_len` rows of `stride` bytes (C-ABI
            // contract).
            let inner_raw = unsafe { raw.add(i * stride) };
            let inner_vec =
                // SAFETY: `inner_raw` is one row of `inner_len` 8-byte slots.
                unsafe { gos_rt_vec_from_arr(inner_elem_bytes as u32, inner_raw, inner_len) };
            let inner_ptr_i64 = inner_vec as i64;
            let bytes = inner_ptr_i64.to_ne_bytes();
            // SAFETY: `outer` is the live vec made above, and `bytes` one 8-byte element.
            unsafe { gos_rt_vec_push(outer, bytes.as_ptr()) };
        }
        outer
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_len(v: *const GosVec) -> i64 {
    ffi_entry!({
        if v.is_null() {
            return 0;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        unsafe { (*v).len }
    })
}

/// Returns the total element capacity of `v` without changing its allocation.
///
/// A null Vec is the canonical empty representation and therefore reports
/// zero, matching [`gos_rt_vec_len`].  Keeping this query in the runtime
/// rather than exposing the header layout lets the ABI retain freedom to
/// change the backing representation while callers continue to plan capacity
/// explicitly.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_capacity(v: *const GosVec) -> i64 {
    ffi_entry!({
        if v.is_null() {
            return 0;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        unsafe { (*v).cap.max(0) }
    })
}

/// [`gos_rt_vec_push`] of a scalar element compiled code carries as its word,
/// which the vector stores at its own width (a packed `f32` narrows from it).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_push_i64(v: *mut GosVec, value: i64) {
    ffi_entry!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        // SAFETY: forwarded from the caller.
        unsafe { vec_push_word(v, value) };
    });
}

/// [`gos_rt_vec_push_i64`] onto a vector known to hold its buffer alone (see
/// [`gos_rt_vec_push_owned`]).
///
/// # Safety
///
/// As [`gos_rt_vec_push_i64`]; `v` is null or holds its buffer alone.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_push_i64_owned(v: *mut GosVec, value: i64) {
    // SAFETY: forwarded from the caller.
    ffi_entry!({ unsafe { vec_push_word(v, value) } });
}

/// The word push both entries share, once the vector holds its buffer alone.
///
/// # Safety
///
/// `v` is null or a live `Vec` holding its buffer alone.
#[allow(
    clippy::inline_always,
    reason = "each push entry stays one frame, as for `vec_push_elem`"
)]
#[inline(always)]
unsafe fn vec_push_word(v: *mut GosVec, value: i64) {
    // SAFETY: `v` is null or a live vec (C-ABI contract).
    let Some(vec) = (unsafe { v.as_mut() }) else {
        return;
    };
    let word = if vec_packs_f32(vec) {
        i64::from(word_to_f32_bits(value))
    } else {
        value
    };
    let bytes = word.to_ne_bytes();
    let width = vec.elem_bytes as usize;
    // A plain scalar element is its word's low bytes; every other kind
    // takes the shares and checks the general push applies.
    if width > bytes.len()
        || !matches!(
            vec.elem_kind,
            vec_elem_kind::PRIMITIVE | vec_elem_kind::SIGNED | vec_elem_kind::F32
        )
    {
        // SAFETY: `v` is this shim's live `Vec` argument, and `bytes` one element of its
        // width (C-ABI contract).
        unsafe { gos_rt_vec_push(v, bytes.as_ptr()) };
        return;
    }
    // A push changes no element a borrowed iterator has read, and its new
    // length is what that iterator checks; only a shrink can bring the
    // length back, and every shrink counts a mutation.
    if vec.len == vec.cap {
        // SAFETY: `vec` is this shim's live `Vec`, not otherwise accessed during the call.
        unsafe { vec_reserve_to(vec, vec.len.saturating_add(1), Reserve::Geometric) };
    }
    // SAFETY: `len < cap` after the reserve above, so the slot lies inside the buffer, and
    // `width` is at most the 8 bytes of `bytes`.
    unsafe {
        let dst = vec.ptr.add(vec.len as usize * width);
        crate::c_abi::string::copy_small_bytes(bytes.as_ptr(), dst, width);
    }
    vec.len += 1;
}

/// Pushes a 16-byte `i128` element (the by-value `Result`/`Option`
/// representation) by forwarding its address to the byte-erased push. The
/// vec's `elem_bytes` must be 16.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_push_i128(v: *mut GosVec, value: i128) {
    ffi_entry!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        let bytes = value.to_ne_bytes();
        // SAFETY: `v` is this shim's `Vec` argument, null or live (C-ABI contract), and `bytes`
        // one 16-byte element.
        unsafe { gos_rt_vec_push(v, bytes.as_ptr()) };
    });
}

/// Reads a 16-byte `i128` element (by-value `Result`/`Option`) at `idx`.
/// Null vec / out-of-range → 0 (matching `gos_rt_vec_get_i64`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_get_i128(v: *const GosVec, idx: i64) -> i128 {
    ffi_entry!({
        if v.is_null() {
            return 0;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &*v };
        if idx < 0 || idx >= vec.len {
            return 0;
        }
        // SAFETY: `idx` is below the vec's length (checked above).
        let p = unsafe { vec.ptr.add((idx as usize) * (vec.elem_bytes as usize)) };
        // SAFETY: `p` addresses one 16-byte element.
        unsafe { (p as *const i128).read_unaligned() }
    })
}

/// Writes the 16-byte `i128` (the by-value `Result` / `Option` carrier) at
/// `idx`. The store counterpart of [`gos_rt_vec_get_i128`]: `xs[i] = v` on a
/// `Vec` of a two-word carrier writes both words, where the i64 store would
/// keep only the discriminant and drop the payload. Invalid indexing is a
/// bounds panic, matching [`gos_rt_vec_set_i64`].
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_vec_set_i128(v: *mut GosVec, idx: i64, value: i128) {
    ffi_entry_passthrough!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        if v.is_null() {
            crate::c_abi::panic::panic_oob_text("vec index", idx, 0);
        }
        // SAFETY: `v` is non-null (checked above) and this shim's live `Vec` argument, not
        // otherwise accessed during the call (C-ABI contract).
        let vec = unsafe { &mut *v };
        if idx < 0 || idx >= vec.len {
            crate::c_abi::panic::panic_oob_text("vec index", idx, vec.len);
        }
        // SAFETY: `idx` is below the vec's length (checked above).
        let p = unsafe { vec.ptr.add((idx as usize) * (vec.elem_bytes as usize)) };
        // SAFETY: `p` addresses one 16-byte element.
        unsafe { (p as *mut i128).write_unaligned(value) };
    });
}

/// Capacity a growing vec moves to: at least double the old one, and a power
/// of two. A vec that outgrows its inline buffer (a few elements wide) then
/// continues on the 4, 8, 16 sequence a vec with no inline buffer follows,
/// rather than on one offset by the inline capacity.
fn next_geometric_cap(old_cap: i64, min_cap: i64) -> i64 {
    let wanted = old_cap.saturating_mul(2).max(4).max(min_cap);
    u64::try_from(wanted)
        .ok()
        .and_then(u64::checked_next_power_of_two)
        .and_then(|cap| i64::try_from(cap).ok())
        .unwrap_or(wanted)
}

/// How a reserve chooses the capacity, and whether the vector is growing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reserve {
    /// Exactly the capacity asked for, a size the program knows.
    Exact,
    /// The next geometric step past the capacity asked for.
    Geometric,
    /// The capacity asked for, already the step that pushing one element at
    /// a time reaches.
    AsPushed,
}

unsafe fn vec_reserve_to(vec: &mut GosVec, min_cap: i64, reserve: Reserve) {
    let min_cap = min_cap.max(vec.len).max(0);
    if min_cap <= vec.cap {
        return;
    }
    let new_cap = match reserve {
        Reserve::Exact | Reserve::AsPushed => min_cap,
        Reserve::Geometric => next_geometric_cap(vec.cap, min_cap),
    };
    let old_bytes = checked_buffer_bytes(vec.cap as usize, vec.elem_bytes as usize);
    let new_bytes = checked_buffer_bytes(new_cap as usize, vec.elem_bytes as usize);
    let alloc_buffer = match reserve {
        Reserve::Exact => alloc_vec_buffer,
        Reserve::Geometric | Reserve::AsPushed => alloc_growing_vec_buffer,
    };
    let header = std::ptr::from_ref::<GosVec>(vec).cast::<u8>();
    // A region vec grows in the region holding its header. The innermost
    // region bumps the buffer; one an outer region holds takes it from the
    // allocator, owned by that region, since the innermost pops first.
    if vec_is_region(vec)
        && (crate::c_abi::rc::region_owns_buffers_of(new_bytes)
            || !crate::c_abi::rc::region_holder_is_innermost(header))
    {
        // A buffer this large comes from the allocator and is owned by the
        // vector's region. Growing one the region already owns replaces it,
        // in place where both sizes are mapped, and frees the old one now; a
        // smaller, bump-allocated buffer is left to its slab.
        let old = vec.ptr.as_ptr();
        let new_buf = if !old.is_null() && buffer_is_mapped(old_bytes) {
            // SAFETY: a region buffer of a mapped size came from
            // `alloc_vec_buffer`, and the vector's pointer is replaced below.
            let new_buf = unsafe { remap_vec_buffer(old, old_bytes, new_bytes) };
            let owned = crate::c_abi::rc::region_replace_buffer(old, new_buf, new_bytes);
            debug_assert!(owned, "a mapped region buffer is owned by its region");
            new_buf
        } else {
            let new_buf = alloc_buffer(new_bytes);
            if !old.is_null() && old_bytes > 0 {
                // SAFETY: `new_buf` holds at least `old_bytes` bytes, the old
                // buffer holds `old_bytes`; they do not overlap.
                unsafe { std::ptr::copy_nonoverlapping(old, new_buf, old_bytes) };
            }
            if !old.is_null() && crate::c_abi::rc::region_replace_buffer(old, new_buf, new_bytes) {
                // SAFETY: the region owned `old`, an `alloc_vec_buffer` block of
                // `old_bytes` that only this vector referenced.
                unsafe { free_vec_buffer(old, old_bytes) };
            } else {
                crate::c_abi::rc::region_own_buffer_for(header, new_buf, new_bytes);
            }
            new_buf
        };
        crate::c_abi::ledger::vec_split_alloc(new_bytes, || {
            // SAFETY: `new_buf` is the buffer just allocated or remapped.
            unsafe { buffer_usable_bytes(new_buf, new_bytes) }
        });
        vec.ptr = SyncRawPtr::new(new_buf);
        vec.cap = new_cap;
        return;
    }
    if vec_is_region(vec) {
        // Region-allocated vecs grow into a fresh region buffer and leave the
        // old one to the enclosing region's wholesale reclamation.
        let region_buf = crate::c_abi::rc::region_alloc_bytes(new_bytes);
        let old = vec.ptr.as_ptr();
        let new_buf = if region_buf.is_null() {
            // No slab could take it: the buffer comes from the allocator and
            // is owned by the region like a large one.
            let new_buf = alloc_buffer(new_bytes);
            crate::c_abi::ledger::vec_split_alloc(new_bytes, || {
                // SAFETY: `new_buf` is the buffer `alloc_vec_buffer` just answered.
                unsafe { buffer_usable_bytes(new_buf, new_bytes) }
            });
            new_buf
        } else {
            crate::c_abi::ledger::vec_region_alloc(new_bytes);
            region_buf
        };
        if !old.is_null() && old_bytes > 0 {
            // SAFETY: `new_buf` holds at least `old_bytes` bytes, and the old buffer holds
            // `old_bytes`; they do not overlap.
            unsafe {
                std::ptr::copy_nonoverlapping(old, new_buf, old_bytes);
            }
        }
        if region_buf.is_null() {
            if !old.is_null() && crate::c_abi::rc::region_replace_buffer(old, new_buf, new_bytes) {
                // SAFETY: the region owned `old`, an `alloc_vec_buffer` block of
                // `old_bytes` that only this vector referenced.
                unsafe { free_vec_buffer(old, old_bytes) };
            } else {
                crate::c_abi::rc::region_own_buffer_for(header, new_buf, new_bytes);
            }
        } else if !old.is_null() && crate::c_abi::rc::region_disown_buffer(old) {
            // The elements moved from a buffer the region owned into a slab.
            // SAFETY: the region owned `old`, an `alloc_vec_buffer` block of
            // `old_bytes` that only this vector referenced.
            unsafe { free_vec_buffer(old, old_bytes) };
        }
        vec.ptr = SyncRawPtr::new(new_buf);
        vec.cap = new_cap;
        return;
    }

    let was_split = vec_flags(vec) & VEC_SPLIT_FLAG != 0;
    if was_split && !vec.ptr.is_null() && buffer_is_mapped(old_bytes) {
        // Both sizes are mapped: the kernel grows the mapping, keeping the
        // live slots without copying them through a second buffer.
        // SAFETY: a split buffer of `old_bytes` at the mapped size came from
        // `alloc_vec_buffer`, and the vec's pointer is replaced below.
        let new_buf = unsafe { remap_vec_buffer(vec.ptr.as_ptr(), old_bytes, new_bytes) };
        crate::c_abi::ledger::vec_split_alloc(new_bytes, || {
            // SAFETY: `new_buf` is the live buffer `remap_vec_buffer` just answered.
            unsafe { mapped_buffer_usable(new_buf) }
        });
        vec.ptr = SyncRawPtr::new(new_buf);
        vec.cap = new_cap;
        return;
    }
    // Spare split capacity is intentionally uninitialised; only the old live
    // slots copied below are readable.
    let new_buf = alloc_buffer(new_bytes);
    crate::c_abi::ledger::vec_split_alloc(new_bytes, || {
        // SAFETY: `new_buf` is the buffer `alloc_vec_buffer` just answered.
        unsafe { buffer_usable_bytes(new_buf, new_bytes) }
    });
    if !vec.ptr.is_null() && old_bytes > 0 {
        // SAFETY: `new_buf` holds at least `old_bytes` bytes, and the old buffer holds
        // `old_bytes`; they do not overlap.
        unsafe {
            std::ptr::copy_nonoverlapping(vec.ptr.as_ptr(), new_buf, old_bytes);
        }
        if was_split {
            // The old buffer was a standalone `alloc_vec_buffer` block.
            // SAFETY: a split vec's old buffer is the standalone block `alloc_vec_buffer` made,
            // of `old_bytes`, used nowhere else now.
            unsafe { free_vec_buffer(vec.ptr.as_ptr(), old_bytes) };
        }
    }
    vec.ptr = SyncRawPtr::new(new_buf);
    vec.cap = new_cap;
    *vec.region_flag.get_mut() |= VEC_SPLIT_FLAG;
}

/// The packed bytes a `GosVec` holds, or `None` when its slots are wider than
/// a byte.
///
/// A `Vec<u8>` reaches a shim either packed one byte per slot or widened to
/// the eight-byte slot a view uses, and `elem_bytes` is what says which.
///
/// # Safety
/// `v` must be null or point to a live `GosVec` whose buffer outlives the
/// returned slice.
#[must_use]
pub unsafe fn vec_byte_slice<'a>(v: *const GosVec) -> Option<&'a [u8]> {
    if v.is_null() {
        return None;
    }
    // SAFETY: `v` is non-null (checked above), and this `unsafe fn`'s caller passes a live `Vec`.
    let header = unsafe { &*v };
    let len = usize::try_from(header.len.max(0)).unwrap_or(0);
    if header.ptr.is_null() || len == 0 {
        return Some(&[]);
    }
    if header.elem_bytes != 1 {
        return None;
    }
    // SAFETY: a byte vec holds `len` initialised bytes at a non-null `ptr` (checked above).
    Some(unsafe { std::slice::from_raw_parts(header.ptr.as_const_ptr(), len) })
}

/// The bytes of `v[start..end]`, borrowed where the slots are already bytes.
///
/// A reader that wants one record out of a large buffer gathers that record
/// rather than the buffer: materialising the whole of a wide-slot vector to
/// hand back a few bytes is work proportional to the file per row read.
/// `None` when the window is not inside the vector.
///
/// # Safety
/// `v` must be null or point to a live `GosVec` whose buffer outlives the
/// returned value.
#[must_use]
pub unsafe fn vec_bytes_window<'a>(
    v: *const GosVec,
    start: usize,
    end: usize,
) -> Option<std::borrow::Cow<'a, [u8]>> {
    use std::borrow::Cow;
    if v.is_null() || end < start {
        return None;
    }
    // SAFETY: `v` is non-null (checked above), and this `unsafe fn`'s caller passes a live `Vec`.
    let header = unsafe { &*v };
    let len = usize::try_from(header.len.max(0)).unwrap_or(0);
    if end > len {
        return None;
    }
    if start == end {
        return Some(Cow::Borrowed(&[]));
    }
    if header.ptr.is_null() {
        return None;
    }
    if header.elem_bytes == 1 {
        // SAFETY: `start..end` lies inside the byte vec's `len` bytes (checked above).
        return Some(Cow::Borrowed(unsafe {
            std::slice::from_raw_parts(header.ptr.as_const_ptr().add(start), end - start)
        }));
    }
    // SAFETY: `start..end` lies inside the vec's `len` 8-byte words (checked above).
    let words = unsafe {
        std::slice::from_raw_parts(
            header.ptr.as_const_ptr().cast::<i64>().add(start),
            end - start,
        )
    };
    Some(Cow::Owned(words.iter().map(|&w| w as u8).collect()))
}

/// The bytes a `GosVec` holds, borrowed where its slots are already bytes.
///
/// This is the form a reader wants: a packed buffer costs nothing to read and
/// a wide one is gathered once, with no branch at the call site.
///
/// # Safety
/// `v` must be null or point to a live `GosVec` whose buffer outlives the
/// returned value.
#[must_use]
pub unsafe fn vec_bytes_cow<'a>(v: *const GosVec) -> std::borrow::Cow<'a, [u8]> {
    // SAFETY: this `unsafe fn`'s caller passes `v` live or null, which `vec_byte_slice` accepts.
    match unsafe { vec_byte_slice(v) } {
        Some(slice) => std::borrow::Cow::Borrowed(slice),
        // SAFETY: this `unsafe fn`'s caller passes `v` null or live, which `vec_bytes` accepts.
        None => std::borrow::Cow::Owned(unsafe { vec_bytes(v) }),
    }
}

/// The bytes a `GosVec` holds, whatever slot width it holds them in.
///
/// Every shim that reads a byte vector goes through here or through
/// [`vec_byte_slice`], so a layout is understood by all of them or by none.
/// A wide slot contributes its low byte, as `as u8` does.
///
/// # Safety
/// `v` must be null or point to a live `GosVec`.
#[must_use]
pub unsafe fn vec_bytes(v: *const GosVec) -> Vec<u8> {
    if v.is_null() {
        return Vec::new();
    }
    // SAFETY: `v` is non-null (checked above), and this `unsafe fn`'s caller passes a live `Vec`.
    let header = unsafe { &*v };
    let len = usize::try_from(header.len.max(0)).unwrap_or(0);
    if header.ptr.is_null() || len == 0 {
        return Vec::new();
    }
    if header.elem_bytes == 1 {
        // SAFETY: a byte vec holds `len` initialised bytes at a non-null `ptr` (checked above).
        return unsafe { std::slice::from_raw_parts(header.ptr.as_const_ptr(), len) }.to_vec();
    }
    // SAFETY: a word vec holds `len` initialised 8-byte words at a non-null `ptr` (checked
    // above).
    let words = unsafe { std::slice::from_raw_parts(header.ptr.as_const_ptr().cast::<i64>(), len) };
    words.iter().map(|&w| w as u8).collect()
}

/// Ensures `v.capacity() >= min_cap`, growing geometrically when needed.
/// The value is a total capacity, not an additional element count.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_reserve_at_least(v: *mut GosVec, min_cap: i64) {
    ffi_entry!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        if v.is_null() {
            return;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &mut *v };
        bump_vec_mutation_generation(vec);
        // SAFETY: `vec` is this shim's live `Vec`, not otherwise accessed during the call.
        unsafe { vec_reserve_to(vec, min_cap, Reserve::Geometric) };
    });
}

/// Ensures `v.capacity() >= cap` without geometric over-allocation.
/// Existing larger capacity is preserved; this function never shrinks.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_reserve_exact(v: *mut GosVec, cap: i64) {
    ffi_entry!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        if v.is_null() {
            return;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &mut *v };
        bump_vec_mutation_generation(vec);
        // SAFETY: `vec` is this shim's live `Vec`, not otherwise accessed during the call.
        unsafe { vec_reserve_to(vec, cap, Reserve::Exact) };
    });
}

/// Grows `vec` to hold `need` elements with the capacity that growing one
/// push at a time reaches.
unsafe fn vec_reserve_as_pushed(vec: &mut GosVec, need: i64) {
    if need <= vec.cap {
        return;
    }
    let mut cap = vec.cap;
    while cap < need {
        cap = next_geometric_cap(cap, cap.saturating_add(1));
    }
    // SAFETY: this `unsafe fn`'s caller passes `vec` a live `Vec`.
    unsafe { vec_reserve_to(vec, cap, Reserve::AsPushed) };
}

/// Appends every byte of the string `s` to the byte vector `v`, leaving the
/// vector exactly as one [`gos_rt_vec_push`] per byte would: the same bytes in
/// order, and the capacity that growth one element at a time reaches. Like a
/// push it counts no mutation, since a borrowed iterator checks the length.
///
/// # Safety
///
/// `v` is null or a live `GosVec` of unsigned bytes; `s` is null or a
/// Gossamer string body.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_extend_str_bytes(
    v: *mut GosVec,
    s: *const std::os::raw::c_char,
) {
    ffi_entry!({
        if v.is_null() || s.is_null() {
            return;
        }
        // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
        let bytes: &[u8] = unsafe { crate::c_abi::string::gos_str_arg_bytes(s) };
        if bytes.is_empty() {
            return;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let vec = unsafe { &mut *v };
        let added = bytes.len() as i64;
        let need = vec.len.saturating_add(added);
        // SAFETY: `vec` is this shim's live `Vec`, not otherwise accessed during the call.
        unsafe { vec_reserve_as_pushed(vec, need) };
        let stride = vec.elem_bytes as usize;
        // SAFETY: the reserve above made room for `added` more elements past `len`.
        let base = unsafe { vec.ptr.add((vec.len as usize) * stride) };
        if stride == 1 {
            // SAFETY: `base` has room for `bytes.len()` bytes.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), base, bytes.len()) };
        } else {
            for (i, &b) in bytes.iter().enumerate() {
                let word = u64::from(b).to_le_bytes();
                // SAFETY: `base` has room for `bytes.len()` elements of `stride` bytes.
                unsafe {
                    crate::c_abi::string::copy_small_bytes(
                        word.as_ptr(),
                        base.add(i * stride),
                        stride.min(8),
                    );
                }
            }
        }
        vec.len = need;
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_push(v: *mut GosVec, elem: *const u8) {
    ffi_entry!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        // SAFETY: forwarded from the caller.
        unsafe { vec_push_elem(v, elem, PushedChildren::Shared) };
    });
}

/// [`gos_rt_vec_push`] onto a vector known to hold its buffer alone, as in a
/// loop compiled code gave the vector its own buffer ahead of, where nothing
/// shares the vector again.
///
/// # Safety
///
/// As [`gos_rt_vec_push`]; `v` is null or holds its buffer alone.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_push_owned(v: *mut GosVec, elem: *const u8) {
    // SAFETY: forwarded from the caller.
    ffi_entry!({ unsafe { vec_push_elem(v, elem, PushedChildren::Shared) } });
}

/// [`gos_rt_vec_push`] of an aggregate whose source gives its children up:
/// the vector's copy keeps the shares the source held rather than taking
/// shares of its own, and compiled code nulls the source's child fields.
///
/// # Safety
///
/// As [`gos_rt_vec_push`]; every child `elem` names is a share the caller
/// hands over and no longer releases.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_push_take(v: *mut GosVec, elem: *const u8) {
    ffi_entry!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        // SAFETY: forwarded from the caller.
        unsafe { vec_push_elem(v, elem, PushedChildren::Taken) };
    });
}

/// What a push does with the children of an aggregate element.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PushedChildren {
    /// Adds a reference to each. The source keeps its own.
    Shared,
    /// Takes over the source's references.
    Taken,
    /// Copies each mutable child, for an element copied from another vector.
    Copied,
}

/// The push both entries share, once the vector holds its buffer alone.
///
/// # Safety
///
/// `v` is null or a live `Vec` holding its buffer alone; `elem` is null or
/// points at one element of its width. With [`PushedChildren::Taken`], the
/// children `elem` names are shares the caller hands to the vector.
#[allow(
    clippy::inline_always,
    reason = "a push is the commonest runtime call; each entry stays one frame, \
              which LLVM's heuristic leaves out of the checking entry"
)]
#[inline(always)]
unsafe fn vec_push_elem(v: *mut GosVec, elem: *const u8, children: PushedChildren) {
    if v.is_null() || elem.is_null() {
        return;
    }
    // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
    let vec = unsafe { &mut *v };
    // A push changes no element a borrowed iterator has read, and its new
    // length is what that iterator checks; only a shrink can bring the
    // length back, and every shrink counts a mutation.
    if vec.len == vec.cap {
        // Grow geometrically (cap -> max(4, cap*2)).
        // SAFETY: `vec` is this shim's live `Vec`, not otherwise accessed during the call.
        unsafe { vec_reserve_to(vec, vec.len.saturating_add(1), Reserve::Geometric) };
    }
    // STRING / VEC / MAP elements are pointer-sized and transferred by
    // reference: the drop pass retains the inbound value at the push site
    // and `gos_rt_vec_free` releases each one through its `elem_kind`
    // deep-free, so the container owns the element exactly once.
    // `gos_rt_str_free` tag-checks each pointer at deep-free, so a stored
    // `.rodata` literal or region string is skipped.
    // SAFETY: `len < cap` after the reserve above, so the slot lies inside the buffer.
    let dst = unsafe { vec.ptr.add((vec.len as usize) * (vec.elem_bytes as usize)) };
    if vec.elem_bytes as usize == 8
        && matches!(
            vec.elem_kind,
            vec_elem_kind::STRING
                | vec_elem_kind::VEC
                | vec_elem_kind::MAP
                | vec_elem_kind::ERROR
                | vec_elem_kind::RC_ENUM
                | vec_elem_kind::WEAK
        )
    {
        // SAFETY: `elem` is this shim's element argument of the vec's width (C-ABI contract).
        let child = unsafe { elem.cast::<*mut u8>().read_unaligned() };
        let _ = child.expose_provenance();
        // SAFETY: `dst` is the free slot past the length.
        unsafe { dst.cast::<*mut u8>().write_unaligned(child) };
    } else {
        // SAFETY: `elem` is this shim's element argument of the vec's width, and `dst` the
        // free slot past the length (C-ABI contract).
        unsafe {
            crate::c_abi::string::copy_small_bytes(elem, dst, vec.elem_bytes as usize);
        }
    }
    vec.len += 1;
    // A guarded aggregate element shares its copy-blob children with
    // the source slots (which keep their own shares and release them
    // when the source dies); the vec's copy must hold its own.
    if vec.elem_kind == vec_elem_kind::AGGR_GUARDED && children != PushedChildren::Taken {
        // SAFETY: `v` is this shim's argument, as `vec_elem_meta` requires (C-ABI contract).
        let meta = unsafe { vec_elem_meta(std::ptr::from_mut(vec)) };
        if !meta.is_null() {
            // SAFETY: `dst` is the new element, laid out as `meta` describes.
            unsafe { crate::c_abi::rc::gos_rt_aggr_retain_children(dst, meta) };
        }
    }
    // Same sharing contract for owned-slot-children vecs: the source
    // slot keeps its share, the vec's copy holds its own.
    if vec.elem_kind == vec_elem_kind::AGGR_OWNED {
        match children {
            // SAFETY: `v` is live, and `dst` the new element laid out as its slot children
            // describe.
            PushedChildren::Shared => unsafe {
                vec_retain_slot_children(std::ptr::from_mut(vec), dst);
            },
            PushedChildren::Taken => {}
            PushedChildren::Copied => {
                if let Some(layout) = vec_slot_children(vec) {
                    // SAFETY: as for a shared push.
                    unsafe { copy_slot_children(layout, dst) };
                }
            }
        }
    } else if vec_is_region(vec) {
        let vecs = if children == PushedChildren::Copied {
            SlotVecs::Copied
        } else {
            SlotVecs::Held
        };
        // SAFETY: `v` is a live region vec, and `dst` its new element.
        unsafe { hold_slot_children(std::ptr::from_mut(vec), dst, vecs) };
        // A region's hold is the copy's own share, so the shares handed over
        // are given back here, unless a guarded copy already kept them.
        if children == PushedChildren::Taken && vec.elem_kind != vec_elem_kind::AGGR_GUARDED {
            // SAFETY: `elem` is the caller's element, laid out as `v`'s slot children describe.
            unsafe { vec_release_slot_children(std::ptr::from_mut(vec), elem) };
        }
    }
}

/// Whether [`vec_release_elem_at`] releases nothing for any element of `vec`,
/// so a run of its elements is dropped without visiting each one.
fn vec_elems_release_nothing(vec: &GosVec) -> bool {
    match vec.elem_kind {
        vec_elem_kind::AGGR_GUARDED | vec_elem_kind::AGGR_OWNED => false,
        vec_elem_kind::STRING
        | vec_elem_kind::VEC
        | vec_elem_kind::MAP
        | vec_elem_kind::RC_ENUM
        | vec_elem_kind::WEAK
        | vec_elem_kind::JSON => vec.elem_bytes as usize != 8,
        _ => true,
    }
}

unsafe fn vec_release_elem_at(v: *mut GosVec, idx: i64) {
    if v.is_null() || idx < 0 {
        return;
    }
    // SAFETY: `v` is non-null (checked above), and this `unsafe fn`'s caller passes a live `Vec`.
    let vec = unsafe { &*v };
    if vec.ptr.is_null() || idx >= vec.len {
        return;
    }
    let stride = vec.elem_bytes as usize;
    if stride == 0 {
        return;
    }
    // SAFETY: this `unsafe fn`'s caller passes `idx` below the vec's length.
    let slot = unsafe { vec.ptr.add((idx as usize) * stride) };
    if vec.elem_kind == vec_elem_kind::AGGR_GUARDED {
        // SAFETY: `vec` is a live `Vec` (a reference).
        let meta = unsafe { vec_elem_meta(vec) };
        if !meta.is_null() {
            // SAFETY: `slot` is the element, laid out as `meta` describes.
            unsafe { crate::c_abi::rc::gos_rt_aggr_release_children(slot, meta) };
        }
        return;
    }
    if vec.elem_kind == vec_elem_kind::AGGR_OWNED {
        // SAFETY: `slot` is the element, laid out as the vec's slot children describe.
        unsafe { vec_release_slot_children(vec, slot) };
        return;
    }
    if vec.elem_bytes as usize != 8 {
        return;
    }
    // SAFETY: `slot` is an 8-byte element.
    let raw = unsafe { slot_read_word(slot) }.expose_provenance();
    if raw == 0 {
        return;
    }
    let ptr: *mut u8 = std::ptr::with_exposed_provenance_mut(raw);
    // SAFETY: a non-null element holds the share of the kind the vec's element kind names, given
    // back here.
    unsafe {
        match vec.elem_kind {
            vec_elem_kind::STRING => crate::c_abi::string::gos_rt_str_free_typed(ptr.cast()),
            vec_elem_kind::VEC => crate::c_abi::map::gos_rt_vec_free(ptr.cast()),
            vec_elem_kind::MAP => {
                kind_ops::free(Kind::Map, ptr.cast());
            }
            vec_elem_kind::RC_ENUM => crate::c_abi::rc::gos_rt_rc_release(ptr),
            vec_elem_kind::WEAK => crate::c_abi::rc::gos_rt_rc_weak_release(ptr),
            vec_elem_kind::JSON => {
                kind_ops::free(Kind::Json, ptr.cast());
            }
            _ => {}
        }
    }
}

/// Appends a copy of `src[idx]` to `dst`. Strings and heap nodes are shared by
/// adding a reference. Nested vectors, maps, and sets are copied, so writing
/// one element never changes the other.
/// Works for any element type. If `dst` has no element layout yet, it gets the
/// one from `src`. Returns false, leaving `dst` unchanged, if there is no such
/// element.
pub(crate) unsafe fn vec_push_elem_from(dst: *mut GosVec, src: *const GosVec, idx: i64) -> bool {
    if dst.is_null() || src.is_null() {
        return false;
    }
    // SAFETY: `src` is non-null (checked above), and this `unsafe fn`'s caller passes a live
    // `Vec`.
    let src_ref = unsafe { &*src };
    let stride = src_ref.elem_bytes as usize;
    if stride == 0 || src_ref.ptr.is_null() || idx < 0 || idx >= src_ref.len {
        return false;
    }
    // SAFETY: `dst` is a live vec this call writes (caller).
    unsafe {
        vec_unshare(dst);
        vec_take_element_layout(dst, src);
    }
    if stride == 8 && elem_kind_is_handle_word(src_ref.elem_kind) {
        // SAFETY: `idx` is below `src`'s length (checked above).
        let word = unsafe { vec_elem_copied_word(src_ref, idx) };
        // SAFETY: `dst` is live and holds its buffer alone; the word is one element whose
        // share `dst` takes over.
        unsafe { vec_push_elem(dst, (&raw const word).cast(), PushedChildren::Taken) };
        return true;
    }
    // SAFETY: `idx` is below `src`'s length (checked above).
    let elem = unsafe { src_ref.ptr.add((idx as usize) * stride) };
    // SAFETY: this `unsafe fn`'s caller passes `dst` a live vec of `src`'s width, and `elem` is
    // one element.
    unsafe { vec_push_elem(dst, elem, PushedChildren::Copied) };
    true
}

/// Whether an 8-byte element of `kind` is a pointer the vector owns.
const fn elem_kind_is_handle_word(kind: u8) -> bool {
    matches!(
        kind,
        vec_elem_kind::STRING
            | vec_elem_kind::VEC
            | vec_elem_kind::MAP
            | vec_elem_kind::ERROR
            | vec_elem_kind::RC_ENUM
            | vec_elem_kind::WEAK
            | vec_elem_kind::JSON
    )
}

/// A copy of element `idx` of `v`, whose elements are pointers.
///
/// # Safety
/// `idx` is below `v`'s length and `v`'s elements are 8-byte handles.
unsafe fn vec_elem_copied_word(v: &GosVec, idx: i64) -> *mut u8 {
    // SAFETY: `idx` is below the vec's length, and the element holds a live value of the kind
    // the vec names (caller).
    unsafe { handle_word_copy(v.elem_kind, slot_read_word(v.ptr.add((idx as usize) * 8))) }
}

/// A copy of `child`. Adds a reference to a string or heap node, and copies a
/// vector, map, or JSON handle.
///
/// # Safety
/// `child` is null or a live value of the kind `kind` names.
unsafe fn handle_word_copy(kind: u8, child: *mut u8) -> *mut u8 {
    if child.is_null() {
        return child;
    }
    // SAFETY: `child` is a live value of the kind named (caller).
    unsafe {
        match kind {
            vec_elem_kind::VEC => return crate::c_abi::gos_rt_vec_clone(child.cast()).cast(),
            vec_elem_kind::MAP => return kind_ops::clone(Kind::Map, child.cast()),
            vec_elem_kind::JSON => return kind_ops::clone(Kind::Json, child.cast()),
            vec_elem_kind::STRING => crate::c_abi::string::gos_rt_str_retain(child.cast()),
            vec_elem_kind::WEAK => crate::c_abi::rc::gos_rt_rc_weak_retain(child),
            _ => crate::c_abi::rc::gos_rt_rc_retain(child),
        }
    }
    child
}

/// Copies the element layout of `src` to `dst` if `dst` has none. `dst` must
/// have the same element kind, or be empty with no kind set.
///
/// # Safety
/// `dst` and `src` are live vecs.
unsafe fn vec_take_element_layout(dst: *mut GosVec, src: *const GosVec) {
    // SAFETY: `src` is live (caller).
    let from = unsafe { &*src };
    // SAFETY: `dst` is live (caller); the borrow ends before it is written.
    let (kind, region, empty) =
        unsafe { ((*dst).elem_kind, vec_is_region(&*dst), (*dst).len == 0) };
    let takes = kind == from.elem_kind || (empty && kind == vec_elem_kind::PRIMITIVE);
    if from.elem_kind == vec_elem_kind::AGGR_GUARDED {
        // SAFETY: `src` is live (caller).
        let meta = unsafe { vec_elem_meta(src) };
        // SAFETY: `dst` is live (caller).
        if takes && !meta.is_null() && unsafe { vec_elem_meta(dst) }.is_null() {
            // SAFETY: `dst` is live, and `meta` describes `src`'s elements, which `dst` copies.
            unsafe { gos_rt_vec_set_elem_meta(dst, meta) };
        }
        return;
    }
    // SAFETY: `dst` is live (caller).
    if vec_slot_children(from).is_none() || vec_slot_children(unsafe { &*dst }).is_some() {
        return;
    }
    let layout = from.side.layout();
    if region {
        // SAFETY: `dst` is live (caller).
        record_region_slot_layout(unsafe { &*dst }, layout);
    } else if takes {
        // SAFETY: `dst` is live and `layout` the static blob `src` names.
        unsafe { vec_own_slot_layout(dst, layout) };
    }
}

/// True when `a[i]` and `b[j]` hold the same bytes at the shared element
/// stride. Both vectors must carry the same element width.
///
/// Reached from the sequence shims, which are native-only.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) unsafe fn vec_elem_bytes_eq(a: *const GosVec, i: i64, b: *const GosVec, j: i64) -> bool {
    if a.is_null() || b.is_null() {
        return false;
    }
    // SAFETY: `a` and `b` are non-null (checked above) and, per this `unsafe fn`'s caller, live
    // vecs.
    let (av, bv) = unsafe { (&*a, &*b) };
    let stride = av.elem_bytes as usize;
    if stride == 0 || stride != bv.elem_bytes as usize {
        return false;
    }
    if av.ptr.is_null() || bv.ptr.is_null() || i < 0 || j < 0 || i >= av.len || j >= bv.len {
        return false;
    }
    // SAFETY: `i` is below `a`'s length (checked above).
    let pa = unsafe { av.ptr.add((i as usize) * stride) };
    // SAFETY: `j` is below `b`'s length (checked above).
    let pb = unsafe { bv.ptr.add((j as usize) * stride) };
    // SAFETY: `pa` and `pb` each address one `stride`-byte element.
    unsafe { std::slice::from_raw_parts(pa, stride) == std::slice::from_raw_parts(pb, stride) }
}

/// A copy of element `idx` of `v`, whose elements are one word wide. A map is
/// returned without copying, because the caller copies it.
///
/// # Safety
///
/// `v` is a live `Vec` and `idx` is below its length.
pub(crate) unsafe fn vec_elem_owned_word(v: *const GosVec, idx: i64) -> i64 {
    // SAFETY: `v` is live and `idx` below its length (contract).
    unsafe {
        let vec = &*v;
        if vec.elem_bytes == 8
            && vec.elem_kind != vec_elem_kind::MAP
            && elem_kind_is_handle_word(vec.elem_kind)
        {
            return vec_elem_copied_word(vec, idx).expose_provenance() as i64;
        }
        vec_elem_load_i64(vec, idx)
    }
}

/// Copies the children of the element at `slot`, a raw copy of an element that
/// will be stored in `v`.
///
/// # Safety
///
/// `v` is a live `Vec` and `slot` one element of its width, laid out as its
/// elements are.
unsafe fn vec_own_copied_slot(v: &GosVec, slot: *mut u8) {
    if v.elem_bytes == 8 && elem_kind_is_handle_word(v.elem_kind) {
        // SAFETY: `slot` is one handle word (caller).
        unsafe { slot_write_word(slot, handle_word_copy(v.elem_kind, slot_read_word(slot))) };
        return;
    }
    if v.elem_kind == vec_elem_kind::AGGR_GUARDED {
        // SAFETY: `v` is live; a null meta names no child.
        unsafe { crate::c_abi::rc::gos_rt_aggr_retain_children(slot, vec_elem_meta(v)) };
    }
    let Some(children) = vec_slot_children(v) else {
        return;
    };
    if vec_is_region(v) {
        // SAFETY: `v` is a live region vec, and `slot` is laid out as its elements are.
        unsafe { hold_slot_children(v, slot, SlotVecs::Copied) };
    } else {
        // SAFETY: `slot` is laid out as `children` describe (caller).
        unsafe { copy_slot_children(children, slot) };
    }
}

/// Copies every nested vector in `v` that something else also holds. The
/// elements of `v` were moved from counted copies of `source`'s elements, so
/// they already hold a reference to each child.
///
/// # Safety
///
/// `v` and `source` are live vecs whose elements share one layout.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) unsafe fn vec_own_moved_elements(source: *const GosVec, v: *mut GosVec) {
    // SAFETY: both are live (caller).
    let (src, vec) = unsafe { (&*source, &*v) };
    let Some(children) = vec_slot_children(src) else {
        return;
    };
    let stride = vec.elem_bytes as usize;
    if vec_is_region(vec) || stride == 0 || vec.ptr.is_null() || vec.elem_bytes != src.elem_bytes {
        return;
    }
    for i in 0..vec.len.max(0) as usize {
        // SAFETY: element `i` lies below `v`'s length, laid out as `children` describe, and
        // holds a share of each child it names.
        unsafe {
            visit_slot_child_words(vec.ptr.add(i * stride), children, |word, child, kind| {
                if kind == vec_elem_kind::VEC {
                    let own = crate::c_abi::string::gos_rt_vec_own_field(child.cast());
                    crate::c_abi::map::gos_rt_vec_free(child.cast());
                    slot_write_word(word, own.cast());
                }
            });
        }
    }
}

/// `v.clear()` - drop all live elements and keep capacity.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_clear(v: *mut GosVec) {
    ffi_entry!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        if v.is_null() {
            return;
        }
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let len = unsafe { (*v).len.max(0) };
        // SAFETY: `v` is non-null (checked above) and this shim's live `Vec` argument, not
        // otherwise accessed during the call (C-ABI contract).
        unsafe { bump_vec_mutation_generation(&mut *v) };
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        if !vec_elems_release_nothing(unsafe { &*v }) {
            for idx in 0..len {
                // SAFETY: `idx` is below the vec's length.
                unsafe { vec_release_elem_at(v, idx) };
            }
        }
        // SAFETY: `v` is non-null (checked above) and this shim's live `Vec` argument, not
        // otherwise accessed during the call (C-ABI contract).
        unsafe {
            (*v).len = 0;
        }
    });
}

/// `v.truncate(n)` - drop elements at indices `n..len`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_vec_truncate(v: *mut GosVec, len: i64) {
    ffi_entry_passthrough!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        if v.is_null() {
            return;
        }
        if len < 0 {
            crate::c_abi::panic::panic_text("truncate: length must be non-negative");
        }
        let new_len = len;
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        let old_len = unsafe { (*v).len.max(0) };
        if new_len >= old_len {
            return;
        }
        // SAFETY: `v` is non-null (checked above) and this shim's live `Vec` argument, not
        // otherwise accessed during the call (C-ABI contract).
        unsafe { bump_vec_mutation_generation(&mut *v) };
        // SAFETY: `v` is a handle from compiled code, checked non-null above and live for the whole call.
        if !vec_elems_release_nothing(unsafe { &*v }) {
            for idx in new_len..old_len {
                // SAFETY: `idx` is below the old length.
                unsafe { vec_release_elem_at(v, idx) };
            }
        }
        // SAFETY: `v` is non-null (checked above) and this shim's live `Vec` argument, not
        // otherwise accessed during the call (C-ABI contract).
        unsafe {
            (*v).len = new_len;
        }
    });
}

/// `*dst = src` through a `&mut Vec<T>`: the header every holder of the
/// reference names keeps its identity and takes a copy of `src`'s elements,
/// sharing each the way `gos_rt_vec_clone` does, after releasing the
/// elements it held.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_assign(dst: *mut GosVec, src: *const GosVec) {
    ffi_entry!({
        // SAFETY: `dst` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(dst) };
        if dst.is_null() || src.is_null() || std::ptr::addr_eq(dst.cast_const(), src) {
            return;
        }
        // SAFETY: `dst` is this shim's argument, live for the call (C-ABI contract); non-null,
        // checked above.
        unsafe { gos_rt_vec_clear(dst) };
        // SAFETY: `src` is a handle from compiled code, checked non-null above and live for the whole call.
        let s = unsafe { &*src };
        let len = s.len.max(0);
        let stride = s.elem_bytes as usize;
        {
            // SAFETY: `dst` is a handle from compiled code, checked non-null above and live for the whole call.
            let d = unsafe { &mut *dst };
            // The emptied buffer holds bytes, so a new slot width recounts
            // its capacity rather than reallocating it. A standalone buffer
            // is freed by `cap * elem_bytes`, so it is kept only when the new
            // width divides it exactly; otherwise it is handed back and the
            // reserve below allocates one of the new width.
            if d.elem_bytes != s.elem_bytes {
                let bytes = d.cap.max(0) as usize * d.elem_bytes as usize;
                if vec_is_split(d) && (stride == 0 || !bytes.is_multiple_of(stride)) {
                    // SAFETY: a split buffer is the standalone block
                    // `alloc_vec_buffer(bytes)` made, emptied above and
                    // referenced only by `d`, whose pointer is cleared next.
                    unsafe { free_vec_buffer(d.ptr.as_ptr(), bytes) };
                    d.ptr = SyncRawPtr::NULL;
                    d.cap = 0;
                    *d.region_flag.get_mut() &= !VEC_SPLIT_FLAG;
                } else {
                    d.cap = bytes.checked_div(stride).unwrap_or(0) as i64;
                }
                d.elem_bytes = s.elem_bytes;
            }
            d.elem_kind = s.elem_kind;
            // SAFETY: `d` is the non-null destination, not otherwise accessed during the call
            // (C-ABI contract).
            unsafe { vec_reserve_to(d, len, Reserve::Exact) };
        }
        if len > 0 && stride > 0 && !s.ptr.is_null() {
            // SAFETY: the destination holds room for `len` elements of `stride` bytes, and the
            // source `len` elements; they are distinct vecs.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    s.ptr.as_ptr(),
                    (*dst).ptr.as_ptr(),
                    len as usize * stride,
                );
            }
        }
        // SAFETY: `dst` is a handle from compiled code, checked non-null above and live for the whole call.
        unsafe { (*dst).len = len };
        // SAFETY: `dst` holds raw copies of `src`'s elements.
        unsafe { vec_adopt_element_shares(src, dst) };
    });
}

/// Rewrites a vector of tuples a runtime shim built one word per element into
/// the packed layout `desc` (a [`gossamer_abi::DESC_PACKED`] descriptor of
/// scalar leaves, in element order) gives the tuple type. The header keeps its
/// identity. A vector already at the packed width is left alone.
///
/// # Safety
/// `v` is null or a live, unshared `Vec` of the tuple type `desc` describes,
/// and `desc` addresses a compiler-emitted descriptor.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_pack_tuples(v: *mut GosVec, desc: *const u8) {
    ffi_entry!({
        if v.is_null() || desc.is_null() {
            return;
        }
        // SAFETY: `desc` addresses a `DESC_PACKED` descriptor: its tag, word
        // count, leaf count, then three bytes per leaf (contract).
        let (words, leaves) = unsafe { (usize::from(*desc.add(1)), usize::from(*desc.add(2))) };
        let word_layout = leaves * 8;
        // SAFETY: `v` is non-null (checked above) and live (contract).
        let src = unsafe { &*v };
        if src.elem_bytes as usize != word_layout {
            return;
        }
        let layout: Vec<(usize, usize)> = (0..leaves)
            .map(|leaf| {
                // SAFETY: leaf `leaf`'s three bytes lie inside the descriptor (contract).
                let (lo, hi, kind) = unsafe {
                    let at = desc.add(3 + leaf * 3);
                    (*at, *at.add(1), *at.add(2))
                };
                (
                    usize::from(u16::from_le_bytes([lo, hi])),
                    packed_leaf_width(kind),
                )
            })
            .collect();
        let end = layout
            .iter()
            .map(|(offset, width)| offset + width)
            .max()
            .unwrap_or(0);
        let packed = gossamer_abi::packed_elem_stride(
            u32::try_from(end).unwrap_or(u32::MAX),
            u32::try_from(words).unwrap_or(u32::MAX),
        ) as usize;
        if packed == word_layout {
            return;
        }
        let len = src.len.max(0);
        let kind = if packed <= 8 {
            vec_elem_kind::AGGR_FLAT
        } else {
            vec_elem_kind::PRIMITIVE
        };
        let out = alloc_vec_with_capacity(packed as u32, kind, len);
        let mut elem = vec![0u8; packed];
        for i in 0..len as usize {
            elem.fill(0);
            // SAFETY: `i` is below the vec's length, so its `word_layout` bytes lie inside
            // the buffer.
            let base = unsafe { src.ptr.as_ptr().add(i * word_layout) };
            for (leaf, &(offset, width)) in layout.iter().enumerate() {
                // SAFETY: leaf `leaf` is word `leaf` of the element at `base`.
                let word = unsafe { base.add(leaf * 8).cast::<i64>().read_unaligned() };
                elem[offset..offset + width].copy_from_slice(&word.to_le_bytes()[..width]);
            }
            // SAFETY: `out` is the live vec made above, of element width `packed`.
            unsafe { gos_rt_vec_push(out, elem.as_ptr()) };
        }
        // SAFETY: `v` and `out` are live and distinct; `out`'s scalar elements carry no
        // shares, and nothing else holds `out`.
        unsafe {
            gos_rt_vec_assign(v, out);
            gos_rt_vec_free(out);
        }
    });
}

/// Bytes a [`gossamer_abi::packed_leaf`] kind occupies.
fn packed_leaf_width(kind: u8) -> usize {
    use gossamer_abi::packed_leaf;
    match kind {
        packed_leaf::I8 | packed_leaf::U8 | packed_leaf::BOOL => 1,
        packed_leaf::I16 | packed_leaf::U16 => 2,
        packed_leaf::I32 | packed_leaf::U32 | packed_leaf::CHAR => 4,
        _ => 8,
    }
}

/// `v.extend(xs)` / `v.extend_from_slice(xs)` / `v.append(xs)`.
///
/// Copies elements from `src` into `dst`. Pointer-bearing elements are retained
/// when the runtime has a retain protocol; map/error element vecs are left
/// unchanged rather than shallow-copied unsafely.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_vec_extend(dst: *mut GosVec, src: *const GosVec) {
    ffi_entry!({
        // SAFETY: `dst` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(dst) };
        if dst.is_null() || src.is_null() {
            return;
        }
        if std::ptr::addr_eq(dst.cast_const(), src) {
            // SAFETY: `src` is this shim's argument, live for the call (C-ABI contract) or null,
            // which `gos_rt_vec_clone` accepts.
            let snapshot = unsafe { crate::c_abi::gos_rt_vec_clone(src) };
            if snapshot.is_null() {
                return;
            }
            // SAFETY: `dst` is live and `snapshot` a live copy of `src`.
            unsafe { gos_rt_vec_extend(dst, snapshot) };
            // SAFETY: `snapshot` is the copy made above, owned here.
            unsafe { crate::c_abi::map::gos_rt_vec_free(snapshot) };
            return;
        }
        // SAFETY: `src` is a handle from compiled code, checked non-null above and live for the whole call.
        let src_ref = unsafe { &*src };
        // SAFETY: `dst` is a handle from compiled code, checked non-null above and live for the whole call.
        let dst_ref = unsafe { &*dst };
        let scalar = |kind: u8| {
            matches!(
                kind,
                vec_elem_kind::PRIMITIVE | vec_elem_kind::SIGNED | vec_elem_kind::F32
            )
        };
        if scalar(src_ref.elem_kind)
            && scalar(dst_ref.elem_kind)
            && src_ref.elem_bytes != dst_ref.elem_bytes
        {
            // One vector holds its scalars packed and the other as words:
            // each value moves across at the width `dst` stores.
            for idx in 0..src_ref.len.max(0) {
                // SAFETY: `idx` is below `src`'s length.
                let value = unsafe { vec_elem_load_i64(src_ref, idx) };
                // SAFETY: `dst` is a live vec (C-ABI contract), not `src` (checked above).
                unsafe { gos_rt_vec_push_i64(dst, value) };
            }
            return;
        }
        if src_ref.elem_bytes != dst_ref.elem_bytes
            || (src_ref.elem_kind != dst_ref.elem_kind
                && !(scalar(src_ref.elem_kind) && scalar(dst_ref.elem_kind)))
        {
            return;
        }
        let len = src_ref.len.max(0);
        let stride = src_ref.elem_bytes as usize;
        if stride == 0 || src_ref.ptr.is_null() {
            return;
        }
        // Flat elements own no heap children, so one copy of the block leaves
        // `dst` exactly as a push per element would.
        if matches!(
            src_ref.elem_kind,
            vec_elem_kind::PRIMITIVE
                | vec_elem_kind::SIGNED
                | vec_elem_kind::F32
                | vec_elem_kind::AGGR_FLAT
        ) {
            if len == 0 {
                return;
            }
            // SAFETY: `dst` is a handle from compiled code, checked non-null above and live for the whole call.
            let dst_mut = unsafe { &mut *dst };
            let need = dst_mut.len.saturating_add(len);
            // SAFETY: `dst_mut` is this shim's live destination, not otherwise accessed during
            // the call.
            unsafe { vec_reserve_as_pushed(dst_mut, need) };
            // SAFETY: the reserve above made room for `len` elements past the destination's
            // length.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    src_ref.ptr.as_ptr(),
                    dst_mut.ptr.add((dst_mut.len as usize) * stride),
                    (len as usize) * stride,
                );
            }
            dst_mut.len = need;
            return;
        }
        for idx in 0..len {
            // SAFETY: `src` and `dst` are live vecs of one element shape (checked above).
            unsafe { vec_push_elem_from(dst, src, idx) };
        }
    });
}

/// Maps a `gos_main` return value to a process exit code. A
/// `Result`-returning `main` yields its discriminant (`0` = `Ok`,
/// `1` = `Err`) in the low word; a unit or integer `main` yields its
/// value directly - both are the exit code. Also blocks until every
/// outstanding goroutine has settled so their stdout reaches the user
/// before the process exits.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_main_exit_code(raw: i64) -> i32 {
    ffi_entry!({
        // Drain goroutines spawned via `go expr` before exiting:
        // `live_goroutines` is incremented at spawn admission, so a
        // fast `go expr; return` main observes its goroutine here, and
        // a body that finished has already written into the buffered
        // stdout the flush below drains. Skips (and does not boot) the
        // scheduler when the program never used it.
        // Flush before the root cohort reports: stdout is buffered here
        // and stderr is not, so a report printed first would appear
        // ahead of output the program had already written.
        gos_rt_flush_stdout();
        // The root cohort joins what `main` spawned, and reports any
        // failure nothing observed, before the drain below.
        crate::c_abi::cohort::close_root();
        crate::sched_global::drain_goroutines_for_exit();
        crate::c_abi::exit_hooks::run_exit_hooks();
        crate::c_abi::exit_hooks::release_program_storage();
        // Flush any buffered stdout that workers wrote so it
        // reaches the user before the process exits.
        gos_rt_flush_stdout();
        crate::c_abi::rc::report_live_at_exit();
        crate::stack_guard::release_stack_guard();
        raw as i32
    })
}

/// Entry-point exit handler for a `main` that returns a `Result`, given its
/// unpacked discriminant and payload word (the native `@main` shim truncates
/// the packed i128 to two i64s to avoid the i128 C-ABI). Drains goroutines and
/// flushes stdout, then: `Ok` (disc 0) exits 0; `Err` additionally renders the
/// error's Display (colon-joined cause chain) to stderr before exiting 1 - so a
/// propagated entry-point error is reported instead of silently dropped,
/// matching the VM tier.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_main_exit_code_err(disc: i64, payload: i64) -> i32 {
    ffi_entry!({
        gos_rt_flush_stdout();
        crate::c_abi::cohort::close_root();
        crate::sched_global::drain_goroutines_for_exit();
        crate::c_abi::exit_hooks::run_exit_hooks();
        crate::c_abi::exit_hooks::release_program_storage();
        gos_rt_flush_stdout();
        crate::c_abi::rc::report_live_at_exit();
        crate::stack_guard::release_stack_guard();
        if disc == 0 {
            return 0;
        }
        if payload != 0 {
            // SAFETY: a non-zero `payload` is this shim's live error argument (C-ABI contract).
            let msg = unsafe { crate::c_abi::gos_rt_error_display(payload as *const _) };
            if !msg.is_null() {
                // SAFETY: `msg` is the fresh non-null rendering, owned here.
                unsafe {
                    crate::c_abi::gos_rt_eprintln(msg);
                    crate::c_abi::gos_rt_str_free(msg);
                }
            }
        }
        1
    })
}

/// `v.copy_within(src, dest, len)` - move `len` elements from `src` to
/// `dest` inside one Vec.
///
/// The source and destination ranges may overlap, which is the whole
/// reason the operation exists: a page defragment shifts a region over
/// itself. The bytes are staged through a temporary so an overlapping
/// move reads the original contents, and every element the destination
/// range drops is released before the copy lands on it.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_vec_copy_within(
    v: *mut GosVec,
    src: i64,
    dest: i64,
    len: i64,
) {
    ffi_entry_passthrough!({
        // SAFETY: `v` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(v) };
        if v.is_null() {
            crate::c_abi::panic::panic_text("copy_within: null vector");
        }
        // SAFETY: `v` is non-null (checked above) and this shim's live `Vec` argument (C-ABI
        // contract).
        let vec_len = unsafe { (*v).len.max(0) };
        if src < 0 || dest < 0 || len < 0 || src + len > vec_len || dest + len > vec_len {
            crate::c_abi::panic::panic_text("copy_within: range outside the vector");
        }
        if len == 0 || src == dest {
            return;
        }
        // SAFETY: `v` is non-null (checked above) and this shim's live `Vec` argument (C-ABI
        // contract).
        let stride = unsafe { (*v).elem_bytes } as usize;
        // SAFETY: `v` is non-null (checked above) and this shim's live `Vec` argument (C-ABI
        // contract).
        let base = unsafe { (*v).ptr };
        if stride == 0 || base.is_null() {
            return;
        }
        let span = (len as usize) * stride;
        let mut staged = vec![0u8; span];
        // SAFETY: the source range `src..src + len` lies inside the buffer (checked above), and
        // `staged` holds `span` bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(
                base.add((src as usize) * stride),
                staged.as_mut_ptr(),
                span,
            );
        }
        for slot in staged.chunks_exact_mut(stride) {
            // SAFETY: `v` is live, and `slot` a raw copy of one of its elements.
            unsafe { vec_own_copied_slot(&*v, slot.as_mut_ptr()) };
        }
        // SAFETY: `v` is non-null (checked above) and this shim's live `Vec` argument (C-ABI
        // contract).
        if !vec_elems_release_nothing(unsafe { &*v }) {
            for offset in 0..len {
                // SAFETY: `dest + offset` is below the vec's length (checked above).
                unsafe { vec_release_elem_at(v, dest + offset) };
            }
        }
        // SAFETY: the destination range `dest..dest + len` lies inside the buffer (checked
        // above), and `staged` holds `span` bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(
                staged.as_ptr(),
                base.add((dest as usize) * stride),
                span,
            );
        }
    });
}

/// `dst.copy_from_slice(src)` - overwrite every element of `dst` with the
/// matching element of `src`. Both sequences must have the same length,
/// exactly as the operation reads.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_vec_copy_from_slice(dst: *mut GosVec, src: *const GosVec) {
    ffi_entry_passthrough!({
        // SAFETY: `dst` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(dst) };
        if dst.is_null() || src.is_null() {
            crate::c_abi::panic::panic_text("copy_from_slice: null vector");
        }
        if std::ptr::addr_eq(dst.cast_const(), src) {
            return;
        }
        // SAFETY: `dst` is non-null (checked above) and this shim's live destination (C-ABI
        // contract).
        let dst_len = unsafe { (*dst).len.max(0) };
        // SAFETY: `src` is non-null (checked above) and this shim's live source (C-ABI contract).
        let src_len = unsafe { (*src).len.max(0) };
        if dst_len != src_len {
            crate::c_abi::panic::panic_text(
                "copy_from_slice: source and destination differ in length",
            );
        }
        // SAFETY: `dst` is non-null and live (C-ABI contract).
        let stride = unsafe { (*dst).elem_bytes } as usize;
        // SAFETY: `src` is non-null and live (C-ABI contract).
        if unsafe { (*src).elem_bytes } as usize != stride
            // SAFETY: `src` and `dst` are non-null and live (C-ABI contract).
            || unsafe { (*src).elem_kind } != unsafe { (*dst).elem_kind }
        {
            crate::c_abi::panic::panic_text("copy_from_slice: element shapes differ");
        }
        // SAFETY: `src` and `dst` are non-null and live (C-ABI contract).
        let (dst_base, src_base) = unsafe { ((*dst).ptr.as_ptr(), (*src).ptr.as_const_ptr()) };
        if stride == 0 || dst_base.is_null() || src_base.is_null() || dst_len == 0 {
            return;
        }
        // SAFETY: `dst` is non-null and live (C-ABI contract).
        if !vec_elems_release_nothing(unsafe { &*dst }) {
            for idx in 0..dst_len {
                // SAFETY: `idx` is below `dst`'s length.
                unsafe { vec_release_elem_at(dst, idx) };
            }
        }
        // SAFETY: both buffers hold `dst_len` elements of `stride` bytes, and they are distinct
        // vecs (checked above).
        unsafe {
            std::ptr::copy_nonoverlapping(src_base, dst_base, (src_len as usize) * stride);
        }
        for idx in 0..dst_len as usize {
            // SAFETY: `dst` is live, and the element a raw copy of `src`'s, laid out alike.
            unsafe { vec_own_copied_slot(&*dst, dst_base.add(idx * stride)) };
        }
    });
}

/// Decodes a `Vec<(String, String)>` argument: each slot is a 16-byte
/// tuple of `(key, value)` c-string pointers (key at +0, value at +8).
///
/// Lives here rather than beside the HTTP client because the shape is
/// the ABI's, not any one module's: header lists and a child process's
/// environment overrides are the same pairs.
///
/// # Safety
///
/// `headers` is null or a live `Vec` of `(String, String)` tuples.
pub(crate) unsafe fn decode_header_tuple_vec(headers: *const GosVec) -> Vec<(String, String)> {
    let mut header_pairs: Vec<(String, String)> = Vec::new();
    if headers.is_null() {
        return header_pairs;
    }
    // SAFETY: `headers` is non-null (checked above), and this `unsafe fn`'s caller passes a live
    // `Vec`.
    let v = unsafe { &*headers };
    let elem_bytes = v.elem_bytes as usize;
    if elem_bytes == 0 || v.ptr.is_null() {
        return header_pairs;
    }
    // Each slot must hold two 8-byte pointers; a narrower element
    // stride means the vec is not tuple-shaped and reading +8 would
    // run past the slot.
    if elem_bytes < 16 {
        return header_pairs;
    }
    for i in 0..v.len {
        // SAFETY: `i` is below the vec's length, and each element is at least 16 bytes (checked
        // above).
        let slot = unsafe { v.ptr.add((i as usize) * elem_bytes) };
        // Slots hold cstring pointers exposed as integers by the
        // flat-slot ABI; recover provenance before reading the bytes.
        // SAFETY: `slot` addresses the element's key word.
        let key_ptr = unsafe { slot_read_word(slot) }
            .cast_const()
            .cast::<std::os::raw::c_char>();
        // SAFETY: the element's value word is at offset 8.
        let val_ptr = unsafe { slot_read_word(slot.add(8)) }
            .cast_const()
            .cast::<std::os::raw::c_char>();
        let key = if key_ptr.is_null() {
            String::new()
        } else {
            // SAFETY: a non-null key word is a live string body.
            unsafe { crate::c_abi::gos_str_arg_string(key_ptr) }
        };
        let val = if val_ptr.is_null() {
            String::new()
        } else {
            // SAFETY: a non-null value word is a live string body.
            unsafe { crate::c_abi::gos_str_arg_string(val_ptr) }
        };
        header_pairs.push((key, val));
    }
    header_pairs
}

#[cfg(test)]
mod repeat_primitive_tests {
    use super::*;

    #[test]
    fn primitive_repeat_constructs_final_length_and_values() {
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe {
            let zeros = gos_rt_vec_repeat_primitive(8, 1024, 0);
            assert_eq!((*zeros).len, 1024);
            assert_eq!((*zeros).cap, 1024);
            assert_eq!(gos_rt_vec_get_i64(zeros, 0), 0);
            assert_eq!(gos_rt_vec_get_i64(zeros, 1023), 0);
            crate::c_abi::map::gos_rt_vec_free(zeros);

            let bytes = gos_rt_vec_repeat_primitive(1, 4, 0xab);
            assert_eq!((*bytes).len, 4);
            assert_eq!(
                std::slice::from_raw_parts((*bytes).ptr.as_ptr(), 4),
                &[0xab; 4]
            );
            crate::c_abi::map::gos_rt_vec_free(bytes);
        }
    }
}

#[cfg(test)]
mod from_arr_tests {
    use super::*;

    /// Word slots whose low bytes carry `0x10 + i` and whose other bytes are
    /// set, so a packed element that reads past its slot's prefix shows.
    fn slots(len: usize) -> Vec<u64> {
        (0..len as u64)
            .map(|i| 0xa5a5_a5a5_a5a5_0000 | (0x10 + i))
            .collect()
    }

    /// The first `elem_bytes` bytes of each slot, packed.
    fn expected(src: &[u64], elem_bytes: usize) -> Vec<u8> {
        src.iter()
            .flat_map(|w| w.to_ne_bytes()[..elem_bytes].to_vec())
            .collect()
    }

    #[test]
    fn sub_word_elements_take_each_slots_leading_bytes_at_every_length() {
        for elem_bytes in [1usize, 2, 4] {
            for len in [0usize, 1, 7, 8, 9, 16, 23, 1024] {
                let src = slots(len);
                // SAFETY: `src` holds `len` 8-byte slots and stays live for the call; the answer
                // is a fresh vec freed below.
                unsafe {
                    let v = gos_rt_vec_from_arr(
                        elem_bytes as u32,
                        src.as_ptr().cast::<u8>(),
                        len as i64,
                    );
                    assert_eq!((*v).len, len as i64);
                    let got = if len == 0 {
                        Vec::new()
                    } else {
                        std::slice::from_raw_parts((*v).ptr.as_ptr(), len * elem_bytes).to_vec()
                    };
                    assert_eq!(
                        got,
                        expected(&src, elem_bytes),
                        "elem_bytes {elem_bytes} len {len}"
                    );
                    crate::c_abi::map::gos_rt_vec_free(v);
                }
            }
        }
    }
}

#[cfg(test)]
mod unwrap_or_vec_tests {
    use super::*;

    /// A `Vec` with one reference, as the compiler's ownership lowering hands
    /// one to a call.
    fn one_share() -> *mut GosVec {
        gos_rt_vec_new_typed(8, crate::c_abi::vec::vec_elem_kind::PRIMITIVE)
    }

    /// # Safety
    ///
    /// `v` is a live `Vec`.
    unsafe fn shares(v: *mut GosVec) -> u16 {
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        vec_rc_atomic(unsafe { &*v }).load(std::sync::atomic::Ordering::SeqCst)
    }

    #[test]
    fn a_returned_fallback_carries_a_share_for_every_release_the_caller_owes() {
        let fallback = one_share();
        // SAFETY: `fallback` is the live Vec made above.
        let before = unsafe { shares(fallback) };
        // Err: the fallback becomes the answer, so the caller now holds it
        // twice - once as the fallback binding, once as the answer.
        // SAFETY: `fallback` is the live Vec made above.
        let answered = unsafe {
            gos_rt_result_unwrap_or_vec(
                crate::c_abi::result::gos_rt_result_new(1, 0),
                fallback as i64,
            )
        };
        assert_eq!(answered, fallback as i64);
        // SAFETY: `fallback` is the live Vec made above.
        assert_eq!(unsafe { shares(fallback) }, before + 1);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::map::gos_rt_vec_free(fallback) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::map::gos_rt_vec_free(fallback) };
    }

    #[test]
    fn an_unused_fallback_keeps_the_one_share_its_caller_releases() {
        let fallback = one_share();
        let payload = one_share();
        // SAFETY: `fallback` is the live Vec made above.
        let before = unsafe { shares(fallback) };
        // Ok: the payload is the answer and the fallback is untouched, so the
        // caller's single release of it stays correct.
        // SAFETY: `fallback` is the live Vec made above.
        let answered = unsafe {
            gos_rt_result_unwrap_or_vec(
                crate::c_abi::result::gos_rt_result_new(0, payload as i64),
                fallback as i64,
            )
        };
        assert_eq!(answered, payload as i64);
        // SAFETY: `fallback` is the live Vec made above.
        assert_eq!(unsafe { shares(fallback) }, before);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::map::gos_rt_vec_free(fallback) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::map::gos_rt_vec_free(payload) };
    }
}

#[cfg(test)]
mod extend_str_bytes_tests {
    use super::*;

    /// A bulk append leaves the vector one push per byte would: the same
    /// bytes, length, capacity, and mutation count, across growth.
    #[test]
    fn a_bulk_append_matches_one_push_per_byte() {
        let text =
            crate::c_abi::string::alloc_cstring_from_slices(&["ab\u{e9}cdefghij".as_bytes()]);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe {
            let bulk = gos_rt_vec_new_typed(1, vec_elem_kind::PRIMITIVE);
            let pushed = gos_rt_vec_new_typed(1, vec_elem_kind::PRIMITIVE);
            track_vec_mutations(&*bulk);
            track_vec_mutations(&*pushed);
            let bulk_start = vec_mutation_stamp(&*bulk).1;
            let pushed_start = vec_mutation_stamp(&*pushed).1;
            for _ in 0..5 {
                gos_rt_vec_extend_str_bytes(bulk, text);
                for &b in crate::c_abi::string::gos_str_arg_bytes(text) {
                    gos_rt_vec_push(pushed, &raw const b);
                }
                assert_eq!((*bulk).len, (*pushed).len);
                assert_eq!((*bulk).cap, (*pushed).cap);
                assert_eq!(
                    vec_mutation_stamp(&*bulk).1 - bulk_start,
                    vec_mutation_stamp(&*pushed).1 - pushed_start
                );
            }
            let len = (*bulk).len as usize;
            assert_eq!(
                std::slice::from_raw_parts((*bulk).ptr.as_ptr(), len),
                std::slice::from_raw_parts((*pushed).ptr.as_ptr(), len)
            );
            crate::c_abi::map::gos_rt_vec_free(bulk);
            crate::c_abi::map::gos_rt_vec_free(pushed);
            crate::c_abi::string::gos_rt_str_free(text);
        }
    }
}

#[cfg(test)]
mod swap_unchecked_tests {
    use super::*;

    /// The unchecked swap leaves the vector exactly as the checked one does
    /// for indices inside the length.
    #[test]
    fn an_unchecked_swap_matches_the_checked_one_in_range() {
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe {
            let a = gos_rt_vec_new_typed(8, vec_elem_kind::PRIMITIVE);
            let b = gos_rt_vec_new_typed(8, vec_elem_kind::PRIMITIVE);
            for v in [a, b] {
                for n in 0..8i64 {
                    gos_rt_vec_push(v, std::ptr::addr_of!(n).cast());
                }
            }
            for (i, j) in [(0i64, 7i64), (1, 6), (3, 4), (2, 2)] {
                crate::c_abi::signal::gos_rt_vec_swap_safe(a, i, j);
                crate::c_abi::signal::gos_rt_vec_swap_unchecked(b, i, j);
            }
            let len = (*a).len as usize;
            assert_eq!(len, (*b).len as usize);
            assert_eq!(
                std::slice::from_raw_parts((*a).ptr.as_ptr(), len * 8),
                std::slice::from_raw_parts((*b).ptr.as_ptr(), len * 8)
            );
            crate::c_abi::map::gos_rt_vec_free(a);
            crate::c_abi::map::gos_rt_vec_free(b);
        }
    }
}

#[cfg(test)]
mod slot_word_tests {
    use super::{slot_read_word, slot_write_word};

    /// A slot round-trips a child word through the helper pair, and the write
    /// fills all eight bytes: a pointer-width write would leave the upper half
    /// holding whatever the slot held before, which a later read would answer.
    #[test]
    fn a_slot_write_fills_the_whole_word_and_reads_back() {
        let mut slot = [0xABu8; 8];
        let mut target = 0u64;
        let child: *mut u8 = std::ptr::addr_of_mut!(target).cast();
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe {
            slot_write_word(slot.as_mut_ptr(), child);
            assert_eq!(slot_read_word(slot.as_ptr()), child);
        }
        let high = u64::from_le_bytes(slot) >> 32;
        assert_eq!(
            high,
            (child as usize as u64) >> 32,
            "the upper half is the word's own, not the slot's previous bytes"
        );

        let mut zero = [0x5Au8; 8];
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe {
            slot_write_word(zero.as_mut_ptr(), std::ptr::null_mut());
            assert!(slot_read_word(zero.as_ptr()).is_null());
        }
        assert_eq!(u64::from_le_bytes(zero), 0, "a null child clears the slot");
    }
}

#[cfg(test)]
mod mapped_buffer_tests {
    use super::*;

    #[test]
    fn a_vec_made_with_a_known_capacity_keeps_its_elements_beside_its_header_until_it_grows() {
        let v = gos_rt_vec_with_capacity(8, 20);
        // SAFETY: `v` is the live vec made above.
        let header = unsafe { &*v };
        assert!(vec_has_tail(header));
        assert_eq!(
            header.ptr.as_const_ptr() as usize,
            v as usize + TAIL_PREFIX_BYTES
        );
        for i in 0..50 {
            // SAFETY: `v` is the live vec made above.
            unsafe { gos_rt_vec_push_i64(v, i * 7) };
        }
        // SAFETY: `v` is live and holds 50 elements.
        let (header, slots) = unsafe {
            let header = &*v;
            let ptr = header.ptr.as_const_ptr().cast::<i64>();
            (header, std::slice::from_raw_parts(ptr, header.len as usize))
        };
        assert!(vec_is_split(header));
        assert_eq!(slots.len(), 50);
        assert!(slots.iter().enumerate().all(|(i, &x)| x == i as i64 * 7));
        // SAFETY: `v` is live; the copy is a new vec with its own share.
        let copy = unsafe { crate::c_abi::string::gos_rt_vec_clone(v) };
        // SAFETY: both vecs hold their one share, given back here.
        unsafe {
            crate::c_abi::map::gos_rt_vec_free(v);
            assert_eq!((*copy).len, 50);
            crate::c_abi::map::gos_rt_vec_free(copy);
        }
    }

    #[test]
    fn compacting_rows_rebuilds_a_small_row_in_one_block_and_leaves_a_large_one_in_place() {
        let small = gos_rt_vec_with_capacity(8, 30);
        let large = gos_rt_vec_with_capacity(8, 20_000);
        for i in 0..20_000 {
            // SAFETY: both vecs are the live vecs made above.
            unsafe {
                if i < 20 {
                    gos_rt_vec_push_i64(small, i);
                }
                gos_rt_vec_push_i64(large, i);
            }
        }
        let rows = alloc_box_vec(8, vec_elem_kind::VEC, 2, 0);
        // SAFETY: `rows` is live with room for two handles; it takes over both rows' shares.
        unsafe {
            gos_rt_vec_push(rows, (&raw const large).cast::<u8>());
            gos_rt_vec_push(rows, (&raw const small).cast::<u8>());
            gos_rt_vec_compact_elems(rows);
        }
        // SAFETY: `rows` is live and holds two row handles.
        let (first, second) = unsafe {
            let ptr = (*rows).ptr.as_const_ptr();
            (
                slot_read_word(ptr).cast::<GosVec>(),
                slot_read_word(ptr.add(8)).cast::<GosVec>(),
            )
        };
        assert_eq!(first, large);
        assert_ne!(second, small);
        // SAFETY: the rebuilt row is live, its 20 elements initialised.
        unsafe {
            assert!(vec_has_tail(&*second) && !vec_is_split(&*second));
            let slots = std::slice::from_raw_parts((*second).ptr.as_const_ptr().cast::<i64>(), 20);
            assert!(slots.iter().enumerate().all(|(i, &x)| x == i as i64));
            crate::c_abi::map::gos_rt_vec_free(rows);
        }
    }

    #[test]
    fn a_vec_whose_capacity_passes_a_small_object_keeps_a_buffer_of_its_own() {
        let v = gos_rt_vec_with_capacity(8, 1000);
        // SAFETY: `v` is the live vec made above.
        let header = unsafe { &*v };
        assert!(!vec_has_tail(header));
        assert!(vec_is_split(header));
        // SAFETY: `v` holds its one share, given back here.
        unsafe { crate::c_abi::map::gos_rt_vec_free(v) };
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "mapped buffers are compiled out under Miri, so there is no mapped size to cross and the fallback length is millions of interpreted pushes"
    )]
    fn a_vec_grows_across_the_mapped_size_and_frees_cleanly() {
        let words = (mapped::MAPPED_BYTES / 8).min(1 << 23) * 2 + 3;
        let v = gos_rt_vec_new(8);
        for i in 0..words {
            // SAFETY: `v` is the live vec made above.
            unsafe { gos_rt_vec_push_i64(v, i as i64 * 3) };
        }
        // SAFETY: `v` is live and holds `words` elements.
        let (len, ptr) = unsafe { ((*v).len as usize, (*v).ptr.as_const_ptr().cast::<i64>()) };
        assert_eq!(len, words);
        // SAFETY: `ptr` holds `len` initialised words.
        let slots = unsafe { std::slice::from_raw_parts(ptr, len) };
        assert!(slots.iter().enumerate().all(|(i, &x)| x == i as i64 * 3));
        // SAFETY: `v` holds its one share, given back here.
        unsafe { crate::c_abi::map::gos_rt_vec_free(v) };
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "the arena reserves PROT_NONE virtual address space and commits slabs via mprotect, which Miri does not support"
    )]
    fn a_region_vec_grows_through_buffers_its_region_owns() {
        crate::c_abi::rc::gos_rt_arena_push();
        let v = gos_rt_vec_new(8);
        // SAFETY: `v` is the live vec made above.
        let in_region = vec_is_region(unsafe { &*v });
        let words = 300_000usize;
        for i in 0..words {
            // SAFETY: `v` is the live vec made above.
            unsafe { gos_rt_vec_push_i64(v, i as i64 ^ 0x55) };
        }
        // SAFETY: `v` is live and holds `words` elements.
        let slots =
            unsafe { std::slice::from_raw_parts((*v).ptr.as_const_ptr().cast::<i64>(), words) };
        assert!(slots.iter().enumerate().all(|(i, &x)| x == i as i64 ^ 0x55));
        crate::c_abi::rc::gos_rt_arena_pop();
        if !in_region {
            // SAFETY: an ordinary vec holds its one share, given back here.
            unsafe { crate::c_abi::map::gos_rt_vec_free(v) };
        }
    }

    /// Makes the pages holding `p` unreadable, as a decommit on Windows does,
    /// or readable again.
    #[cfg(all(unix, not(miri)))]
    fn protect_page_of(p: *const u8, readable: bool) {
        // SAFETY: `sysconf` reads a process constant.
        let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(4096);
        let base = (p as usize) & !(page - 1);
        let prot = if readable {
            libc::PROT_READ | libc::PROT_WRITE
        } else {
            libc::PROT_NONE
        };
        // SAFETY: `base` is the page of a region slab inside the arena's own
        // reservation, which nothing else maps.
        let rc = unsafe { libc::mprotect(base as *mut libc::c_void, page, prot) };
        assert_eq!(rc, 0);
    }

    #[test]
    #[cfg(all(unix, not(miri)))]
    fn a_release_after_its_regions_pop_reads_nothing_of_it() {
        // The inputs are heap strings made before the region opens: a copy of
        // region-backed bytes goes to the heap, and the concatenation must not.
        let ab = crate::c_abi::string::alloc_cstring(b"ab");
        let cd = crate::c_abi::string::alloc_cstring(b"cd");
        let text = crate::c_abi::string::alloc_cstring(b"[1, 2]");
        crate::c_abi::rc::gos_rt_arena_push();
        let v = gos_rt_vec_new(8);
        // SAFETY: `v` is the live vec made above.
        unsafe { gos_rt_vec_push_i64(v, 7) };
        // SAFETY: both arguments are live heap strings made above.
        let s = unsafe { crate::c_abi::string::gos_rt_str_concat(ab, cd) };
        let m = crate::c_abi::map::gos_rt_map_new(8, 8);
        let set = crate::c_abi::set::gos_rt_set_new();
        // SAFETY: the argument is a live heap string made above.
        let parsed = unsafe { crate::c_abi::json::gos_rt_json_parse(text) };
        let doc =
            crate::c_abi::result::gos_rt_result_payload(parsed) as *mut crate::c_abi::json::GosJson;
        let child_meta = [gossamer_abi::rc::RC_KIND_STRUCT_GUARDED, 0];
        let source = [17_u64];
        // SAFETY: `child_meta` and `source` are live and describe one word.
        let blob = unsafe {
            crate::c_abi::rc::gos_rt_rc_alloc_copy(8, child_meta.as_ptr(), source.as_ptr().cast())
        };
        // A stack aggregate outliving the region holds the blob as its one
        // unconditional guarded child, and an `Option` slot holds it as `Some`.
        let holder_meta = [gossamer_abi::rc::RC_KIND_STRUCT_GUARDED, 1, -1, 0, 0];
        let mut holder = [blob as i64];
        let option_slot = [0_i64, blob as i64];
        let blob_header = blob.wrapping_sub(crate::c_abi::rc::RC_HEADER_SIZE);
        let pointers: [*const u8; 7] = [
            v.cast(),
            s.cast(),
            m.cast(),
            set.cast(),
            doc.cast(),
            blob.cast(),
            blob_header.cast(),
        ];
        let in_region = pointers
            .iter()
            .all(|&p| crate::c_abi::rc::in_region_arena(p));
        crate::c_abi::rc::gos_rt_arena_pop();
        assert!(
            in_region,
            "each value made while the region ran lives in its storage"
        );
        for &p in &pointers {
            protect_page_of(p, false);
        }
        // SAFETY: each pointer is region storage its pop reclaimed; a release
        // must answer from the address alone.
        unsafe {
            crate::c_abi::map::gos_rt_vec_free(v);
            crate::c_abi::string::gos_rt_str_free_typed(s);
            crate::c_abi::string::gos_rt_str_free(s);
            crate::c_abi::map::gos_rt_map_free(m);
            crate::c_abi::map::gos_rt_set_free(set);
            crate::c_abi::json::gos_rt_json_free(doc);
            crate::c_abi::rc::gos_rt_aggr_retain_children(
                holder.as_mut_ptr().cast(),
                holder_meta.as_ptr(),
            );
            crate::c_abi::rc::gos_rt_aggr_release_children(
                holder.as_mut_ptr().cast(),
                holder_meta.as_ptr(),
            );
            crate::c_abi::rc::gos_rt_option_slot_retain(option_slot.as_ptr());
            crate::c_abi::rc::gos_rt_option_slot_release(option_slot.as_ptr());
        }
        for &p in &pointers {
            protect_page_of(p, true);
        }
        // SAFETY: each input holds its one share, given back here.
        unsafe {
            crate::c_abi::string::gos_rt_str_free(ab);
            crate::c_abi::string::gos_rt_str_free(cd);
            crate::c_abi::string::gos_rt_str_free(text);
        }
    }

    #[test]
    fn assigning_a_wider_vec_into_an_emptied_one_keeps_its_buffer_size_exact() {
        let dst = gos_rt_vec_new(3);
        let elem = [1u8, 2, 3];
        for _ in 0..7 {
            // SAFETY: `dst` is live and `elem` holds one 3-byte element.
            unsafe { gos_rt_vec_push(dst, elem.as_ptr()) };
        }
        let src = gos_rt_vec_new(8);
        for i in 0..5 {
            // SAFETY: `src` is the live vec made above.
            unsafe { gos_rt_vec_push_i64(src, i) };
        }
        // SAFETY: both vecs are live and distinct.
        unsafe { gos_rt_vec_assign(dst, src) };
        // SAFETY: `dst` is live.
        let (len, cap, width) = unsafe { ((*dst).len, (*dst).cap, (*dst).elem_bytes) };
        assert_eq!((len, width), (5, 8));
        assert!(cap >= 5);
        // SAFETY: each vec holds its one share, given back here.
        unsafe {
            crate::c_abi::map::gos_rt_vec_free(dst);
            crate::c_abi::map::gos_rt_vec_free(src);
        }
    }
}

#[cfg(test)]
mod miri_core_tests {
    use super::*;

    /// One element of `width` bytes whose first and last bytes name `i`.
    fn element(width: usize, i: usize) -> Vec<u8> {
        let mut elem = vec![0u8; width];
        elem[0] = (i as u8).wrapping_mul(3);
        elem[width - 1] = i as u8 ^ 0x5a;
        elem
    }

    #[test]
    fn elements_survive_growth_and_removal_at_every_width() {
        for width in [1usize, 8, 24] {
            let v = gos_rt_vec_new(width as u32);
            let mut expect: Vec<Vec<u8>> = (0..40).map(|i| element(width, i)).collect();
            for elem in &expect {
                // SAFETY: `v` is the live vec made above and `elem` holds one element of its width.
                unsafe { gos_rt_vec_push(v, elem.as_ptr()) };
            }
            let taken = expect.remove(5);
            let mut slot = vec![0u8; width];
            // SAFETY: `v` is live, `5` is below its length, and `slot` holds one element.
            let removed = unsafe { crate::c_abi::signal::gos_rt_vec_remove_safe(v, 5) };
            assert_eq!(gos_rt_result_disc(removed), 0);
            let payload = gos_rt_result_payload(removed);
            if width <= 8 {
                slot.copy_from_slice(&payload.to_le_bytes()[..width]);
            } else {
                let blob = payload as *mut u8;
                // SAFETY: a wide element leaves as a counted copy of its slots, `width` bytes.
                slot.copy_from_slice(unsafe { std::slice::from_raw_parts(blob, width) });
                // SAFETY: the copy's one share is this test's, given back once.
                unsafe { crate::c_abi::rc::gos_rt_rc_release(blob) };
            }
            assert_eq!(slot, taken);
            // SAFETY: `v` is live and `expect` mirrors its elements.
            let len = unsafe { (*v).len };
            assert_eq!(len as usize, expect.len());
            for (i, elem) in expect.iter().enumerate() {
                // SAFETY: `v` is live and `i` is below its length.
                let p = unsafe { crate::c_abi::signal::gos_rt_vec_get_ptr(v, i as i64) };
                // SAFETY: `p` addresses one element of `width` bytes inside the buffer.
                let got = unsafe { std::slice::from_raw_parts(p, width) };
                assert_eq!(got, elem.as_slice());
            }
            // SAFETY: `v` is live and `slot` has room for one element of its width.
            let popped = unsafe { crate::c_abi::signal::gos_rt_vec_pop_into(v, slot.as_mut_ptr()) };
            assert_eq!(popped, 0);
            assert_eq!(Some(&slot), expect.last());
            // SAFETY: `v` is the live vec this test owns, freed once.
            unsafe { crate::c_abi::map::gos_rt_vec_free(v) };
        }
    }

    #[test]
    fn a_view_reads_each_element_at_the_width_its_vec_declares() {
        for width in [1u32, 2, 4, 8, 24] {
            let v = gos_rt_vec_new(width);
            for n in [0i64, 1, 0x7f, 0xff] {
                let mut elem = vec![0u8; width as usize];
                let bytes = n.to_ne_bytes();
                let take = elem.len().min(8);
                elem[..take].copy_from_slice(&bytes[..take]);
                // SAFETY: `v` is the live vec made above and `elem` holds one element of its width.
                unsafe { gos_rt_vec_push(v, elem.as_ptr()) };
            }
            // SAFETY: `v` is the live vec made above, unchanged while the view is read.
            let view = unsafe { VecView::of(v) }.expect("non-null vec");
            assert_eq!(
                view.words().collect::<Vec<_>>(),
                [0, 1, 0x7f, 0xff],
                "width {width}"
            );
            // SAFETY: `v` is the live vec this test owns, freed once.
            unsafe { crate::c_abi::map::gos_rt_vec_free(v) };
        }
        // SAFETY: a null handle is what the constructor answers `None` for.
        assert!(unsafe { VecView::of(std::ptr::null()) }.is_none());
    }

    #[test]
    fn a_string_vec_shares_and_releases_its_elements_across_copies() {
        let v = gos_rt_vec_new_typed(8, vec_elem_kind::STRING);
        for word in ["alpha", "beta", "gamma", "delta"] {
            let s = crate::c_abi::string::alloc_cstring(word.as_bytes()) as i64;
            // SAFETY: `v` is the live vec made above, and `s` is one fresh string word it takes.
            unsafe { gos_rt_vec_push(v, std::ptr::addr_of!(s).cast()) };
        }
        // SAFETY: `v` is live; the slice and the clone each take their own element shares.
        let (slice, copy) = unsafe {
            (
                crate::c_abi::signal::gos_rt_vec_slice(v, 1, 3),
                crate::c_abi::string::gos_rt_vec_clone(v),
            )
        };
        // SAFETY: `v` is live and owns its elements until this free.
        unsafe { crate::c_abi::map::gos_rt_vec_free(v) };
        let text = |vec: *mut GosVec, i: i64| -> String {
            // SAFETY: `vec` is a live `Vec<String>` and `i` below its length.
            let word = unsafe { crate::c_abi::signal::gos_rt_vec_get_i64(vec, i) };
            // SAFETY: a `Vec<String>` element is a live string body.
            unsafe { crate::c_abi::gos_str_arg_string(word as *const std::ffi::c_char) }
        };
        assert_eq!(text(slice, 0), "beta");
        assert_eq!(text(slice, 1), "gamma");
        assert_eq!(text(copy, 3), "delta");
        // SAFETY: both are live vecs this test owns, each freed once.
        unsafe {
            crate::c_abi::map::gos_rt_vec_free(slice);
            crate::c_abi::map::gos_rt_vec_free(copy);
        }
    }
}

#[cfg(test)]
mod shared_copy_tests {
    use super::*;
    use crate::c_abi::map::gos_rt_vec_free;

    /// The elements of a vector of `i64`.
    ///
    /// # Safety
    ///
    /// `v` is a live vector of `i64`.
    unsafe fn numbers(v: *const GosVec) -> Vec<i64> {
        // SAFETY: the caller's contract.
        unsafe { (0..(*v).len).map(|i| gos_rt_vec_get_i64(v, i)).collect() }
    }

    #[test]
    fn copies_of_copies_keep_their_elements_whichever_is_freed_first() {
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            // SAFETY: each vector is live until the one free this test gives
            // it, and only live ones are read or written.
            unsafe {
                let first = gos_rt_vec_repeat_primitive(8, 256, 5);
                let second = gos_rt_vec_clone(first);
                let third = gos_rt_vec_clone(second);
                let holders = [first, second, third];
                for (freed, &at) in order.iter().enumerate() {
                    gos_rt_vec_free(holders[at]);
                    for &left in &order[freed + 1..] {
                        assert_eq!(numbers(holders[left]), [5; 256]);
                    }
                    if freed == 1 {
                        let last = holders[order[2]];
                        gos_rt_vec_unshare(last);
                        gos_rt_vec_set_i64(last, 0, 9);
                        assert_eq!(gos_rt_vec_get_i64(last, 0), 9);
                        gos_rt_vec_set_i64(last, 0, 5);
                    }
                }
            }
        }
    }

    #[test]
    fn a_copy_of_a_copy_does_not_see_a_write_to_either_source() {
        // SAFETY: every vector is live until its free at the end.
        unsafe {
            let first = gos_rt_vec_repeat_primitive(8, 256, 5);
            let second = gos_rt_vec_clone(first);
            let third = gos_rt_vec_clone(second);
            for source in [first, second] {
                gos_rt_vec_unshare(source);
                gos_rt_vec_set_i64(source, 3, 1);
            }
            assert_eq!(numbers(third), [5; 256]);
            for v in [first, second, third] {
                gos_rt_vec_free(v);
            }
        }
    }
}

#[cfg(test)]
mod shared_buffer_count_tests {
    use super::*;

    #[test]
    fn buffers_shared_one_after_another_each_find_a_slot() {
        // More distinct buffers than the table has slots, each shared once
        // and given back by both holders before the next.
        let block = vec![[0u64; 2]; SHARED_BUFFER_SLOT_COUNT * 3];
        for buffer in &block {
            let data = buffer.as_ptr().cast::<u8>();
            share_buffer(data);
            assert!(shared_buffer_slot(data).is_some());
            assert_eq!(buffer_holders(data), 2);
            assert!(!release_buffer_share(data));
            assert!(release_buffer_share(data));
            assert!(shared_buffer_slot(data).is_none());
        }
    }

    #[test]
    fn holders_sharing_a_fresh_buffer_at_once_count_it_in_one_place() {
        let rounds = if cfg!(miri) { 4 } else { 200 };
        for _ in 0..rounds {
            let buffer = Box::new([0u64; 2]);
            let address = buffer.as_ptr() as usize;
            let start = std::sync::Barrier::new(8);
            std::thread::scope(|scope| {
                for _ in 0..8 {
                    scope.spawn(|| {
                        start.wait();
                        share_buffer(address as *const u8);
                    });
                }
            });
            assert_eq!(buffer_holders(address as *const u8), 9);
            for _ in 0..8 {
                assert!(!release_buffer_share(address as *const u8));
            }
            assert!(release_buffer_share(address as *const u8));
            drop(buffer);
        }
    }

    #[test]
    fn a_buffer_shared_on_many_threads_counts_every_holder() {
        let buffer = Box::new([0u64; 2]);
        let address = buffer.as_ptr() as usize;
        share_buffer(address as *const u8);
        let rounds = if cfg!(miri) { 50 } else { 10_000 };
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(move || {
                    for _ in 0..rounds {
                        share_buffer(address as *const u8);
                        assert!(!release_buffer_share(address as *const u8));
                    }
                });
            }
        });
        assert_eq!(buffer_holders(address as *const u8), 2);
        assert!(!release_buffer_share(address as *const u8));
        assert!(release_buffer_share(address as *const u8));
        drop(buffer);
    }
}
