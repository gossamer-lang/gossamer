//! mimalloc v3.4.5, built from the sources under `src/c`, with the part of its
//! C API the Gossamer runtime calls. Each declaration follows `mimalloc.h`.

#![no_std]
#![allow(
    non_camel_case_types,
    non_upper_case_globals,
    reason = "the names are mimalloc's own C names"
)]

use core::ffi::{c_int, c_long, c_void};

/// One of mimalloc's options, as its `mi_option_e` enum numbers them.
pub type mi_option_t = c_int;

/// Commit arenas eagerly (`2`: only where the system overcommits).
pub const mi_option_arena_eager_commit: mi_option_t = 4;
/// Milliseconds a freed page waits before it is returned to the system.
pub const mi_option_purge_delay: mi_option_t = 15;
/// The Mach VM tag mimalloc gives the memory it maps on macOS.
pub const mi_option_os_tag: mi_option_t = 18;
/// Address space, in KiB, reserved for each new arena.
pub const mi_option_arena_reserve: mi_option_t = 23;
/// Whether mimalloc's memory may use transparent huge pages.
pub const mi_option_allow_thp: mi_option_t = 43;

/// An arena made by [`mi_reserve_os_memory_ex`].
pub type mi_arena_id_t = *mut c_void;

/// A heap: allocations that can be freed together with it.
#[repr(C)]
pub struct mi_heap_t {
    _opaque: [u8; 0],
}

unsafe extern "C" {
    /// `size` bytes, or null when out of memory.
    pub fn mi_malloc(size: usize) -> *mut c_void;
    /// `size` zeroed bytes, or null when out of memory.
    pub fn mi_zalloc(size: usize) -> *mut c_void;
    /// [`mi_malloc`] for a `size` no larger than `MI_SMALL_SIZE_MAX`.
    pub fn mi_malloc_small(size: usize) -> *mut c_void;
    /// [`mi_zalloc`] for a `size` no larger than `MI_SMALL_SIZE_MAX`.
    pub fn mi_zalloc_small(size: usize) -> *mut c_void;
    /// `p` resized to `newsize` bytes, moved if needed; null leaves `p` live.
    pub fn mi_realloc(p: *mut c_void, newsize: usize) -> *mut c_void;
    /// `size` bytes aligned to `alignment`, a power of two.
    pub fn mi_malloc_aligned(size: usize, alignment: usize) -> *mut c_void;
    /// `size` zeroed bytes aligned to `alignment`, a power of two.
    pub fn mi_zalloc_aligned(size: usize, alignment: usize) -> *mut c_void;
    /// [`mi_realloc`] keeping an `alignment` the block was allocated with.
    pub fn mi_realloc_aligned(p: *mut c_void, newsize: usize, alignment: usize) -> *mut c_void;
    /// Frees a block from any mimalloc allocation; null is ignored.
    pub fn mi_free(p: *mut c_void);
    /// Bytes usable in the block at `p`, at least its requested size.
    pub fn mi_usable_size(p: *const c_void) -> usize;
    /// Whether `p` lies in memory mimalloc manages.
    pub fn mi_is_in_heap_region(p: *const c_void) -> bool;
    /// Returns freed memory to the system now (`force` also from other threads' pages).
    pub fn mi_collect(force: bool);
    /// The current value of `option`.
    pub fn mi_option_get(option: mi_option_t) -> c_long;
    /// Sets `option` for the whole process.
    pub fn mi_option_set(option: mi_option_t, value: c_long);
    /// Sets the value `option` takes unless its `MIMALLOC_` environment
    /// variable or [`mi_option_set`] gives one.
    pub fn mi_option_set_default(option: mi_option_t, value: c_long);
    /// A new heap owned by the calling thread.
    pub fn mi_heap_new() -> *mut mi_heap_t;
    /// A new heap that allocates only from `arena_id`.
    pub fn mi_heap_new_in_arena(arena_id: mi_arena_id_t) -> *mut mi_heap_t;
    /// Deletes `heap`, moving the blocks still live in it to the default heap.
    pub fn mi_heap_delete(heap: *mut mi_heap_t);
    /// [`mi_malloc`] from `heap`.
    pub fn mi_heap_malloc(heap: *mut mi_heap_t, size: usize) -> *mut c_void;
    /// [`mi_zalloc`] from `heap`.
    pub fn mi_heap_zalloc(heap: *mut mi_heap_t, size: usize) -> *mut c_void;
    /// [`mi_malloc_small`] from `heap`.
    pub fn mi_heap_malloc_small(heap: *mut mi_heap_t, size: usize) -> *mut c_void;
    /// [`mi_zalloc_small`] from `heap`.
    pub fn mi_heap_zalloc_small(heap: *mut mi_heap_t, size: usize) -> *mut c_void;
    /// Reserves `size` bytes of address space as an arena, writing its id to
    /// `arena_id`; `exclusive` keeps other heaps out of it. Zero on success.
    pub fn mi_reserve_os_memory_ex(
        size: usize,
        commit: bool,
        allow_large: bool,
        exclusive: bool,
        arena_id: *mut mi_arena_id_t,
    ) -> c_int;
    /// The start of `arena_id`'s memory, writing its length in bytes to `size`.
    pub fn mi_arena_area(arena_id: mi_arena_id_t, size: *mut usize) -> *mut c_void;
}
