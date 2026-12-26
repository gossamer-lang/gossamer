//! Arena regions: bump allocation for `region { }` blocks out of one reserved virtual range.

use super::*;

// ---------------------------------------------------------------
// Arena regions (`region { … }`).
// ---------------------------------------------------------------
//
// A region is a bump allocator on a stack of large slabs. While a region
// is active, `gos_rt_rc_alloc` allocates from it and tags the object with
// `REGION_BIT`; retain/release on such objects are no-ops, and the whole
// region is freed in O(slabs) at `gos_rt_arena_pop` - never a per-node
// teardown walk. The compiler guarantees no region object outlives the
// pop (region-block results are RC-free and region values cannot be
// assigned to outer bindings), so the bulk free is sound.

/// Default slab size; one `mmap`-backed glibc allocation amortised over
/// many node allocations. A single oversized object gets its own slab.
pub(super) const REGION_SLAB_BYTES: usize = 1 << 20;

// ---------------------------------------------------------------
// Region arena: one reserved virtual range for every region slab.
// ---------------------------------------------------------------
//
// Region objects can be HEADERLESS (16-byte tree nodes), so the
// accounting entries cannot read a header bit to decide "no-op".
// Instead every region slab is carved out of a single reserved
// virtual range, and `in_region(ptr)` is a subtract + compare against
// a cached global - no memory access into the object. If the reserve
// fails (exotic environment), regions disable themselves
// (`gos_rt_arena_push` no-ops) and everything stays reference
// counted with headers - slower, never unsound.

/// Virtual reservation size. Address space only; pages are committed
/// slab-by-slab as regions actually allocate. On 32-bit wasm32 a
/// 64 GiB (`1 << 36`) reservation overflows `usize` and there is no
/// virtual-memory primitive anyway, so the value is an inert smaller
/// constant there - the arena never reserves (see the
/// `not(any(unix, windows))` `arena_reserve`), so regions stay
/// reference-counted.
#[cfg(not(target_arch = "wasm32"))]
pub(super) const REGION_ARENA_BYTES: usize = 1 << 36;
#[cfg(target_arch = "wasm32")]
pub(super) const REGION_ARENA_BYTES: usize = 1 << 30;

/// Base address of the reserved range. 0 = not yet initialised;
/// `usize::MAX` = reservation failed (regions disabled).
#[unsafe(export_name = "gos_rt_region_arena_base")]
pub static REGION_ARENA_BASE: AtomicUsize = AtomicUsize::new(0);
/// Bytes the reservation at `REGION_ARENA_BASE` spans: `REGION_ARENA_BYTES`,
/// or less where the host limits address space (`RLIMIT_AS`, valgrind).
/// Written before the base is published, so a reader that sees a base sees
/// its length.
#[unsafe(export_name = "gos_rt_region_arena_len")]
pub static REGION_ARENA_LEN: AtomicUsize = AtomicUsize::new(0);
/// The smallest reservation worth having; below it regions stay counted.
const REGION_ARENA_MIN_BYTES: usize = 1 << 30;
/// Bump offset of the next never-used slab within the reserve.
static REGION_ARENA_NEXT: AtomicUsize = AtomicUsize::new(0);
/// Maximum number of standard slabs the reserved arena can hold.  The
/// overflow recycler addresses slabs by this index rather than through a
/// node per slab, and takes no lock.
const REGION_ARENA_STANDARD_SLABS: usize = REGION_ARENA_BYTES / REGION_SLAB_BYTES;

/// Bits used for the one-based slab index in [`ArenaFreeSlabs::head`].  The
/// remaining bits are an ABA generation.  The reservation contains at most
/// 2^16 standard slabs, so 17 bits leave zero as the empty-list sentinel.
const ARENA_FREE_INDEX_BITS: usize = 17;
const ARENA_FREE_INDEX_MASK: usize = (1 << ARENA_FREE_INDEX_BITS) - 1;

/// Lock-free stack of decommitted standard slab offsets.
///
/// A normal region never reaches this stack: it retains a small committed
/// per-thread cache in `FREE_SLABS`.  When that cache overflows, the former
/// global `Mutex<Vec<usize>>` serialised unrelated container destruction and
/// later allocation.  This tagged Treiber stack stores the link
/// outside decommitted memory, so it remains readable after `madvise` /
/// `VirtualFree(MEM_DECOMMIT)`.  The tag in `head` prevents an ABA pop from
/// handing the same slab to two workers.
pub(super) struct ArenaFreeSlabs<const N: usize> {
    head: AtomicUsize,
    /// Each pushed slab's link, held in chunks allocated as slabs reach them:
    /// most processes never push one.
    next: super::chunked::ChunkedWords,
}

impl<const N: usize> ArenaFreeSlabs<N> {
    pub(super) const fn new() -> Self {
        const { assert!(N <= super::chunked::CHUNKED_WORDS) };
        Self {
            head: AtomicUsize::new(0),
            next: super::chunked::ChunkedWords::new(),
        }
    }

    #[inline]
    pub(super) fn pop(&self) -> Option<usize> {
        let mut head = self.head.load(Ordering::Acquire);
        loop {
            let id = head & ARENA_FREE_INDEX_MASK;
            if id == 0 {
                return None;
            }
            let index = id - 1;
            // The index is produced only by `push`.  Keep this defensive
            // check so a corrupted process never indexes the static table.
            if index >= N {
                return None;
            }
            let next = self.next.load(index, Ordering::Relaxed);
            let tagged_next =
                (head.wrapping_add(1 << ARENA_FREE_INDEX_BITS) & !ARENA_FREE_INDEX_MASK) | next;
            match self.head.compare_exchange_weak(
                head,
                tagged_next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(index),
                Err(actual) => head = actual,
            }
        }
    }

    #[inline]
    pub(super) fn push(&self, index: usize) -> bool {
        if index >= N {
            return false;
        }
        let id = index + 1;
        let mut head = self.head.load(Ordering::Acquire);
        loop {
            self.next
                .store(index, head & ARENA_FREE_INDEX_MASK, Ordering::Relaxed);
            let tagged_id =
                (head.wrapping_add(1 << ARENA_FREE_INDEX_BITS) & !ARENA_FREE_INDEX_MASK) | id;
            match self.head.compare_exchange_weak(
                head,
                tagged_id,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => head = actual,
            }
        }
    }
}

/// Decommitted standard-size slabs available for re-commit.  This is global
/// only in reach, not in lock ownership: regular container allocation and
/// destruction use the per-thread cache, and overflow uses this atomic stack.
static REGION_ARENA_FREE: ArenaFreeSlabs<REGION_ARENA_STANDARD_SLABS> = ArenaFreeSlabs::new();

/// Diagnostic counters for the shared overflow recycler.  They let focused
/// stress tests prove that overflow recycling remains lock-free without
/// instrumenting the ordinary per-thread slab cache.
static REGION_ARENA_FREE_PUSHES: AtomicUsize = AtomicUsize::new(0);
static REGION_ARENA_FREE_POPS: AtomicUsize = AtomicUsize::new(0);

/// Number of `(retired, reacquired)` standard region slabs that passed
/// through the shared overflow recycler since process start.
#[must_use]
pub fn region_arena_overflow_reuse_counts() -> (usize, usize) {
    (
        REGION_ARENA_FREE_PUSHES.load(Ordering::Relaxed),
        REGION_ARENA_FREE_POPS.load(Ordering::Relaxed),
    )
}

/// True when `ptr` points into region-arena memory. One cached global
/// load plus the pure [`addr_in_region_arena`] range test.
#[inline]
pub(crate) fn in_region_arena(ptr: *const u8) -> bool {
    let base = REGION_ARENA_BASE.load(Ordering::Acquire);
    addr_in_region_arena(ptr as usize, base, REGION_ARENA_LEN.load(Ordering::Relaxed))
}

/// Pure range test for [`in_region_arena`], split out so the sentinel
/// handling is unit-testable without mutating the global base.
///
/// `base` carries two sentinels that are NOT live reservations: `0`
/// (no arena reserved yet) and `usize::MAX` (reservation failed). In
/// either state no pointer is region memory, so the range check must be
/// skipped entirely. The check is only meaningful once `base` is a real
/// reservation: with `base == 0` the subtraction is the identity, so the
/// bare range test would classify every pointer below `REGION_ARENA_BYTES`
/// (64 GiB) as in-region. That holds for the low heap addresses Windows
/// hands out, which silently turned `gos_rt_rc_retain`/`release` into
/// no-ops there - a use-after-free, since structural frees still ran.
#[inline]
pub(super) fn addr_in_region_arena(addr: usize, base: usize, len: usize) -> bool {
    if base == 0 || base == usize::MAX {
        return false;
    }
    addr.wrapping_sub(base) < len
}

/// Strip a tagged-repr enum's discriminant bits (pointer bits 1-2)
/// from an RC pointer. String bodies are deliberately ODD pointers and
/// pass through untouched; every other heap pointer is 8-aligned, so
/// the mask is a no-op for untagged values.
#[inline]
pub(crate) fn untag_rc(p: *mut u8) -> *mut u8 {
    if p as usize & 1 == 0 {
        (p as usize & !7) as *mut u8
    } else {
        p
    }
}

/// String bodies intentionally have an odd payload address, while every
/// headered RC allocation is at least 8-byte aligned. Check that representation
/// bit before attempting any RC-header access: an unrecognised binding/static
/// string must be conservatively ignored by its string drop path, never
/// reinterpreted as an unaligned `RcHeader`.
#[inline]
pub(super) fn is_odd_string_repr(p: *const u8) -> bool {
    !p.is_null() && (p as usize & 1) != 0
}

/// Reserve the arena on first use. Returns the base, or `usize::MAX`
/// when virtual reservation is unavailable.
pub(super) fn region_arena_base() -> usize {
    static RESERVE: std::sync::Once = std::sync::Once::new();
    let cur = REGION_ARENA_BASE.load(Ordering::Acquire);
    if cur != 0 {
        return cur;
    }
    RESERVE.call_once(|| {
        // A host that caps address space refuses the full reservation; a
        // quarter of it at a time is tried down to the smallest worth having.
        let mut len = REGION_ARENA_BYTES;
        let mut reserved = arena_reserve(len);
        while reserved.is_null() && len > REGION_ARENA_MIN_BYTES {
            len /= 4;
            reserved = arena_reserve(len);
        }
        if reserved.is_null() {
            REGION_ARENA_BASE.store(usize::MAX, Ordering::Release);
        } else {
            // The length is stored first, so a reader that sees the base
            // sees the span it heads.
            REGION_ARENA_LEN.store(len, Ordering::Relaxed);
            REGION_ARENA_BASE.store(reserved as usize, Ordering::Release);
        }
    });
    REGION_ARENA_BASE.load(Ordering::Acquire)
}

#[cfg(unix)]
fn arena_reserve(len: usize) -> *mut u8 {
    // Linux charges a private mapping against the commit limit when it is
    // later made writable unless it was reserved `MAP_NORESERVE`; other
    // systems charge pages only as they are touched and take no such flag.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let reserve = libc::MAP_NORESERVE;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let reserve = 0;
    // SAFETY: anonymous PROT_NONE reservation; no file, no aliasing.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | reserve,
            -1,
            0,
        )
    };
    if p == libc::MAP_FAILED {
        std::ptr::null_mut()
    } else {
        p.cast()
    }
}

/// # Safety
///
/// `p` and `len` name a range inside a reservation `arena_reserve` made.
#[cfg(unix)]
unsafe fn arena_commit(p: *mut u8, len: usize) -> bool {
    // SAFETY: p..p+len lies inside our reservation.
    unsafe { libc::mprotect(p.cast(), len, libc::PROT_READ | libc::PROT_WRITE) == 0 }
}

/// # Safety
///
/// `p` and `len` name a range inside a reservation `arena_reserve` made, whose
/// contents nothing reads again before they are written.
#[cfg(unix)]
unsafe fn arena_decommit(p: *mut u8, len: usize) {
    // Return the physical pages and make the range inaccessible until
    // `arena_commit` takes it again, as a decommit does on Windows: a read
    // of retired region memory faults on every platform rather than
    // answering zeros on this one.
    // SAFETY: range lies inside our reservation.
    unsafe {
        libc::madvise(p.cast(), len, libc::MADV_DONTNEED);
        libc::mprotect(p.cast(), len, libc::PROT_NONE);
    }
}

#[cfg(windows)]
fn arena_reserve(len: usize) -> *mut u8 {
    use windows_sys::Win32::System::Memory::{MEM_RESERVE, PAGE_NOACCESS, VirtualAlloc};
    // SAFETY: plain reservation, no aliasing.
    unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE, PAGE_NOACCESS).cast() }
}

/// # Safety
///
/// `p` and `len` name a range inside a reservation `arena_reserve` made.
#[cfg(windows)]
unsafe fn arena_commit(p: *mut u8, len: usize) -> bool {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, PAGE_READWRITE, VirtualAlloc};
    // SAFETY: committing pages inside our reservation.
    !unsafe { VirtualAlloc(p.cast(), len, MEM_COMMIT, PAGE_READWRITE) }.is_null()
}

/// # Safety
///
/// `p` and `len` name a range inside a reservation `arena_reserve` made, whose
/// contents nothing reads again before they are written.
#[cfg(windows)]
unsafe fn arena_decommit(p: *mut u8, len: usize) {
    use windows_sys::Win32::System::Memory::{MEM_DECOMMIT, VirtualFree};
    // SAFETY: decommitting pages inside our reservation.
    unsafe { VirtualFree(p.cast(), len, MEM_DECOMMIT) };
}

// Targets with no virtual-memory reservation primitive (wasm32). The
// arena disables itself: `arena_reserve` returns null, so
// `region_arena_base` records `usize::MAX` and every region allocation
// falls back to headered reference-counted global allocation - sound,
// just without the bump-allocation optimisation.
#[cfg(not(any(unix, windows)))]
fn arena_reserve(_len: usize) -> *mut u8 {
    std::ptr::null_mut()
}

/// # Safety
///
/// `p` and `len` name a range inside a reservation `arena_reserve` made.
#[cfg(not(any(unix, windows)))]
unsafe fn arena_commit(_p: *mut u8, _len: usize) -> bool {
    false
}

/// # Safety
///
/// `p` and `len` name a range inside a reservation `arena_reserve` made, whose
/// contents nothing reads again before they are written.
#[cfg(not(any(unix, windows)))]
unsafe fn arena_decommit(_p: *mut u8, _len: usize) {}

/// Carve (or re-commit) a slab of `slab_size` bytes from the arena.
/// Null when the arena is unavailable or exhausted - callers fall back
/// to headered global allocation (sound, just unoptimised).
/// Host page size, queried once. Slab offsets inside the reserved
/// arena must be page-multiples or `mprotect` / `VirtualAlloc`
/// rejects the commit - and the size is NOT universally 4 KiB
/// (macOS arm64 and some aarch64 Linux kernels use 16 KiB or 64 KiB
/// pages).
pub(super) fn os_page_size() -> usize {
    static PAGE: AtomicUsize = AtomicUsize::new(0);
    let cached = PAGE.load(Ordering::Relaxed);
    if cached != 0 {
        return cached;
    }
    #[cfg(unix)]
    // SAFETY: sysconf is async-signal-safe and has no preconditions.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as usize;
    #[cfg(windows)]
    let size = {
        use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};
        // SAFETY: `SYSTEM_INFO` is a plain C struct whose all-zero value is valid.
        let mut info: SYSTEM_INFO = unsafe { std::mem::zeroed() };
        // SAFETY: GetSystemInfo fills the struct; no preconditions.
        unsafe { GetSystemInfo(&raw mut info) };
        (info.dwPageSize as usize).max(4096)
    };
    // Targets with no OS page-size query (wasm32). The arena is
    // disabled on these, so this is only a sane default to keep the
    // accounting math well-formed.
    #[cfg(not(any(unix, windows)))]
    let size = 65536;
    PAGE.store(size, Ordering::Relaxed);
    size
}

pub(super) fn arena_acquire(slab_size: usize) -> *mut u8 {
    let base = region_arena_base();
    if base == usize::MAX {
        return std::ptr::null_mut();
    }
    if slab_size == REGION_SLAB_BYTES {
        if let Some(index) = REGION_ARENA_FREE.pop() {
            let off = index * REGION_SLAB_BYTES;
            let p = (base + off) as *mut u8;
            // SAFETY: `p` is a free slab's range inside the reservation starting at `base`.
            if unsafe { arena_commit(p, slab_size) } {
                REGION_ARENA_FREE_POPS.fetch_add(1, Ordering::Relaxed);
                return p;
            }
            return std::ptr::null_mut();
        }
    }
    // Every carve advances the cursor by a whole number of standard slabs, so
    // a standard slab always starts on a slab boundary and its offset names
    // its index in the free list. An oversized slab rounds the same way: what
    // the rounding leaves behind is reserved address space, not memory, since
    // only the pages a slab commits are ever backed. A slab is a whole number
    // of pages at every page size a host reports, so the commit stays
    // page-aligned.
    debug_assert_eq!(
        REGION_SLAB_BYTES % os_page_size(),
        0,
        "a slab has to be a whole number of pages for the commit to be accepted"
    );
    let slab_mask = REGION_SLAB_BYTES - 1;
    let rounded = (slab_size + slab_mask) & !slab_mask;
    let off = REGION_ARENA_NEXT.fetch_add(rounded, Ordering::Relaxed);
    if off + rounded > REGION_ARENA_LEN.load(Ordering::Relaxed) {
        return std::ptr::null_mut();
    }
    let p = (base + off) as *mut u8;
    // SAFETY: `p` and `rounded` name a range inside the reservation starting at `base` (bounds
    // checked above).
    if unsafe { arena_commit(p, rounded) } {
        p
    } else {
        std::ptr::null_mut()
    }
}

/// Decommit a no-longer-needed standard slab and remember its offset
/// for re-commit. Oversized slabs are decommitted and their address
/// range retired (rare; bounded by peak oversized use).
///
/// # Safety
///
/// `p` is a slab `arena_acquire` returned, `slab_size` bytes long, which
/// nothing uses afterwards.
pub(super) unsafe fn arena_retire(p: *mut u8, slab_size: usize) {
    let base = REGION_ARENA_BASE.load(Ordering::Relaxed);
    // SAFETY: this function's contract covers `p`, `slab_size`, as `arena_decommit` requires.
    unsafe { arena_decommit(p, slab_size) };
    if slab_size == REGION_SLAB_BYTES {
        let off = p as usize - base;
        debug_assert_eq!(off % REGION_SLAB_BYTES, 0);
        if REGION_ARENA_FREE.push(off / REGION_SLAB_BYTES) {
            REGION_ARENA_FREE_PUSHES.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Releases what a runtime handle placed in region storage holds.
type Finalizer = unsafe fn(*mut u8);

struct RegionSlabs {
    /// The nesting depth at which this region is the innermost one.
    depth: usize,
    /// `(base, layout_size)` for each slab, freed at pop.
    slabs: Vec<(*mut u8, usize)>,
    /// Saved bump state (base, cur offset, slab end) for this region while it
    /// is NOT the innermost one. The innermost region's live bump lives in the
    /// `BUMP` cache instead, so the hot allocation path touches no `RefCell`.
    saved: BumpState,
    /// Objects committed to this region before it was suspended (the live
    /// innermost region's uncommitted count is in `BUMP_OBJS`).
    objs: usize,
    /// Heap allocations this region owns: a copy of region-backed bytes goes
    /// to the heap so a recycled slab cannot land on its own source, and the
    /// slab sweep at pop cannot reclaim it. Freed one by one at pop.
    promoted: Vec<*mut std::ffi::c_char>,
    /// Element buffers of this region's vectors too large to bump-allocate,
    /// as `(buffer, bytes)`. They come from the allocator, so a slab never
    /// holds one and a freed one is reused by the next iteration; a growing
    /// vector replaces its entry rather than abandoning the old buffer.
    /// Freed one by one at pop.
    buffers: Vec<(*mut u8, usize)>,
    /// Runtime handles placed in this region's storage by
    /// [`region_alloc_handle`], each with the function that releases what it
    /// holds. Run at pop, last created first, before the slabs go.
    finalizers: Vec<(*mut u8, Finalizer)>,
}

impl RegionSlabs {
    const fn new(depth: usize) -> Self {
        Self {
            depth,
            slabs: Vec::new(),
            saved: BumpState::EMPTY,
            objs: 0,
            promoted: Vec::new(),
            buffers: Vec::new(),
            finalizers: Vec::new(),
        }
    }

    /// Whether `addr` lies in this region's storage: one of its slabs or of
    /// the vector buffers it owns.
    fn holds(&self, addr: usize) -> bool {
        let within = |&(base, len): &(*mut u8, usize)| {
            let base = base as usize;
            addr >= base && addr - base < len
        };
        self.slabs.iter().any(within) || self.buffers.iter().any(within)
    }
}

/// Arena state owned by one running goroutine.
///
/// Region allocation uses thread-local fast-path caches while a goroutine is
/// executing, but a parked coroutine can be resumed on a different worker
/// when its original worker retires.  Moving this state at the coroutine
/// boundary keeps the active region, its slab ownership, and its pending RC
/// accounting with the coroutine instead of with the worker that happened to
/// run it last.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) struct ArenaState {
    regions: Vec<RegionSlabs>,
    depth: usize,
    bump: BumpState,
    bump_objs: usize,
}

// SAFETY: region slabs are uniquely owned by the suspended goroutine. They are
// moved only between scheduler steps, when no worker can concurrently access
// them.
unsafe impl Send for ArenaState {}

#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
impl ArenaState {
    pub(crate) const fn empty() -> Self {
        Self {
            regions: Vec::new(),
            depth: 0,
            bump: BumpState::EMPTY,
            bump_objs: 0,
        }
    }
}

impl Drop for ArenaState {
    fn drop(&mut self) {
        if self.depth == 0 {
            return;
        }
        // A scheduler can discard a parked task during shutdown or future
        // cancellation support. Reattach its detached state briefly so the
        // normal pop path performs the RC accounting and slab recycling; a
        // raw `Vec<RegionSlabs>` drop would leak committed slabs instead.
        let state = std::mem::replace(self, Self::empty());
        install_arena_state(state);
        while region_active() {
            gos_rt_arena_pop();
        }
        let empty = take_arena_state();
        debug_assert!(empty.regions.is_empty());
        debug_assert_eq!(empty.depth, 0);
    }
}

/// Thread-local bump-pointer cache: `(base, cur, end)` of the innermost
/// region's current slab. A null `base` means "allocate a slab on next use".
/// This is what makes a region allocation a handful of inline instructions
/// (compare + add) rather than a `RefCell` borrow + `Vec` walk.
#[derive(Clone, Copy)]
#[repr(C)]
pub(super) struct BumpState {
    pub(super) base: *mut u8,
    pub(super) cur: usize,
    pub(super) end: usize,
}

impl BumpState {
    const EMPTY: BumpState = BumpState {
        base: std::ptr::null_mut(),
        cur: 0,
        end: 0,
    };
}

/// Hard ceiling on recycled standard-size slabs kept per thread, whatever the
/// measured demand. Bounds what a thread that spikes once keeps resident.
const FREE_SLAB_CEILING: usize = 64;

thread_local! {
    /// Stack of suspended regions on this thread (the innermost region's live
    /// bump is in `BUMP`). Only touched on push/pop/slab-exhaustion.
    static REGIONS: std::cell::RefCell<Vec<RegionSlabs>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Pool of freed standard-size (`REGION_SLAB_BYTES`) slabs, reused by the
    /// next `arena_push` instead of re-`mmap`ing. Bounded by `SLAB_RETAIN`.
    static FREE_SLABS: std::cell::RefCell<Vec<*mut u8>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Widest single region this thread has closed, in standard-size slabs,
    /// clamped to `FREE_SLAB_CEILING`. Auto-regions on a fine-grained loop
    /// reopen a region of about the width the last one reached, so retaining
    /// that many slabs is what turns the next `arena_push` into a bump-pointer
    /// reset. Retaining fewer decommits slabs the next push immediately faults
    /// back in; retaining a fixed number more holds committed pages a thread
    /// whose regions are narrow never uses. The pool holds only slabs the
    /// thread had already committed at its own peak, so honouring the measured
    /// width never pushes resident memory past that peak.
    static SLAB_RETAIN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Nesting depth of active regions. `> 0` ⇒ a region is open; checked once
    /// per allocation (a `Cell` read) to route to the region bump.
    static REGION_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static BUMP_CACHE: BumpCache = const {
        BumpCache {
            state: std::cell::Cell::new(BumpState::EMPTY),
            objs: std::cell::Cell::new(0),
            stack_limit: std::cell::Cell::new(0),
        }
    };
    /// This thread's bump block once resolved: the program's own when it
    /// adopted one, `BUMP_CACHE` otherwise.
    static BUMP_BLOCK: std::cell::Cell<*const BumpCache> =
        const { std::cell::Cell::new(std::ptr::null()) };
}

/// The program's per-thread bump block source, set by
/// [`gos_rt_region_bump_adopt`].
static BUMP_SOURCE: std::sync::OnceLock<extern "C" fn() -> *mut u8> = std::sync::OnceLock::new();

/// The innermost region's live bump state (see `BumpState`) and the RC
/// objects bumped into it since it became innermost (reconciled into
/// `RegionSlabs::objs` at push, into `RC_LIVE` at pop). Compiled code bumps
/// through it at the offsets `gossamer_abi::rc::region_bump` names.
#[repr(C)]
struct BumpCache {
    state: std::cell::Cell<BumpState>,
    objs: std::cell::Cell<usize>,
    /// The thread's stack limit, which `gossamer_coro` writes and compiled
    /// code reads; the runtime's own block never holds one.
    stack_limit: std::cell::Cell<usize>,
}

// Compiled code reads the block at these offsets on 64-bit targets only; a
// 32-bit build (the wasm runtime the VM runs on) lays the pointer out narrower.
#[cfg(target_pointer_width = "64")]
const _: () = {
    use gossamer_abi::rc::region_bump;
    assert!(
        std::mem::offset_of!(BumpCache, state) as i64
            + std::mem::offset_of!(BumpState, base) as i64
            == region_bump::BASE_OFFSET
    );
    assert!(
        std::mem::offset_of!(BumpCache, state) as i64 + std::mem::offset_of!(BumpState, cur) as i64
            == region_bump::CUR_OFFSET
    );
    assert!(
        std::mem::offset_of!(BumpCache, state) as i64 + std::mem::offset_of!(BumpState, end) as i64
            == region_bump::END_OFFSET
    );
    assert!(std::mem::offset_of!(BumpCache, objs) as i64 == region_bump::OBJS_OFFSET);
    assert!(std::mem::offset_of!(BumpCache, stack_limit) as i64 == region_bump::STACK_LIMIT_OFFSET);
    assert!(std::mem::size_of::<BumpCache>() == region_bump::WORDS * 8);
    assert!(RC_ALIGN as i64 == region_bump::ALIGN);
};

/// Runs `f` on this thread's bump block.
#[inline]
fn with_bump_cache<R>(f: impl FnOnce(&BumpCache) -> R) -> R {
    let block = BUMP_BLOCK.with(std::cell::Cell::get);
    let block = if block.is_null() {
        resolve_bump_block()
    } else {
        block
    };
    // SAFETY: `block` is this thread's bump block, which lives as long as the thread and which
    // only this thread reads or writes.
    f(unsafe { &*block })
}

/// Resolves and records this thread's bump block.
#[cold]
#[inline(never)]
fn resolve_bump_block() -> *const BumpCache {
    let block = match BUMP_SOURCE.get() {
        Some(source) => source().cast::<BumpCache>().cast_const(),
        None => BUMP_CACHE.with(std::ptr::from_ref),
    };
    BUMP_BLOCK.with(|b| b.set(block));
    block
}

/// Runs `f` on this thread's innermost-region bump state.
pub(super) fn with_bump<R>(f: impl FnOnce(&std::cell::Cell<BumpState>) -> R) -> R {
    with_bump_cache(|cache| f(&cache.state))
}

/// Runs `f` on this thread's count of objects bumped into the innermost region.
fn with_bump_objs<R>(f: impl FnOnce(&std::cell::Cell<usize>) -> R) -> R {
    with_bump_cache(|cache| f(&cache.objs))
}

/// Hands the runtime the program's own per-thread bump block, which compiled
/// code bumps an open region's slab through without a call. `source` answers
/// the calling thread's block, laid out as `gossamer_abi::rc::region_bump`
/// describes and zeroed when the thread starts. The program calls this before
/// anything else, so no region is open on any thread yet.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_region_bump_adopt(source: extern "C" fn() -> *mut u8) {
    if BUMP_SOURCE.set(source).is_ok() {
        debug_assert_eq!(region_depth(), 0);
        BUMP_BLOCK.with(|b| b.set(std::ptr::null()));
        // A program with a block of its own checks the block's stack limit,
        // so its goroutines may start on short stacks.
        #[cfg(not(target_arch = "wasm32"))]
        gossamer_coro::adopt_stack_limit_word(program_stack_limit_word);
    }
}

/// The calling thread's stack limit word in the program's bump block.
#[cfg(not(target_arch = "wasm32"))]
extern "C" fn program_stack_limit_word() -> *mut usize {
    BUMP_SOURCE.get().map_or(std::ptr::null_mut(), |source| {
        source()
            .cast::<BumpCache>()
            .cast_const()
            .wrapping_byte_add(std::mem::offset_of!(BumpCache, stack_limit))
            .cast::<usize>()
            .cast_mut()
    })
}

/// Runs `thunk(pack)` on a large stack. A compiled function calls this with
/// its `$large` thunk when the stack limit says its goroutine's slot runs
/// low; the thunk calls the function again with the arguments packed in
/// `pack` and stores what it answers there.
///
/// # Safety
///
/// `thunk` is the calling function's `$large` thunk and `pack` the argument
/// block that thunk reads.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_large_stack_call(
    thunk: unsafe extern "C-unwind" fn(*mut u8),
    pack: *mut u8,
) {
    // SAFETY: the caller's contract.
    gossamer_coro::on_large_stack(|| unsafe { thunk(pack) });
}

/// Detaches the active arena from this worker at a coroutine yield boundary.
/// The caller must later install the returned state before resuming that same
/// coroutine. Worker-local recycled slabs deliberately stay local: they hold
/// no live allocations and are only an allocation cache.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn take_arena_state() -> ArenaState {
    let regions = REGIONS.with(|r| std::mem::take(&mut *r.borrow_mut()));
    let depth = REGION_DEPTH.with(|d| d.replace(0));
    let bump = with_bump(|b| b.replace(BumpState::EMPTY));
    let bump_objs = with_bump_objs(|o| o.replace(0));
    ArenaState {
        regions,
        depth,
        bump,
        bump_objs,
    }
}

/// Installs a suspended coroutine's arena on the worker about to resume it.
/// Scheduler task steps are serialized, so the worker TLS must be empty here;
/// retaining another task's state would cross-contaminate request ownership.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn install_arena_state(mut state: ArenaState) {
    debug_assert!(REGIONS.with(|r| r.borrow().is_empty()));
    debug_assert_eq!(REGION_DEPTH.with(std::cell::Cell::get), 0);
    debug_assert!(with_bump(std::cell::Cell::get).base.is_null());
    let regions = std::mem::take(&mut state.regions);
    let depth = std::mem::replace(&mut state.depth, 0);
    let bump = std::mem::replace(&mut state.bump, BumpState::EMPTY);
    let bump_objs = std::mem::replace(&mut state.bump_objs, 0);
    REGIONS.with(|r| *r.borrow_mut() = regions);
    REGION_DEPTH.with(|d| d.set(depth));
    with_bump(|b| b.set(bump));
    with_bump_objs(|o| o.set(bump_objs));
}

/// Runs `f` with this thread's open regions set aside, so what it allocates is
/// ordinary heap storage. The runtime calls a closure registered earlier (a SQL
/// driver's dispatch, a binding callback) from inside whatever frame reaches
/// it, and that frame's regions own nothing the closure keeps. Regions `f`
/// opens and leaves open, as an unwind through it does, close before the set-
/// aside ones come back.
pub(crate) fn without_regions<R>(f: impl FnOnce() -> R) -> R {
    struct Restore(Option<ArenaState>);
    impl Drop for Restore {
        fn drop(&mut self) {
            close_regions_above(0);
            if let Some(state) = self.0.take() {
                install_arena_state(state);
            }
        }
    }
    if region_depth() == 0 {
        return f();
    }
    let _restore = Restore(Some(take_arena_state()));
    f()
}

/// Cleans up any arena regions a request opened but did not close. This guard
/// is deliberately request-scoped rather than connection-scoped: a suspended
/// handler retains its region until it actually returns or unwinds, while a
/// malformed request, write timeout, or connection shutdown cannot leave an
/// unbalanced raw `arena_push` pinned on the worker.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) struct RequestArenaGuard {
    initial_depth: usize,
}

#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
impl RequestArenaGuard {
    pub(crate) fn new() -> Self {
        Self {
            initial_depth: REGION_DEPTH.with(std::cell::Cell::get),
        }
    }
}

impl Drop for RequestArenaGuard {
    fn drop(&mut self) {
        while REGION_DEPTH.with(std::cell::Cell::get) > self.initial_depth {
            gos_rt_arena_pop();
        }
    }
}

/// Acquire a slab of `slab_size` bytes. Standard-size slabs come from the
/// recycling pool when available (no `mmap`); oversized ones are always
/// freshly allocated. Bytes are NOT zeroed - `region_alloc_inner` zeroes
/// each handed-out allocation, so a recycled slab needs no bulk clear.
fn acquire_slab(slab_size: usize) -> *mut u8 {
    if slab_size == REGION_SLAB_BYTES {
        if let Some(s) = FREE_SLABS.with(|p| p.borrow_mut().pop()) {
            return s;
        }
        if let Some((base, _)) = RETIRING_SLABS.lock().pop() {
            return base as *mut u8;
        }
    }
    // Slabs come exclusively from the reserved arena so `in_region_arena`
    // can identify region memory without touching the object. Null
    // (arena unavailable/exhausted) makes the region allocation fail and
    // the caller fall back to headered global allocation.
    arena_acquire(slab_size)
}

#[inline]
pub(super) fn region_active() -> bool {
    REGION_DEPTH.with(|d| d.get() > 0)
}

/// Nesting depth of the arena regions open on this thread.
pub(crate) fn region_depth() -> usize {
    REGION_DEPTH.with(std::cell::Cell::get)
}

/// The storage of the innermost open region, recorded on the region's first
/// use: a region that never allocates or owns anything is only a depth count,
/// so opening and closing one costs no more than moving that count. A region
/// must be open.
fn innermost(regions: &mut Vec<RegionSlabs>) -> &mut RegionSlabs {
    let depth = region_depth();
    debug_assert!(depth > 0, "no region is open");
    if regions.last().is_none_or(|top| top.depth != depth) {
        regions.push(RegionSlabs::new(depth));
    }
    let last = regions.len() - 1;
    &mut regions[last]
}

/// Closes every region opened on this thread above `depth`, for a unit of
/// work that unwound out of regions it never reached the close of.
pub(crate) fn close_regions_above(depth: usize) {
    while region_depth() > depth {
        gos_rt_arena_pop();
    }
}

/// Public: is an arena region active on this thread? Used by the Vec/String
/// allocators to route their backing storage through the region so it is
/// freed wholesale at pop (and so their `free` becomes a no-op).
#[inline]
#[must_use]
pub fn region_is_active() -> bool {
    region_active()
}

/// Public: bump `n` zeroed, `RC_ALIGN`-aligned bytes from the active region,
/// or null if no region is active. The bytes are freed wholesale at
/// `arena_pop` - callers must NOT individually free them.
#[inline]
#[must_use]
pub fn region_alloc_bytes(n: usize) -> *mut u8 {
    if n == 0 || !region_active() {
        return std::ptr::null_mut();
    }
    // Raw bytes (Vec/String backing) are not RC_LIVE-counted, so don't bump
    // the region's RC-object tally - doing so underflows RC_LIVE at pop.
    region_alloc_inner(n, false)
}

/// Bump `total` zeroed, `RC_ALIGN`-aligned bytes from the innermost active
/// region. `count_obj` increments the region's RC-object tally (used to
/// reconcile `RC_LIVE` at pop) - true for RC payloads, false for raw
/// Vec/String backing bytes (which are not `RC_LIVE`-counted). Returns null
/// only on allocation failure. Caller guarantees a region is active.
fn region_alloc_inner(total: usize, count_obj: bool) -> *mut u8 {
    region_alloc_inner_impl(total, count_obj, true)
}

/// Like [`region_alloc_inner`] but lets fully-initializing callers skip
/// the zero fill (a tagged-repr enum constructor stores every payload
/// slot, so pre-zeroing doubles its write traffic for nothing).
pub(super) fn region_alloc_inner_unzeroed(total: usize, count_obj: bool) -> *mut u8 {
    region_alloc_inner_impl(total, count_obj, false)
}

/// Bumps `need` bytes, a whole number of words, off the innermost region's
/// current slab, or answers null when no region is open, the region has no
/// slab yet, or the slab is full. No region open leaves `BUMP` empty.
#[inline]
fn bump_in_slab(need: usize) -> *mut u8 {
    with_bump(|b| {
        let st = b.get();
        if !st.base.is_null() && st.cur + need <= st.end {
            // SAFETY: `st.cur + need <= st.end` (checked above), so the address lies inside the
            // bump slab.
            let p = unsafe { st.base.add(st.cur) };
            b.set(BumpState {
                cur: st.cur + need,
                ..st
            });
            p
        } else {
            std::ptr::null_mut()
        }
    })
}

/// One counted object of `total` bytes bumped off the current slab of the
/// open region, unzeroed, or `None` when that takes the general path.
#[inline]
pub(super) fn region_bump_object(total: usize) -> Option<*mut u8> {
    let ptr = bump_in_slab((total + RC_ALIGN - 1) & !(RC_ALIGN - 1));
    if ptr.is_null() {
        return None;
    }
    with_bump_objs(|o| o.set(o.get() + 1));
    Some(ptr)
}

fn region_alloc_inner_impl(total: usize, count_obj: bool, zero: bool) -> *mut u8 {
    let need = (total + RC_ALIGN - 1) & !(RC_ALIGN - 1);
    let ptr = bump_in_slab(need);
    let ptr = if ptr.is_null() {
        let p = region_alloc_slow(need);
        if p.is_null() {
            return std::ptr::null_mut();
        }
        p
    } else {
        ptr
    };
    // Zero the handed-out bytes: slabs may be recycled or freshly (un-zeroed)
    // allocated, and codegen relies on every allocation starting zeroed -
    // except for callers that provably overwrite every byte.
    if zero {
        // SAFETY: `ptr` addresses the `need` bytes just handed out, a whole number of words.
        unsafe { zero_words(ptr, need) };
    }
    if count_obj {
        with_bump_objs(|o| o.set(o.get() + 1));
    }
    ptr
}

/// Zeroes the `bytes` at `ptr`. A region object is a few words wide, and a
/// fixed-width store of those is a handful of instructions where the general
/// fill is a library call.
///
/// # Safety
/// `ptr` addresses `bytes` writable bytes, `bytes` a multiple of 8 and `ptr`
/// 8-aligned.
#[inline]
unsafe fn zero_words(ptr: *mut u8, bytes: usize) {
    #[inline]
    unsafe fn words<const N: usize>(ptr: *mut u8) {
        // SAFETY: this `unsafe fn`'s caller passes `ptr` addressing `N` aligned words.
        unsafe { ptr.cast::<[u64; N]>().write([0; N]) };
    }
    // SAFETY: `ptr` addresses `bytes` aligned bytes (this `unsafe fn`'s caller), which the arms
    // write in whole words.
    unsafe {
        match bytes {
            8 => words::<1>(ptr),
            16 => words::<2>(ptr),
            24 => words::<3>(ptr),
            32 => words::<4>(ptr),
            40 => words::<5>(ptr),
            48 => words::<6>(ptr),
            56 => words::<7>(ptr),
            64 => words::<8>(ptr),
            _ => std::ptr::write_bytes(ptr, 0, bytes),
        }
    }
}

/// Cold path: the current slab can't fit `need`. Acquire a fresh slab, record
/// it on the innermost region, point the bump cache at it, and carve `need`.
#[cold]
fn region_alloc_slow(need: usize) -> *mut u8 {
    let slab_size = need.max(REGION_SLAB_BYTES);
    let base = acquire_slab(slab_size);
    if base.is_null() {
        return std::ptr::null_mut();
    }
    REGIONS.with(|r| innermost(&mut r.borrow_mut()).slabs.push((base, slab_size)));
    with_bump(|b| {
        b.set(BumpState {
            base,
            cur: need,
            end: slab_size,
        });
    });
    base
}

/// Region bump for an RC payload (counted against `RC_LIVE`).
pub(super) fn region_alloc(total: usize) -> *mut u8 {
    region_alloc_inner(total, true)
}

/// Standard slabs closed regions handed back beyond what their thread keeps,
/// still committed, each with when it was handed back, oldest first. A slab
/// taken from here is reused without faulting its pages in again; one left
/// here past the allocator's purge delay goes back to the kernel, the rule
/// memory the allocator frees follows.
static RETIRING_SLABS: parking_lot::Mutex<Vec<(usize, std::time::Instant)>> =
    parking_lot::const_mutex(Vec::new());

/// Hands a standard slab no region holds to the retiring pool, or straight
/// back to the kernel when freed memory is returned at once.
///
/// # Safety
/// `base` is a standard slab of the reservation that no region holds.
unsafe fn retire_after_delay(base: *mut u8) {
    let delay = crate::allocator_purge_delay();
    if delay.is_zero() || arena_poison() {
        // SAFETY: `base` is a standard slab nothing holds (contract).
        unsafe { arena_retire(base, REGION_SLAB_BYTES) };
        return;
    }
    let mut pending = RETIRING_SLABS.lock();
    expire_retiring(&mut pending, delay);
    pending.push((base as usize, std::time::Instant::now()));
    drop(pending);
    crate::c_abi::vec::ensure_memory_purger();
}

/// Returns to the kernel each retiring slab whose delay has passed.
fn expire_retiring(pending: &mut Vec<(usize, std::time::Instant)>, delay: std::time::Duration) {
    let now = std::time::Instant::now();
    pending.retain(|&(base, at)| {
        if now.duration_since(at) < delay {
            return true;
        }
        // SAFETY: a retiring slab is a standard slab no region holds.
        unsafe { arena_retire(base as *mut u8, REGION_SLAB_BYTES) };
        false
    });
}

/// Returns to the kernel the retiring slabs whose purge delay has passed.
pub(crate) fn purge_retiring_slabs() {
    let mut pending = RETIRING_SLABS.lock();
    expire_retiring(&mut pending, crate::allocator_purge_delay());
}

/// Whether any slab waits in the retiring pool.
pub(crate) fn retiring_slabs_pending() -> bool {
    !RETIRING_SLABS.lock().is_empty()
}

/// Open a new arena region. Allocations until the matching
/// [`gos_rt_arena_pop`] are bump-allocated and freed wholesale.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_arena_push() {
    if region_arena_base() == usize::MAX {
        // Virtual reservation unavailable: regions disable themselves and
        // every allocation stays reference counted (headered). The matching
        // pop no-ops via the empty REGIONS stack.
        return;
    }
    // Suspend the current innermost region's live bump into its `RegionSlabs`
    // entry, then open a fresh region with an empty bump. The new region's
    // entry waits for its first use, and the suspended one needs an entry
    // only when it has a bump or objects to keep.
    let depth = region_depth();
    let saved = with_bump(|b| b.replace(BumpState::EMPTY));
    let pending_objs = with_bump_objs(|o| o.replace(0));
    let live = !saved.base.is_null() || pending_objs != 0;
    REGIONS.with(|r| {
        let mut regions = r.borrow_mut();
        if live || regions.last().is_some_and(|top| top.depth == depth) {
            let top = innermost(&mut regions);
            top.saved = saved;
            top.objs += pending_objs;
        }
    });
    REGION_DEPTH.with(|d| d.set(depth + 1));
}

/// Records `body` as a heap allocation the innermost region owns and frees at
/// pop. A promotion made with no region open is an ordinary heap string.
pub(crate) fn region_track_promoted(body: *mut std::ffi::c_char) {
    if region_active() {
        REGIONS.with(|r| innermost(&mut r.borrow_mut()).promoted.push(body));
    }
}

/// Places `value`, a runtime handle such as a map or set, in the innermost
/// open region, to be finalized by `finalize` at that region's pop. A handle
/// created while a region runs belongs to the region like every other value
/// made there: a region object can hold it, and the bulk free at pop must
/// release what it holds. Living in region storage, it answers the same
/// address test every free path makes, so a release after the pop reads
/// nothing. Gives `value` back when no region is open or its alignment
/// exceeds the region's.
pub(crate) fn region_alloc_handle<T>(value: T, finalize: Finalizer) -> Result<*mut T, T> {
    if std::mem::align_of::<T>() > RC_ALIGN {
        return Err(value);
    }
    let p = region_alloc_bytes(std::mem::size_of::<T>().max(1));
    if p.is_null() {
        return Err(value);
    }
    let handle = p.cast::<T>();
    // SAFETY: `p` is fresh region storage of `T`'s size at `RC_ALIGN`, which
    // covers `T`'s alignment (checked above).
    unsafe { handle.write(value) };
    // `p` came from a region, so one is open.
    REGIONS.with(|r| {
        innermost(&mut r.borrow_mut())
            .finalizers
            .push((p, finalize));
    });
    Ok(handle)
}

/// Gives back one share of `node`, a counted object outside region storage,
/// when the innermost open region pops: a region object holds `node` without
/// a count of its own, and this share keeps it alive exactly as long as that
/// holder. With no region open the share is given back now.
pub(crate) fn region_release_at_pop(node: *mut u8) {
    unsafe fn release(node: *mut u8) {
        // SAFETY: `node` is the counted object `region_release_at_pop` was given, whose
        // share this release gives back once.
        unsafe { gos_rt_rc_release(node) };
    }
    region_give_back_at_pop(node, release);
}

/// Runs `give_back` on `value` when the innermost open region pops, or now
/// when no region is open: the share it returns is one a region object holds
/// without a count of its own.
fn region_give_back_at_pop(value: *mut u8, give_back: Finalizer) {
    if region_active() {
        REGIONS.with(|r| {
            innermost(&mut r.borrow_mut())
                .finalizers
                .push((value, give_back));
        });
    } else {
        // SAFETY: `give_back` returns the one share of `value` its caller handed over.
        unsafe { give_back(value) };
    }
}

/// Runs `give_back` on `value` when the region whose storage holds `holder`
/// pops - the innermost open region when none of them holds it - or now when
/// no region is open. A holder an outer region owns keeps what it holds past
/// the pop of a region opened inside that one.
pub(crate) fn region_give_back_with(holder: *const u8, value: *mut u8, give_back: Finalizer) {
    if !region_active() {
        // SAFETY: `give_back` returns the one share of `value` its caller handed over.
        unsafe { give_back(value) };
        return;
    }
    let addr = holder as usize;
    REGIONS.with(|r| {
        let mut regions = r.borrow_mut();
        match regions.iter().rposition(|region| region.holds(addr)) {
            Some(owner) => regions[owner].finalizers.push((value, give_back)),
            None => innermost(&mut regions).finalizers.push((value, give_back)),
        }
    });
}

/// Whether `holder` lives in the innermost open region's storage, or in no
/// region's: either way what it holds may come from the innermost region. A
/// holder an outer region owns outlives the innermost region's pop.
pub(crate) fn region_holder_is_innermost(holder: *const u8) -> bool {
    let depth = region_depth();
    if depth <= 1 {
        return true;
    }
    let addr = holder as usize;
    REGIONS.with(|r| {
        let regions = r.borrow();
        regions
            .iter()
            .rposition(|region| region.holds(addr))
            .is_none_or(|owner| regions[owner].depth == depth)
    })
}

/// Records `buf`, an allocator buffer of `bytes`, as owned by the region whose
/// storage holds `holder` (the innermost one when none does), to be freed at
/// its pop.
pub(crate) fn region_own_buffer_for(holder: *const u8, buf: *mut u8, bytes: usize) {
    if !region_active() {
        return;
    }
    let addr = holder as usize;
    REGIONS.with(|r| {
        let mut regions = r.borrow_mut();
        match regions.iter().rposition(|region| region.holds(addr)) {
            Some(owner) => regions[owner].buffers.push((buf, bytes)),
            None => innermost(&mut regions).buffers.push((buf, bytes)),
        }
    });
}

/// Runs `f` with this thread's regions detached, so what it allocates comes
/// from the heap rather than the innermost region.
pub(crate) fn outside_regions<R>(f: impl FnOnce() -> R) -> R {
    struct Reattach(Option<ArenaState>);
    impl Drop for Reattach {
        fn drop(&mut self) {
            if let Some(state) = self.0.take() {
                install_arena_state(state);
            }
        }
    }
    let _reattach = Reattach(Some(take_arena_state()));
    f()
}

/// A heap child a region holder keeps alive, by how its share is counted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HeldChild {
    Str,
    Vec,
    Node,
    Weak,
}

/// Takes a share of `child`, a heap value stored into `holder` in region
/// storage, given back when the holder's region pops: region storage is
/// freed without a walk of what it holds. A child in region storage itself
/// needs no share.
///
/// # Safety
/// `child` must be null or a live value of the kind `kind` names.
pub(crate) unsafe fn region_hold(holder: *const u8, child: *mut u8, kind: HeldChild) {
    unsafe fn give_back_str(s: *mut u8) {
        // SAFETY: `s` is the string whose share `region_hold` took.
        unsafe { crate::c_abi::string::gos_rt_str_free_typed(s.cast()) };
    }
    unsafe fn give_back_vec(v: *mut u8) {
        // SAFETY: `v` is the vector whose share `region_hold` took.
        unsafe { crate::c_abi::map::gos_rt_vec_free(v.cast()) };
    }
    unsafe fn give_back_node(node: *mut u8) {
        // SAFETY: `node` is the counted node whose share `region_hold` took.
        unsafe { gos_rt_rc_release(node) };
    }
    unsafe fn give_back_weak(node: *mut u8) {
        // SAFETY: `node` is the counted node whose weak share `region_hold` took.
        unsafe { gos_rt_rc_weak_release(node) };
    }
    if child.is_null() || in_region_arena(untag_rc(child)) {
        return;
    }
    // SAFETY: `child` is non-null (checked above) and live, of the kind `kind` names (this
    // `unsafe fn`'s caller).
    let give_back: Finalizer = unsafe {
        match kind {
            HeldChild::Str => {
                crate::c_abi::string::gos_rt_str_retain_typed(child.cast());
                give_back_str
            }
            HeldChild::Vec => {
                crate::c_abi::vec::gos_rt_vec_retain(child.cast());
                give_back_vec
            }
            HeldChild::Node => {
                gos_rt_rc_retain(child);
                give_back_node
            }
            HeldChild::Weak => {
                gos_rt_rc_weak_retain(child);
                give_back_weak
            }
        }
    };
    region_give_back_with(holder, child, give_back);
}

/// Takes a share of `child` for `holder`, the node a store just placed it in.
///
/// `kind` names the child: 1 a `String`, 2 a `Vec`, anything else a counted
/// node. A holder in region storage never gives its children back, so the
/// share of a child outside the region is given back when the region pops,
/// the point the holder's storage goes away.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_retain_held(holder: *mut u8, child: *mut u8, kind: i64) {
    unsafe fn give_back_str(s: *mut u8) {
        // SAFETY: `s` is the string whose share `gos_rt_retain_held` took.
        unsafe { crate::c_abi::string::gos_rt_str_free_typed(s.cast()) };
    }
    unsafe fn give_back_vec(v: *mut u8) {
        // SAFETY: `v` is the vector whose share `gos_rt_retain_held` took.
        unsafe { crate::c_abi::map::gos_rt_vec_free(v.cast()) };
    }
    unsafe fn give_back_node(node: *mut u8) {
        // SAFETY: `node` is the counted node whose share `gos_rt_retain_held` took.
        unsafe { gos_rt_rc_release(node) };
    }
    let give_back: Finalizer = match kind {
        1 => {
            // SAFETY: `child` is this shim's string argument, null or live (C-ABI contract).
            unsafe { crate::c_abi::string::gos_rt_str_retain_typed(child.cast()) };
            give_back_str
        }
        2 => {
            // SAFETY: `child` is this shim's vector argument, null or live (C-ABI contract).
            unsafe { crate::c_abi::vec::gos_rt_vec_retain(child.cast()) };
            give_back_vec
        }
        _ => {
            // SAFETY: `child` is this shim's counted argument, null or live (C-ABI contract).
            unsafe { gos_rt_rc_retain(child) };
            give_back_node
        }
    };
    if !child.is_null() && in_region_arena(untag_rc(holder)) && !in_region_arena(untag_rc(child)) {
        region_give_back_with(untag_rc(holder), child, give_back);
    }
}

/// Vec element buffers at least this large belong to the allocator rather
/// than to a slab: bump allocation buys a single large buffer nothing, and a
/// slab sized for one is decommitted at every pop and faulted back in by the
/// next iteration.
const REGION_BUFFER_BYTES: usize = 64 << 10;

/// Whether a region vector's buffer of `bytes` is one the region owns
/// through [`region_own_buffer_for`] rather than bump-allocates.
pub(crate) fn region_owns_buffers_of(bytes: usize) -> bool {
    bytes >= REGION_BUFFER_BYTES
}

/// Replaces `old`, a buffer an open region owns, with `new` of `bytes` in
/// that same region, innermost first; `false` when no open region owns
/// `old`. The replacement stays with the region the vector belongs to,
/// whichever region is innermost when it grows.
pub(crate) fn region_replace_buffer(old: *mut u8, new: *mut u8, bytes: usize) -> bool {
    REGIONS.with(|r| {
        let mut regions = r.borrow_mut();
        for region in regions.iter_mut().rev() {
            if let Some(entry) = region.buffers.iter_mut().find(|(p, _)| *p == old) {
                *entry = (new, bytes);
                return true;
            }
        }
        false
    })
}

/// Removes `buf` from whichever open region owns it, without freeing it,
/// for the caller to free; `false` when no open region owns `buf`.
pub(crate) fn region_disown_buffer(buf: *mut u8) -> bool {
    REGIONS.with(|r| {
        for region in r.borrow_mut().iter_mut().rev() {
            if let Some(i) = region.buffers.iter().position(|(p, _)| *p == buf) {
                region.buffers.swap_remove(i);
                return true;
            }
        }
        false
    })
}

/// Whether `GOS_ARENA_POISON` asks every pop to retire its slabs rather than
/// keep them for the next region, so that any read of a region's memory
/// after its pop faults instead of finding a recycled slab.
fn arena_poison() -> bool {
    static POISON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *POISON.get_or_init(|| std::env::var_os("GOS_ARENA_POISON").is_some())
}

/// Close the innermost region: free/recycle every slab in O(slabs). No
/// per-object teardown walk runs - the escape analysis guarantees nothing in
/// the region is referenced after pop.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_arena_pop() {
    let depth = region_depth();
    if depth == 0 {
        return;
    }
    let pending_objs = with_bump_objs(|o| o.replace(0));
    // Take the region out in one borrow. Everything the pop then does -
    // freeing the strings it owns, recycling or retiring its slabs - can
    // re-enter the allocator and open a region of its own, so none of it may
    // run while `REGIONS` is borrowed. A region without an entry was never used.
    let region = REGIONS.with(|r| {
        let mut regions = r.borrow_mut();
        if regions.last().is_some_and(|top| top.depth == depth) {
            regions.pop()
        } else {
            None
        }
    });
    // Hand the allocator back to the parent before anything is freed, so an
    // allocation made during this teardown lands on a region that outlives it
    // rather than on a slab this pop is about to retire. The depth moves with
    // the bump so `region_active` and `REGIONS` agree throughout. A parent
    // without an entry has no bump yet.
    let bump = REGIONS.with(|r| {
        r.borrow()
            .last()
            .filter(|top| top.depth == depth - 1)
            .map_or(BumpState::EMPTY, |top| top.saved)
    });
    with_bump(|b| b.set(bump));
    REGION_DEPTH.with(|d| d.set(depth - 1));
    let Some(region) = region else {
        // Every bump allocation records the region's entry first.
        debug_assert_eq!(pending_objs, 0);
        return;
    };
    // A finalizer may release values the region owns, so it runs while all of
    // the region's storage, promoted strings included, is still in place.
    for (handle, finalize) in region.finalizers.into_iter().rev() {
        // SAFETY: each handle was placed by `region_alloc_handle` with its own
        // finalizer while this region was open, is reachable from nothing
        // after the pop, and is finalized once, here, before its slab goes.
        unsafe { finalize(handle) };
    }
    for body in region.promoted {
        // SAFETY: each body was recorded by `region_track_promoted` while this
        // region was open, is reachable from nothing after the pop (the escape
        // analysis is what licenses the region), and is freed once, here.
        unsafe { crate::c_abi::string::free_promoted_string(body) };
    }
    for (buf, bytes) in region.buffers {
        // SAFETY: each buffer was recorded by `region_own_buffer_for` or
        // `region_replace_buffer` with the size `alloc_vec_buffer` gave it,
        // belongs to a vector of this region that nothing reaches after the
        // pop, and is freed once, here.
        unsafe { crate::c_abi::vec::free_vec_buffer(buf, bytes) };
    }
    if rc_live_enabled() {
        #[cfg(test)]
        let _guard = rc_live_mutation_guard();
        RC_LIVE.fetch_sub(region.objs + pending_objs, Ordering::Relaxed);
    }
    let width = region
        .slabs
        .iter()
        .filter(|(_, size)| *size == REGION_SLAB_BYTES)
        .count();
    let retain = if arena_poison() {
        0
    } else {
        SLAB_RETAIN.with(|r| {
            let widened = r.get().max(width).min(FREE_SLAB_CEILING);
            r.set(widened);
            widened
        })
    };
    for (base, size) in region.slabs {
        // Recycle standard-size slabs into the thread-local pool so the
        // next region of this width reuses them without an mmap.
        if size == REGION_SLAB_BYTES {
            let kept = FREE_SLABS.with(|p| {
                let mut pool = p.borrow_mut();
                if pool.len() < retain {
                    pool.push(base);
                    true
                } else {
                    false
                }
            });
            if kept {
                continue;
            }
            // SAFETY: `base` is a standard slab this region acquired and no longer uses.
            unsafe { retire_after_delay(base) };
            continue;
        }
        // SAFETY: `base` is the slab this region acquired, `size` bytes long, which the region no
        // longer uses.
        unsafe { arena_retire(base, size) };
    }
}
