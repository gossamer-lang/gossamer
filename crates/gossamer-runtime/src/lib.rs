//! Runtime support library linked into every Gossamer program.
//! Provides the C-ABI shims, allocator, scheduler, and
//! reference-counting memory management that compiled and
//! interpreted programs share.

// `c_abi` requires unsafe for `#[no_mangle] extern "C"` symbols and
// raw-pointer dispatch. The rest of the crate stays safe by
// scoping unsafe blocks inside that module.

// Process-wide allocator for the Gossamer toolchain and every compiled
// program. Replacing the platform default - notably musl's malloc on the
// static-musl release link path and Windows ucrt HeapAlloc, both slow under
// goroutine-heavy allocation contention - equalises allocator performance
// across Linux, macOS, and Windows. Defined here so the single definition
// covers both the `gos` binary (which links this crate as an rlib) and every
// program `gos build` links against libgossamer_runtime.a.
// ThreadSanitizer is incompatible with a custom global allocator:
// mimalloc's lazy global lock init (`mi_lock_init`) memcpys a shared
// lock with no synchronisation on a thread's first allocation, which
// TSan correctly flags as a data race, and an uninstrumented allocator
// blinds TSan to real heap races regardless. Under `-Zsanitizer=thread`
// fall back to the default system allocator, which TSan instruments -
// the standard practice for custom allocators under sanitizers
// (jemalloc / mimalloc document the same). Miri cannot execute
// mimalloc's foreign allocation functions at all - it models the
// default Rust allocator and rejects the C `mi_malloc_aligned`
// call - so it falls back to the system allocator for the same
// reason. The cargo-fuzz harness (`--cfg fuzzing`) likewise falls
// back: it runs many independent programs in one long-lived process
// under ASan, where the system allocator keeps RSS bounded across
// iterations and lets ASan instrument the heap (a custom global
// allocator blinds it). Every other build - release, debug, the
// standalone ASan job, every compiled program - keeps mimalloc.
// wasm32-unknown-unknown has no mimalloc backend (it links no libc and
// mimalloc's C arena code does not target it); the browser playground
// uses the default dlmalloc that ships with the wasm std.
#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
#[global_allocator]
static GLOBAL_ALLOCATOR: SamplingAllocator = SamplingAllocator;

/// mimalloc, with a byte counter in front of it for heap profiles.
///
/// Until sampling is armed the hook is one relaxed load and a
/// never-taken branch. Every method carries `#[inline]` so that this
/// wrapper collapses into `__rust_alloc` alongside mimalloc's own
/// inlined fast path, which is what keeps allocation-bound programs at
/// the unwrapped allocator's speed. Recording a sample walks the stack
/// into a fixed buffer: the recorder runs inside the allocator and so
/// must not allocate.
#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
struct SamplingAllocator;

/// Alignment every mimalloc block already has: block sizes are whole words
/// carved from pages whose first block is aligned wider still. A layout that
/// asks for no more takes the unaligned entry points, which skip the aligned
/// path's alignment test and its generic fallback for blocks past the small
/// size classes.
#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
const MI_BLOCK_ALIGN: usize = std::mem::size_of::<usize>();

/// Whether a new block of `layout` is a mapping of its own: one at least the
/// size the runtime maps its large buffers at, aligned no wider than a mapped
/// buffer is. Such a block grows in place through `realloc`, its untouched
/// capacity costs no memory, and a freed one waits in the same cache that
/// serves the runtime's own large buffers, so a program that builds large
/// buffers in turn reuses one set of pages instead of leaving each freed
/// block resident for the allocator's purge delay.
#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
#[inline]
fn takes_mapping(size: usize, align: usize) -> bool {
    align <= crate::c_abi::vec::mapped::BUFFER_ALIGN && crate::c_abi::vec::mapped::is_mapped(size)
}

/// Whether the live block at `ptr`, allocated `size` bytes, is a mapping of
/// its own. A block of a mapped size can still be mimalloc's (zeroed, or
/// aligned wider than a mapping), so the size alone does not say.
#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
#[inline]
fn is_mapped_block(ptr: *const u8, size: usize) -> bool {
    crate::c_abi::vec::mapped::is_mapped(size)
        // SAFETY: mimalloc answers from its segment map without touching `ptr`.
        && !unsafe { libmimalloc_sys::mi_is_in_heap_region(ptr.cast()) }
}

#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
// SAFETY: every method forwards to mimalloc or to the runtime's mapped
// buffers, which uphold the `GlobalAlloc` contract; `dealloc` and `realloc`
// send a block back to the one that made it. The sampling hook only reads the
// layout size.
unsafe impl std::alloc::GlobalAlloc for SamplingAllocator {
    #[inline]
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        let ptr = if takes_mapping(layout.size(), layout.align()) {
            crate::c_abi::vec::mapped::try_map(layout.size(), false).unwrap_or(std::ptr::null_mut())
        } else if layout.align() <= MI_BLOCK_ALIGN {
            // SAFETY: every mimalloc block satisfies a word alignment.
            unsafe { libmimalloc_sys::mi_malloc(layout.size()) }.cast::<u8>()
        } else {
            // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract, whose
            // layout alignment is a power of two.
            unsafe { libmimalloc_sys::mi_malloc_aligned(layout.size(), layout.align()) }
                .cast::<u8>()
        };
        if !ptr.is_null() {
            crate::sampler::record_allocation(layout.size());
        }
        ptr
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        if is_mapped_block(ptr, layout.size()) {
            // SAFETY: a mapped block is a buffer `mapped::try_map` or
            // `try_remap` answered, and the caller gives it up.
            unsafe { crate::c_abi::vec::mapped::unmap_from_allocator(ptr) };
            return;
        }
        // SAFETY: the caller upholds `GlobalAlloc::dealloc`'s contract, so
        // `ptr` is a live mimalloc block.
        unsafe { libmimalloc_sys::mi_free(ptr.cast()) }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
        let ptr = if layout.align() <= MI_BLOCK_ALIGN {
            // SAFETY: every mimalloc block satisfies a word alignment.
            unsafe { libmimalloc_sys::mi_zalloc(layout.size()) }.cast::<u8>()
        } else {
            // SAFETY: the caller upholds the contract.
            unsafe { libmimalloc_sys::mi_zalloc_aligned(layout.size(), layout.align()) }
                .cast::<u8>()
        };
        if !ptr.is_null() {
            crate::sampler::record_allocation(layout.size());
        }
        ptr
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
        let old_size = layout.size();
        let out = if is_mapped_block(ptr, old_size) {
            if new_size >= old_size {
                // SAFETY: `ptr` is a live mapped block of `old_size` bytes,
                // left live when the growth fails.
                unsafe { crate::c_abi::vec::mapped::try_remap(ptr, old_size, new_size) }
                    .unwrap_or(std::ptr::null_mut())
            } else if crate::c_abi::vec::mapped::is_mapped(new_size) {
                // A mapping shrunk to a size still mapped keeps its pages; its
                // free reads the mapping's own length.
                ptr
            } else {
                // SAFETY: `relocate` takes the caller's contract.
                unsafe { relocate(ptr, old_size, new_size, layout.align()) }
            }
        } else if new_size > old_size && takes_mapping(new_size, layout.align()) {
            // SAFETY: `relocate` takes the caller's contract.
            unsafe { relocate(ptr, old_size, new_size, layout.align()) }
        } else if layout.align() <= MI_BLOCK_ALIGN {
            // SAFETY: `ptr` is a live mimalloc block and every block it
            // hands back satisfies a word alignment.
            unsafe { libmimalloc_sys::mi_realloc(ptr.cast(), new_size) }.cast::<u8>()
        } else {
            // SAFETY: the caller upholds the contract, so `ptr` is a live
            // mimalloc block allocated with this alignment.
            unsafe { libmimalloc_sys::mi_realloc_aligned(ptr.cast(), new_size, layout.align()) }
                .cast::<u8>()
        };
        if !out.is_null() && new_size > layout.size() {
            crate::sampler::record_allocation(new_size - layout.size());
        }
        out
    }
}

/// Moves the live block at `ptr` of `old_size` bytes into a new block of
/// `new_size` bytes made as the global allocator's `alloc` would make it,
/// freeing the old one; null, with `ptr` still live, when no new block can be
/// had.
///
/// # Safety
///
/// `ptr` is a live block of this allocator of `old_size` bytes at `align`,
/// unused after a non-null answer.
#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
unsafe fn relocate(ptr: *mut u8, old_size: usize, new_size: usize, align: usize) -> *mut u8 {
    use std::alloc::GlobalAlloc;
    // SAFETY: `GlobalAlloc::realloc`'s contract makes `new_size` with `align` a
    // valid layout, and `old_size` the one `ptr` was made with.
    let (new_layout, old_layout) = unsafe {
        (
            std::alloc::Layout::from_size_align_unchecked(new_size, align),
            std::alloc::Layout::from_size_align_unchecked(old_size, align),
        )
    };
    // SAFETY: a non-zero layout, as `realloc`'s contract guarantees.
    let out = unsafe { GLOBAL_ALLOCATOR.alloc(new_layout) };
    if !out.is_null() {
        // SAFETY: both blocks are live and distinct, and each holds at least
        // the bytes copied.
        unsafe {
            std::ptr::copy_nonoverlapping(ptr, out, old_size.min(new_size));
            GLOBAL_ALLOCATOR.dealloc(ptr, old_layout);
        }
    }
    out
}

// The mimalloc options the runtime sets. `allocator_tests` below checks that
// each still reports its documented default, which catches a mimalloc update
// that renumbers them.
#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
const MI_OPTION_ARENA_EAGER_COMMIT: libmimalloc_sys::mi_option_t =
    libmimalloc_sys::mi_option_arena_eager_commit;
#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
const MI_OPTION_PURGE_DELAY: libmimalloc_sys::mi_option_t = libmimalloc_sys::mi_option_purge_delay;
#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
const MI_OPTION_ALLOW_THP: libmimalloc_sys::mi_option_t = libmimalloc_sys::mi_option_allow_thp;
#[cfg(all(
    any(test, target_os = "macos"),
    not(any(tsan, miri, fuzzing, target_arch = "wasm32"))
))]
const MI_OPTION_OS_TAG: libmimalloc_sys::mi_option_t = libmimalloc_sys::mi_option_os_tag;
#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
const MI_OPTION_ARENA_RESERVE: libmimalloc_sys::mi_option_t =
    libmimalloc_sys::mi_option_arena_reserve;
/// The first arena's reservation, in KiB: the smallest mimalloc makes, since it
/// rounds every arena up to the request plus one 32 MiB chunk of headroom.
/// Each run of eight later arenas reserves twice as much as the run before, so
/// a large heap still settles in a few dozen arenas, while a small program's
/// address space stays near what it uses rather than a gibibyte.
#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
const FIRST_ARENA_RESERVE_KIB: std::ffi::c_long = 64 * 1024;
// `VM_MEMORY_APPLICATION_SPECIFIC_1`. mimalloc's default tag, 100, is
// `VM_MEMORY_IOACCELERATOR`, so `vmmap` and `footprint` would file the heap
// as graphics memory.
#[cfg(all(target_os = "macos", not(any(tsan, asan, miri, fuzzing))))]
const HEAP_VM_TAG: std::os::raw::c_long = 240;

// Tags the heap's mappings as the program's own. A region keeps the tag it
// was mapped with, and the allocations of Rust's startup map mimalloc's
// first arena before `main`, so this runs from the image's initializers,
// before any of them. It reads the environment without allocating; a
// deployment that set `MIMALLOC_OS_TAG` keeps its own tag. AddressSanitizer
// builds leave it out: the redzone it pads each global with cannot sit in
// the initializer list.
#[cfg(all(target_os = "macos", not(any(tsan, asan, miri, fuzzing))))]
extern "C" fn tag_heap_before_main() {
    // SAFETY: getenv reads the environment the loader set up and answers
    // null or a NUL-terminated string; nothing writes it this early.
    if unsafe { libc::getenv(c"MIMALLOC_OS_TAG".as_ptr()) }.is_null() {
        // SAFETY: setting an option touches only mimalloc's static option
        // table, which needs no initialised allocator.
        unsafe { libmimalloc_sys::mi_option_set(MI_OPTION_OS_TAG, HEAP_VM_TAG) };
    }
}

#[cfg(all(target_os = "macos", not(any(tsan, asan, miri, fuzzing))))]
#[used]
#[unsafe(link_section = "__DATA,__mod_init_func")]
static TAG_HEAP_BEFORE_MAIN: extern "C" fn() = tag_heap_before_main;

// Factory defaults of the pinned options, captured the first time the
// allocator is configured - before `init_process_allocator` overwrites them.
// The index-shift guard reads this snapshot instead of a live
// `mi_option_get`: option state is process-global, so once any caller runs
// the init the live values read back as our tuned values, and the test runner
// orders tests non-deterministically. Snapshotting under the `OnceLock`
// before the first set makes the guard observe the true defaults regardless
// of ordering.
#[cfg(all(test, not(any(tsan, miri, fuzzing, target_arch = "wasm32"))))]
static MIMALLOC_OPTION_DEFAULTS: std::sync::OnceLock<OptionDefaults> = std::sync::OnceLock::new();

/// mimalloc's own defaults for the options the runtime sets.
#[cfg(all(test, not(any(tsan, miri, fuzzing, target_arch = "wasm32"))))]
#[derive(Debug, Clone, Copy)]
struct OptionDefaults {
    purge_delay: i64,
    allow_thp: i64,
    arena_eager_commit: i64,
    os_tag: i64,
    arena_reserve: i64,
}

/// Pristine defaults of the pinned mimalloc options, snapshotted once
/// before the first `init_process_allocator` call mutates them.
#[cfg(all(test, not(any(tsan, miri, fuzzing, target_arch = "wasm32"))))]
fn mimalloc_option_defaults() -> OptionDefaults {
    *MIMALLOC_OPTION_DEFAULTS.get_or_init(|| {
        // SAFETY: option get is thread-safe; the global allocator is mimalloc
        // in this build, initialised before any code reaches here.
        let get = |option| widen(unsafe { libmimalloc_sys::mi_option_get(option) });
        OptionDefaults {
            purge_delay: get(MI_OPTION_PURGE_DELAY),
            allow_thp: get(MI_OPTION_ALLOW_THP),
            arena_eager_commit: get(MI_OPTION_ARENA_EAGER_COMMIT),
            os_tag: get(MI_OPTION_OS_TAG),
            arena_reserve: get(MI_OPTION_ARENA_RESERVE),
        }
    })
}

/// Widens a mimalloc option value to `i64`, whatever width `c_long`
/// carries on the target (32 bits on LLP64 Windows, 64 elsewhere).
#[cfg(all(test, not(any(tsan, miri, fuzzing, target_arch = "wasm32"))))]
fn widen(value: impl Into<i64>) -> i64 {
    value.into()
}

/// Default mimalloc purge delay for release programs, in milliseconds.
///
/// How long memory handed back to the arena stays committed before it is
/// returned to the kernel: mimalloc's own default, the decay window in which a
/// freed large block is reused without a page fault per allocation. The
/// allocator applies an expired delay only when it is next called, so the
/// scheduler's watchdog calls it once per window
/// ([`purge_expired_allocator_memory`]) for a process that has gone quiet. Set
/// `GOS_ALLOC_PURGE_DELAY` to another millisecond value to tune it, or to `0`
/// to return memory the moment it is freed.
///
/// The value is read in place, without allocating: the allocator options are
/// set from a startup constructor that can run before mimalloc's own, and an
/// allocation made then is served from outside mimalloc's arenas.
#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
fn configured_purge_delay() -> std::os::raw::c_long {
    const DEFAULT: std::os::raw::c_long = 1000;
    #[cfg(unix)]
    {
        // SAFETY: the name is a NUL-terminated literal, and the answer is
        // either null or a NUL-terminated string the environment owns, read
        // here before anything can change the environment.
        let value = unsafe { libc::getenv(c"GOS_ALLOC_PURGE_DELAY".as_ptr()) };
        if value.is_null() {
            return DEFAULT;
        }
        // SAFETY: as above, `value` is a live NUL-terminated string.
        let value = unsafe { std::ffi::CStr::from_ptr(value) };
        parse_purge_delay(value.to_bytes()).unwrap_or(DEFAULT)
    }
    // Windows applies the options from `main`, after the allocator started,
    // so an allocation here would commit memory the run without the variable
    // never touches.
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Environment::GetEnvironmentVariableW;
        const NAME: [u16; 22] = {
            let ascii = b"GOS_ALLOC_PURGE_DELAY\0";
            let mut wide = [0u16; 22];
            let mut i = 0;
            while i < ascii.len() {
                wide[i] = ascii[i] as u16;
                i += 1;
            }
            wide
        };
        const WIDE_LEN: u32 = 32;
        let mut wide = [0u16; WIDE_LEN as usize];
        // SAFETY: `NAME` is NUL-terminated, and the buffer is writable for the
        // length passed.
        let len = unsafe { GetEnvironmentVariableW(NAME.as_ptr(), wide.as_mut_ptr(), WIDE_LEN) };
        // A length past the buffer is the size the value would need, and no
        // value that long is a delay.
        let Some(wide) = wide.get(..len as usize) else {
            return DEFAULT;
        };
        let mut ascii = [0u8; WIDE_LEN as usize];
        for (byte, &unit) in ascii.iter_mut().zip(wide) {
            *byte = u8::try_from(unit).unwrap_or(0);
        }
        parse_purge_delay(&ascii[..wide.len()]).unwrap_or(DEFAULT)
    }
    #[cfg(not(any(unix, windows)))]
    {
        DEFAULT
    }
}

/// The millisecond delay `text` spells, parsed without allocating.
#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
fn parse_purge_delay(text: &[u8]) -> Option<std::os::raw::c_long> {
    std::str::from_utf8(text).ok()?.parse().ok()
}

/// Configures the process allocator for a predictable memory footprint.
///
/// Keeps mimalloc's own purge delay, for the reason
/// `configured_purge_delay` gives. Set `GOS_ALLOC_PURGE_DELAY=0` to opt
/// into immediate return-to-OS behavior, or another millisecond value to
/// tune batching.
///
/// Compiled Gossamer programs reach this from their generated `main` via
/// `gos_rt_set_args` -> `runtime_init`; the `gos` binary (which links
/// this crate as an rlib and so shares the same mimalloc) calls it once
/// at startup so `gos` and the toolchain benefit too. Safe wrapper so
/// callers under `#![forbid(unsafe_code)]` (the `gos` `main`) can invoke
/// it. No-op under `ThreadSanitizer` and Miri, where the system
/// allocator is used.
///
/// Disables mimalloc's transparent-huge-page request. By default
/// mimalloc `madvise(MADV_HUGEPAGE)`s its arena memory, so on Linux with
/// THP in `madvise` mode the kernel backs even a tiny live set with
/// 2 MiB pages - a process whose heap fits in tens of KiB stays several
/// MiB resident - and mimalloc widens its minimal purge size to 2 MiB to
/// match. Disabling it costs no measurable wall-clock on our workloads and
/// keeps RSS proportional to the live set.
///
/// The heap's macOS tag, `mi_option_os_tag`, is set before `main` by
/// `tag_heap_before_main`.
pub fn init_process_allocator() {
    configure_allocator_options();
    // Settle the instrumentation switches before any user code runs: the
    // recording hooks gate on the flag this arms, so a switch read later,
    // from inside a hook, would never be read at all.
    crate::c_abi::ledger::init_instrumentation_from_env();
}

/// Sets the allocator options [`init_process_allocator`] documents, without
/// allocating, so a startup constructor that runs before the allocator's own
/// can call it.
pub(crate) fn configure_allocator_options() {
    #[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
    {
        // Capture the pristine defaults before overwriting the options we do
        // tune, so the index-shift guard test can still read them once this
        // has run.
        #[cfg(test)]
        let _ = mimalloc_option_defaults();
        // A program's static runtime archive brings in only the code it
        // reaches; this keeps the heap-tagging initializer in the link.
        #[cfg(all(target_os = "macos", not(asan)))]
        std::hint::black_box(TAG_HEAP_BEFORE_MAIN);
        // The arena options apply from the allocator's first allocation. A
        // `MIMALLOC_` variable for either arena option still takes precedence,
        // as mimalloc reads it in place of the default set here.
        // SAFETY: the option calls are thread-safe and valid any time after
        // the allocator initialised, which it has by the time `main` runs.
        unsafe {
            libmimalloc_sys::mi_option_set(MI_OPTION_ALLOW_THP, 0);
            // Commit arena memory as pages are first used rather than all at
            // once. Eager commit on an overcommitting kernel leaves every
            // thread's heap resident a whole page per size class it touches,
            // which a server with a thread per blocking task pays per thread.
            libmimalloc_sys::mi_option_set_default(MI_OPTION_ARENA_EAGER_COMMIT, 0);
            libmimalloc_sys::mi_option_set_default(
                MI_OPTION_ARENA_RESERVE,
                FIRST_ARENA_RESERVE_KIB,
            );
            libmimalloc_sys::mi_option_set(MI_OPTION_PURGE_DELAY, configured_purge_delay());
        }
    }
}

/// The allocator's purge delay: how long freed arena memory stays committed.
#[must_use]
pub fn allocator_purge_delay() -> std::time::Duration {
    #[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
    {
        // SAFETY: option reads are thread-safe once the allocator initialised.
        let ms = unsafe { libmimalloc_sys::mi_option_get(MI_OPTION_PURGE_DELAY) };
        std::time::Duration::from_millis(u64::try_from(ms).unwrap_or(0))
    }
    #[cfg(any(tsan, miri, fuzzing, target_arch = "wasm32"))]
    {
        std::time::Duration::ZERO
    }
}

/// Whether this process has started the thread that returns freed large
/// blocks to the system once the allocator's purge delay expires.
#[must_use]
pub fn memory_purger_running() -> bool {
    c_abi::vec::mapped::purger_running()
}

/// Returns to the kernel the freed memory whose purge delay has expired,
/// large vector buffers included.
///
/// The allocator applies an expired delay only from inside an allocation or a
/// free, so a process that has stopped allocating would hold memory it freed
/// indefinitely; a background thread calls this to apply it. A no-op in builds
/// that do not use mimalloc.
pub fn purge_expired_allocator_memory() {
    collect_process_allocator(false);
    c_abi::vec::purge_mapped_buffers();
    c_abi::rc::purge_retiring_slabs();
}

/// Hands the calling thread's freed allocator pages back to the kernel before
/// the thread blocks: `TCMalloc`'s `MarkThreadIdle`. Pages a thread's heap
/// holds are released only by that thread, so one that did its allocating and
/// then waits - a server's accept loop after startup, a worker between
/// requests, a window's event loop - would otherwise hold them for as long as
/// it waits.
///
/// Collects at most once per purge window, and on every call when the window
/// is zero. Answers `None` once this thread has collected, or how long until
/// it may when its last collect is more recent: a wait bounded by that answer
/// and followed by another call releases what the work since the last collect
/// freed.
#[must_use]
pub fn mark_thread_idle() -> Option<std::time::Duration> {
    mark_thread_idle_at(std::time::Instant::now())
}

/// [`mark_thread_idle`] for a caller that has just read the time, `now`.
pub(crate) fn mark_thread_idle_at(now: std::time::Instant) -> Option<std::time::Duration> {
    let window = allocator_purge_delay();
    thread_local! {
        static LAST_IDLE_COLLECT: std::cell::Cell<Option<std::time::Instant>> =
            const { std::cell::Cell::new(None) };
    }
    LAST_IDLE_COLLECT.with(|last| {
        let left = idle_collect_deferral(last.get(), now, window);
        if left.is_none() {
            collect_process_allocator(true);
            last.set(Some(now));
        }
        left
    })
}

/// How long a thread that last collected at `last` waits before it may
/// collect again at `now`; `None` when it may collect at once.
fn idle_collect_deferral(
    last: Option<std::time::Instant>,
    now: std::time::Instant,
    window: std::time::Duration,
) -> Option<std::time::Duration> {
    last.and_then(|at| window.checked_sub(now.saturating_duration_since(at)))
        .filter(|left| !left.is_zero())
}

/// Forces the process allocator to collect abandoned heaps and purge eligible
/// pages. This is a no-op in builds that do not use mimalloc.
pub fn collect_process_allocator(force: bool) {
    #[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
    {
        // SAFETY: `mi_collect` is process-global and thread-safe in mimalloc.
        unsafe { libmimalloc_sys::mi_collect(force) };
    }
    #[cfg(any(tsan, miri, fuzzing, target_arch = "wasm32"))]
    {
        let _ = force;
    }
}

/// The Gossamer release this runtime belongs to, as `runtime::version()` answers it.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub mod accept;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod batch_send;
pub mod builtins;
pub mod c_abi;
pub mod canonical_path;
pub mod clock;
pub mod codec;
pub mod comptime_inputs;
pub mod comptime_paths;
pub mod comptime_policy;
pub mod coverage;
pub mod crc32c;
pub mod crypto_interop;
#[cfg(not(target_arch = "wasm32"))]
pub mod crypto_keys;
pub mod dir_scan;
pub mod file_lock;
pub mod file_read;
pub mod float_parse;
pub mod fs_mode;
pub mod fs_ops;
pub mod http_status;
#[cfg(not(target_arch = "wasm32"))]
pub mod image_ops;
pub mod listen;
pub mod mail_address;
pub mod memory_limit;
pub mod netip_prefix;
#[cfg(not(target_arch = "wasm32"))]
pub mod netpoll;
pub mod open_file;
pub mod path_grammar;
pub mod rational;
pub mod templates;
// musl's own routines are replaced there; the tests run on every x86_64
// host. Inline assembly is not something Miri interprets.
#[cfg(not(target_arch = "wasm32"))]
pub mod dns;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod drain;
#[cfg(all(target_arch = "x86_64", not(miri), any(target_env = "musl", test)))]
mod mem_x86_64;
pub mod ordered;
pub mod platform;
pub mod pprof;
pub mod preempt;
pub mod race;
pub mod replay;
pub mod safe_daemon;
pub mod safe_env;
pub mod safe_priority;
pub mod safe_spawn;
pub mod sampler;
pub mod sched;
#[cfg(not(target_arch = "wasm32"))]
pub mod tls_provider;
#[cfg(not(target_arch = "wasm32"))]
pub mod tls_server;
// The process-global scheduler singleton ties together OS worker
// threads and a mio netpoller. The wasm playground links a
// cooperative single-threaded equivalent (eager goroutines; a
// would-be block diverges through `gossamer_coro::suspend`).
// A wasm build has no threads to run blocking operations on.
#[cfg(not(target_arch = "wasm32"))]
pub mod blocking_pool;
#[cfg(target_arch = "wasm32")]
#[path = "blocking_pool_wasm.rs"]
pub mod blocking_pool;
#[cfg(not(target_arch = "wasm32"))]
pub mod sched_global;
#[cfg(target_arch = "wasm32")]
#[path = "sched_global_wasm.rs"]
pub mod sched_global;
pub mod sigquit;
pub mod sql;
pub mod sql_migrate;
pub mod sql_pool;
pub mod stack_guard;
pub mod symbols;
pub mod value;
pub mod wake;
pub mod ws_upgrade;
pub mod yaml_node;

// `http2_server` pulls h2 / tokio, which have no wasm32 build; the wasm VM
// never serves HTTP/2.
#[cfg(not(target_arch = "wasm32"))]
pub mod http2_server;

// Re-export preempt-check FFI symbols so JIT-side
// `rt::gos_rt_preempt_check{,_and_yield}` lookups resolve through
// the crate root rather than the `preempt` submodule path. The
// `#[unsafe(no_mangle)]` attribute on each function gives the
// linker a single canonical symbol; the re-export only affects the
// Rust-side path.
pub use preempt::{gos_rt_preempt_check, gos_rt_preempt_check_and_yield};
pub use value::{
    GossamerValue, SINGLETON_FALSE, SINGLETON_TRUE, SINGLETON_UNIT, TAG_FLOAT, TAG_HEAP,
    TAG_IMMEDIATE, TAG_MASK, TAG_SINGLETON, fits_i56, from_f64, from_heap_handle, from_i64,
    from_singleton, tag_of, to_f64, to_heap_handle, to_i64, to_singleton,
};

#[cfg(all(test, not(any(tsan, miri, fuzzing, target_arch = "wasm32"))))]
mod allocator_tests {
    /// Guards the option numbers [`super::init_process_allocator`] sets,
    /// such as `mi_option_purge_delay` and `mi_option_allow_thp`. The
    /// documented defaults are 1000 ms and 1 (Android, the one platform
    /// defaulting `allow_thp` to 0, is not a target); if a mimalloc bump
    /// shifts the enum so either index names a different option, its
    /// default check fails loudly - the signal to re-verify the indices
    /// for the new version. The defaults come from
    /// [`super::mimalloc_option_defaults`], which snapshots them before the
    /// first init overwrites them, so this stays correct regardless of
    /// whether another test has already configured the process-global
    /// allocator.
    #[test]
    fn allocator_option_indices_are_pinned_and_settable() {
        let super::OptionDefaults {
            purge_delay: purge_default,
            allow_thp: thp_default,
            arena_eager_commit: eager_default,
            os_tag: tag_default,
            arena_reserve: reserve_default,
        } = super::mimalloc_option_defaults();
        assert_eq!(
            reserve_default,
            1024 * 1024,
            "mimalloc option 23 default is {reserve_default}, expected the 1 GiB \
             arena_reserve default (in KiB) - the enum likely shifted; re-verify the \
             mi_option_arena_reserve index for the current mimalloc version",
        );
        assert_eq!(
            purge_default, 1000,
            "mimalloc option 15 default is {purge_default}, expected the 1000 ms \
             purge_delay default - the enum likely shifted; re-verify the \
             mi_option_purge_delay index for the current mimalloc version",
        );
        assert_eq!(
            thp_default, 1,
            "mimalloc option 43 default is {thp_default}, expected the allow_thp \
             default of 1 - the enum likely shifted; re-verify the \
             mi_option_allow_thp index for the current mimalloc version",
        );
        assert_eq!(
            eager_default, 2,
            "mimalloc option 4 default is {eager_default}, expected the arena_eager_commit \
             default of 2 - the enum likely shifted; re-verify the \
             mi_option_arena_eager_commit index for the current mimalloc version",
        );
        // macOS tags the heap before `main`, so its first reading is already
        // the program's tag; elsewhere the option keeps mimalloc's default.
        #[cfg(any(not(target_os = "macos"), asan))]
        assert_eq!(
            tag_default, 100,
            "mimalloc option 18 default is {tag_default}, expected the os_tag \
             default of 100 - the enum likely shifted; re-verify the \
             mi_option_os_tag index for the current mimalloc version",
        );
        #[cfg(all(target_os = "macos", not(asan)))]
        if std::env::var_os("MIMALLOC_OS_TAG").is_none() {
            assert_eq!(
                tag_default,
                super::HEAP_VM_TAG,
                "the heap is tagged as the program's own before main",
            );
        }
        super::init_process_allocator();
        // SAFETY: option get is thread-safe; the global allocator is mimalloc
        // in a non-tsan build, so it is initialised here.
        let purge = unsafe { libmimalloc_sys::mi_option_get(super::MI_OPTION_PURGE_DELAY) };
        let expected_purge = super::configured_purge_delay();
        assert_eq!(
            purge, expected_purge,
            "init_process_allocator must set purge_delay to the configured release value"
        );
        // SAFETY: option get is thread-safe; the global allocator is mimalloc
        // in a non-tsan build, so it is initialised here.
        let thp = unsafe { libmimalloc_sys::mi_option_get(super::MI_OPTION_ALLOW_THP) };
        assert_eq!(thp, 0, "init_process_allocator must set allow_thp to 0");
        if std::env::var_os("MIMALLOC_ARENA_RESERVE").is_none() {
            // SAFETY: option get is thread-safe once the allocator initialised.
            let reserve = unsafe { libmimalloc_sys::mi_option_get(super::MI_OPTION_ARENA_RESERVE) };
            assert_eq!(reserve, super::FIRST_ARENA_RESERVE_KIB);
        }
    }

    #[test]
    fn a_thread_marked_idle_again_within_the_window_learns_when_to_call_back() {
        let window = super::allocator_purge_delay();
        let marking = std::thread::spawn(move || {
            let first = super::mark_thread_idle();
            let second = super::mark_thread_idle();
            (first, second)
        });
        let Ok((first, second)) = marking.join() else {
            panic!("the marking thread panicked");
        };
        assert_eq!(first, None, "a thread's first idle mark collects at once");
        if window.is_zero() {
            assert_eq!(
                second, None,
                "with no purge delay every mark collects at once"
            );
        } else {
            assert!(
                second.is_some_and(|due| !due.is_zero() && due <= window),
                "a second mark inside the window answers when the deferred collect is due, \
                 got {second:?} for a window of {window:?}"
            );
        }
    }

    #[test]
    fn an_idle_collect_waits_out_the_window_and_never_waits_without_one() {
        use std::time::{Duration, Instant};
        let at = Instant::now();
        let window = Duration::from_secs(1);
        let deferral = super::idle_collect_deferral;
        assert_eq!(
            deferral(None, at, window),
            None,
            "a first collect runs at once"
        );
        assert_eq!(
            deferral(Some(at), at + Duration::from_millis(400), window),
            Some(Duration::from_millis(600)),
            "a collect inside the window waits for the rest of it"
        );
        assert_eq!(
            deferral(Some(at), at + window, window),
            None,
            "the window has passed"
        );
        assert_eq!(
            deferral(Some(at), at, Duration::ZERO),
            None,
            "with no purge delay every mark collects"
        );
    }
}

#[cfg(all(
    test,
    any(unix, windows),
    not(any(tsan, miri, fuzzing, target_arch = "wasm32"))
))]
mod mapped_allocation_tests {
    use super::is_mapped_block;
    use crate::c_abi::vec::mapped::MAPPED_BYTES;

    /// A large `Vec` the runtime's own code grows is a mapping of its own,
    /// grown in place with its contents kept, and goes back to mimalloc once
    /// it shrinks below the mapped size.
    #[test]
    fn a_large_rust_buffer_grows_as_a_mapping_and_shrinks_back_to_the_allocator() {
        let mut v: Vec<u64> = Vec::with_capacity(MAPPED_BYTES / 8);
        assert!(is_mapped_block(v.as_ptr().cast(), v.capacity() * 8));
        v.extend(0..(MAPPED_BYTES as u64 / 8) * 3);
        assert!(is_mapped_block(v.as_ptr().cast(), v.capacity() * 8));
        assert!(v.iter().enumerate().all(|(i, &x)| x == i as u64));
        v.truncate(16);
        v.shrink_to_fit();
        assert!(!is_mapped_block(v.as_ptr().cast(), v.capacity() * 8));
        assert_eq!(v, (0..16).collect::<Vec<u64>>());
    }

    /// A small buffer that grows past the mapped size moves into a mapping,
    /// and a zeroed one of that size stays with mimalloc, which hands out
    /// zeroed pages already.
    #[test]
    fn a_buffer_crossing_the_mapped_size_moves_and_a_zeroed_one_stays() {
        let mut v: Vec<u8> = b"keep me".to_vec();
        v.resize(MAPPED_BYTES * 2, 7);
        assert!(is_mapped_block(v.as_ptr(), v.capacity()));
        assert_eq!(&v[..7], b"keep me");
        assert!(v[7..].iter().all(|&b| b == 7));

        let zeroed = vec![0u8; MAPPED_BYTES * 2];
        assert!(!is_mapped_block(zeroed.as_ptr(), zeroed.capacity()));
        assert!(zeroed.iter().all(|&b| b == 0));
    }
}
