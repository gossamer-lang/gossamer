//! Vec element buffers and string bodies large enough to take straight from
//! the kernel.
//!
//! A doubling vector hands back every buffer it outgrows. Inside the
//! allocator those buffers stay committed for its purge delay, and the next
//! phase of a program reuses them only where its own sizes happen to fit the
//! holes they left, so two spellings of the same program can differ in peak
//! memory by whole buffers. A mapped buffer is a region of its own instead:
//! it grows in place (`mremap` on Linux), and once freed it waits in a small
//! cache from which any later large buffer is served, resized to fit, with
//! the pages it already touched. A cached mapping goes back to the kernel
//! after the allocator's purge delay, or sooner when a request the cache
//! cannot serve needs new pages.

use std::time::Instant;

/// Buffers of at least this many bytes are mapped. Below it the allocator's
/// own size classes serve and reuse them well.
#[cfg(all(
    any(unix, windows),
    not(any(tsan, miri, fuzzing, target_arch = "wasm32"))
))]
pub(crate) const MAPPED_BYTES: usize = 1 << 20;

/// No mapping without a kernel to ask, or under a sanitizer that must see
/// every allocation through the allocator.
#[cfg(not(all(
    any(unix, windows),
    not(any(tsan, miri, fuzzing, target_arch = "wasm32"))
)))]
pub(crate) const MAPPED_BYTES: usize = usize::MAX;

/// Where a mapped buffer starts in its mapping: one cache line in, past the
/// word at the mapping's start that records the mapping's length, so the
/// buffer is aligned to a cache line.
const OFFSET: usize = 64;

/// The alignment every mapped buffer has.
#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
pub(crate) const BUFFER_ALIGN: usize = OFFSET;

/// Whether a buffer of `bytes` is mapped. The decision depends on the size
/// alone, so the free of a buffer, which passes the size it was allocated
/// with, reaches the same branch as its allocation.
#[inline]
pub(crate) fn is_mapped(bytes: usize) -> bool {
    bytes >= MAPPED_BYTES
}

/// Whether `p` sits where a mapped buffer starts: [`OFFSET`] bytes into a
/// page. A mapped buffer always does, and from such an address the bytes
/// back to its page's start lie on the page `p` is on.
#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
#[inline]
pub(crate) fn has_buffer_shape(p: *const u8) -> bool {
    let into_page = (p as usize) % page_size();
    MAPPED_BYTES != usize::MAX && into_page == OFFSET
}

/// The length a mapping holding `bytes` of buffer needs: whole pages.
fn needed_len(bytes: usize) -> usize {
    let page = page_size();
    bytes
        .saturating_add(OFFSET)
        .div_ceil(page)
        .saturating_mul(page)
}

/// The mapping a buffer at `p` lives in, and its length. The buffer starts
/// less than a page into its mapping, whose first word records the length.
///
/// # Safety
///
/// `p` is a buffer [`map`] or [`remap`] answered and has not been freed.
unsafe fn mapping_of(p: *mut u8) -> (*mut u8, usize) {
    let into_page = (p as usize) % page_size();
    // SAFETY: the mapping starts at the page `p` is on, and its first word
    // is the length.
    unsafe {
        let base = p.sub(into_page);
        (base, base.cast::<usize>().read())
    }
}

/// The buffer `offset` bytes into a mapping at `base` of `len` bytes, its
/// length word written.
///
/// # Safety
///
/// `base` is a writable mapping of `len` bytes, and `len` covers `offset`
/// and the buffer the caller places there.
unsafe fn buffer_in(base: *mut u8, len: usize, offset: usize) -> *mut u8 {
    // SAFETY: the mapping holds at least `OFFSET >= offset` bytes.
    unsafe {
        base.cast::<usize>().write(len);
        base.add(offset)
    }
}

/// Bytes a mapped buffer at `p` can hold, the slack of its mapping included.
///
/// # Safety
///
/// `p` is a live buffer [`map`] or [`remap`] answered.
pub(crate) unsafe fn usable(p: *const u8) -> usize {
    // SAFETY: forwarded from the caller.
    let (base, len) = unsafe { mapping_of(p.cast_mut()) };
    len - (p as usize - base as usize)
}

/// A mapped buffer of at least `bytes`, for a vector whose size is known: a
/// larger cached mapping that serves it gives back the pages past `bytes`.
pub(crate) fn map(bytes: usize) -> *mut u8 {
    try_map(bytes, false).unwrap_or_else(|| out_of_memory(bytes))
}

/// A mapped buffer of at least `bytes` for a vector growing geometrically. A
/// larger cached mapping that serves it is kept whole, so the growth that
/// follows stays in place, in pages already touched.
pub(crate) fn map_growing(bytes: usize) -> *mut u8 {
    try_map(bytes, true).unwrap_or_else(|| out_of_memory(bytes))
}

/// [`map`], or with `keep_tail` [`map_growing`], answering `None` when the
/// system has no memory to map rather than panicking, as an allocator must.
pub(crate) fn try_map(bytes: usize, keep_tail: bool) -> Option<*mut u8> {
    let need = needed_len(bytes);
    let (base, len) = if let Some(cached) = take_cached(need, keep_tail) {
        cached
    } else {
        let fresh = os::map(need);
        if fresh.is_null() {
            return None;
        }
        (fresh, need)
    };
    // SAFETY: `base` is a writable mapping of `len` bytes, which `needed_len`
    // sized for the buffer at `OFFSET`.
    Some(unsafe { buffer_in(base, len, OFFSET) })
}

/// Frees a mapped buffer: into the cache while the allocator holds freed
/// memory at all, back to the kernel otherwise.
///
/// # Safety
///
/// `p` is a live buffer [`map`] or [`remap`] answered, unused after the call.
pub(crate) unsafe fn unmap(p: *mut u8) {
    // SAFETY: forwarded from the caller.
    if unsafe { cache_or_release(p) } {
        ensure_purger(crate::allocator_purge_delay());
    }
}

/// [`unmap`] for the process's global allocator, which makes no thread: a
/// thread is not made from inside an allocation call, which may run in a
/// forked child, during a thread's or the process's teardown, or under a lock
/// the thread start needs. The mapping waits in the cache only while the
/// standing purger is there to return it once its delay expires, and goes
/// back to the kernel at once otherwise.
///
/// # Safety
///
/// As [`unmap`].
#[cfg(not(any(tsan, miri, fuzzing, target_arch = "wasm32")))]
pub(crate) unsafe fn unmap_from_allocator(p: *mut u8) {
    let Some(purger) = standing_purger() else {
        // SAFETY: forwarded from the caller.
        let (base, len) = unsafe { mapping_of(p) };
        // SAFETY: `base` is a whole live mapping of `len` bytes, now unused.
        unsafe { os::unmap(base, len) };
        return;
    };
    // SAFETY: forwarded from the caller.
    if unsafe { cache_or_release(p) } {
        purger.unpark();
    }
}

/// The purger started at program startup, and the id of the process that
/// started it: a forked child has no such thread.
static STANDING_PURGER: std::sync::OnceLock<Option<(std::thread::Thread, u32)>> =
    std::sync::OnceLock::new();

/// Starts the thread that returns freed memory once its purge delay expires,
/// parked while none waits, unless it runs or freed memory waits for no
/// delay. Called where a thread can be made, at program startup: memory the
/// global allocator frees can then wait in the cache, since waking a parked
/// thread makes no allocation.
pub(crate) fn start_standing_purger() {
    if crate::allocator_purge_delay().is_zero() {
        return;
    }
    STANDING_PURGER.get_or_init(|| {
        std::thread::Builder::new()
            .name("gos-purge".to_string())
            .stack_size(64 << 10)
            .spawn(|| {
                loop {
                    if pending() {
                        std::thread::sleep(crate::allocator_purge_delay());
                        crate::purge_expired_allocator_memory();
                    } else {
                        // An unpark that comes before this park makes it return at once.
                        std::thread::park();
                    }
                }
            })
            .ok()
            .map(|handle| (handle.thread().clone(), std::process::id()))
    });
}

/// The standing purger, when this process started one.
fn standing_purger() -> Option<&'static std::thread::Thread> {
    let (thread, pid) = STANDING_PURGER.get()?.as_ref()?;
    (*pid == std::process::id()).then_some(thread)
}

/// Puts the mapping of the buffer `p` in the cache, answering `true`, or
/// returns it to the kernel at once when freed memory waits for no delay.
///
/// # Safety
///
/// As [`unmap`].
unsafe fn cache_or_release(p: *mut u8) -> bool {
    // SAFETY: forwarded from the caller.
    let (base, len) = unsafe { mapping_of(p) };
    let delay = crate::allocator_purge_delay();
    if delay.is_zero() {
        // SAFETY: `base` is a whole live mapping of `len` bytes, now unused.
        unsafe { os::unmap(base, len) };
        return false;
    }
    let mut cache = CACHE.lock();
    expire(&mut cache, delay);
    cache.push(Cached {
        base,
        len,
        freed_at: Instant::now(),
    });
    true
}

/// Whether freed memory waits for its purge delay: a cached mapping or a
/// retiring arena slab.
fn pending() -> bool {
    !CACHE.lock().is_empty() || crate::c_abi::rc::retiring_slabs_pending()
}

/// Whether a purger thread is running.
static PURGER_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Starts the thread that returns cached mappings once their delay expires,
/// unless one is running. A process that frees a large buffer and then waits
/// (on a sleep, a channel, or its input) makes no allocator call that would
/// apply the delay, and the scheduler's watchdog runs only once goroutines
/// do; this thread covers it, and exits once the cache is empty.
pub(crate) fn ensure_purger(delay: std::time::Duration) {
    use std::sync::atomic::Ordering;
    if let Some(purger) = standing_purger() {
        purger.unpark();
        return;
    }
    if PURGER_RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("gos-purge".to_string())
        .stack_size(64 << 10)
        .spawn(move || {
            loop {
                std::thread::sleep(delay);
                crate::purge_expired_allocator_memory();
                if pending() {
                    continue;
                }
                PURGER_RUNNING.store(false, Ordering::Release);
                // Memory freed between the check and the store saw a running
                // purger and started none, so this one keeps going.
                if !pending() || PURGER_RUNNING.swap(true, Ordering::AcqRel) {
                    return;
                }
            }
        });
    if spawned.is_err() {
        // Without a thread the cache still empties at the next large
        // allocation or free, or from the watchdog.
        PURGER_RUNNING.store(false, Ordering::Release);
    }
}

/// Grows a mapped buffer to hold `new` bytes, keeping its first `old`.
///
/// # Safety
///
/// `p` is a live buffer [`map`] or [`remap`] answered holding `old` bytes,
/// `new > old`, and `p` is not used after the call.
pub(crate) unsafe fn remap(p: *mut u8, old: usize, new: usize) -> *mut u8 {
    // SAFETY: forwarded from the caller.
    unsafe { try_remap(p, old, new) }.unwrap_or_else(|| out_of_memory(new))
}

/// [`remap`], answering `None` when the system has no memory for the larger
/// mapping, in which case `p` is left as it was, still live.
///
/// # Safety
///
/// As [`remap`], except that `p` stays usable when the answer is `None`.
pub(crate) unsafe fn try_remap(p: *mut u8, old: usize, new: usize) -> Option<*mut u8> {
    // SAFETY: forwarded from the caller.
    let (base, len) = unsafe { mapping_of(p) };
    let offset = p as usize - base as usize;
    let need = needed_len(new);
    if need <= len {
        return Some(p);
    }
    // SAFETY: `base` is a whole live mapping of `len` bytes holding the
    // buffer's `old` bytes `offset` bytes in, unused after a growth.
    let (base, len) = unsafe { os::grow(base, len, need, offset + old) }?;
    // SAFETY: `base` is a writable mapping of `len` bytes; the buffer keeps
    // its offset, so its bytes stay where the growth copied them.
    Some(unsafe { buffer_in(base, len, offset) })
}

/// Returns to the kernel every cached mapping freed longer ago than the
/// allocator's purge delay. The scheduler's watchdog calls this, through
/// `purge_expired_allocator_memory`, for a process that has gone quiet.
pub(crate) fn purge_expired() {
    let mut cache = CACHE.lock();
    expire(&mut cache, crate::allocator_purge_delay());
}

struct Cached {
    base: *mut u8,
    len: usize,
    freed_at: Instant,
}

/// Freed mappings, oldest first.
struct Cache(Vec<Cached>);

// SAFETY: a cached mapping is owned by the cache alone; its address is
// handed to exactly one taker, under the lock.
unsafe impl Send for Cache {}

impl std::ops::Deref for Cache {
    type Target = Vec<Cached>;
    fn deref(&self) -> &Vec<Cached> {
        &self.0
    }
}

impl std::ops::DerefMut for Cache {
    fn deref_mut(&mut self) -> &mut Vec<Cached> {
        &mut self.0
    }
}

static CACHE: parking_lot::Mutex<Cache> = parking_lot::const_mutex(Cache(Vec::new()));

fn expire(cache: &mut Cache, delay: std::time::Duration) {
    cache.retain(|c| {
        if c.freed_at.elapsed() < delay {
            return true;
        }
        // SAFETY: a cached mapping is whole, live, and referenced by nothing.
        unsafe { os::unmap(c.base, c.len) };
        false
    });
}

/// A cached mapping of at least `need` bytes: the smallest that fits, or the
/// largest grown to fit. Unless `keep_tail`, a fitting mapping gives back its
/// pages past `need`: a buffer of known size would otherwise carry the pages
/// an earlier buffer touched into its own peak, where a growing one reaches
/// them anyway.
///
/// Growing one means asking the kernel for pages while others sit cached, so
/// first the oldest other cached mappings, together at least as large as the
/// growth, go back: the cache never adds to a peak that a request it cannot
/// serve has to raise anyway.
fn take_cached(need: usize, keep_tail: bool) -> Option<(*mut u8, usize)> {
    take_from(&CACHE, need, keep_tail)
}

/// [`take_cached`] from `cache`.
fn take_from(
    cache: &parking_lot::Mutex<Cache>,
    need: usize,
    keep_tail: bool,
) -> Option<(*mut u8, usize)> {
    let mut cache = cache.lock();
    expire(&mut cache, crate::allocator_purge_delay());
    let fits = cache
        .iter()
        .enumerate()
        .filter(|(_, c)| c.len >= need)
        .min_by_key(|(_, c)| c.len)
        .map(|(i, _)| i);
    if let Some(i) = fits {
        let entry = cache.remove(i);
        drop(cache);
        if keep_tail {
            return Some((entry.base, entry.len));
        }
        // SAFETY: the cached mapping is whole, live, and now owned here, and
        // `need` is a whole number of pages no larger than it.
        let len = unsafe { os::trim(entry.base, entry.len, need) };
        return Some((entry.base, len));
    }
    let largest = cache
        .iter()
        .enumerate()
        .max_by_key(|(_, c)| c.len)
        .map(|(i, _)| i)?;
    let entry = cache.remove(largest);
    let mut released = 0;
    while released < need - entry.len && !cache.is_empty() {
        let oldest = cache.remove(0);
        released += oldest.len;
        // SAFETY: a cached mapping is whole, live, and referenced by nothing.
        unsafe { os::unmap(oldest.base, oldest.len) };
    }
    drop(cache);
    // SAFETY: the cached mapping is whole, live, and now owned here; its
    // contents are dead, so nothing of it needs keeping.
    let grown = unsafe { os::grow(entry.base, entry.len, need, 0) };
    if grown.is_none() {
        // SAFETY: the growth left the mapping whole, and nothing references it.
        unsafe { os::unmap(entry.base, entry.len) };
    }
    grown
}

/// The process cannot continue without the buffer it asked for; report it the
/// way the global allocator reports an exhausted heap.
fn out_of_memory(bytes: usize) -> ! {
    crate::c_abi::panic::out_of_memory(bytes)
}

#[cfg(all(unix, not(any(tsan, miri, fuzzing, target_arch = "wasm32"))))]
fn page_size() -> usize {
    static PAGE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *PAGE.get_or_init(|| {
        // SAFETY: `sysconf` reads a process constant.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        usize::try_from(page).unwrap_or(4096).max(4096)
    })
}

/// `VirtualAlloc` hands out whole allocation-granularity regions.
#[cfg(all(windows, not(any(tsan, miri, fuzzing))))]
fn page_size() -> usize {
    65536
}

#[cfg(not(all(
    any(unix, windows),
    not(any(tsan, miri, fuzzing, target_arch = "wasm32"))
)))]
fn page_size() -> usize {
    4096
}

#[cfg(all(unix, not(any(tsan, miri, fuzzing, target_arch = "wasm32"))))]
mod os {
    /// A fresh, zeroed, writable mapping of `len` bytes, or null when the
    /// kernel has none.
    pub(super) fn map(len: usize) -> *mut u8 {
        // SAFETY: an anonymous private mapping at a kernel-chosen address
        // touches no existing memory.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return std::ptr::null_mut();
        }
        p.cast()
    }

    /// # Safety
    ///
    /// `base` is a whole live mapping of `len` bytes, unused after the call.
    pub(super) unsafe fn unmap(base: *mut u8, len: usize) {
        // SAFETY: forwarded from the caller.
        unsafe { libc::munmap(base.cast(), len) };
    }

    /// Gives the pages of a mapping of `len` bytes past its first `keep`
    /// back to the kernel, answering the mapping's length after.
    ///
    /// # Safety
    ///
    /// `base` is a whole live mapping of `len` bytes, `keep <= len` is a
    /// whole number of pages, and nothing reads past `keep`.
    pub(super) unsafe fn trim(base: *mut u8, len: usize, keep: usize) -> usize {
        if keep >= len {
            return len;
        }
        // SAFETY: the tail is a whole-page range inside the caller's mapping.
        let unmapped = unsafe { libc::munmap(base.add(keep).cast(), len - keep) } == 0;
        if unmapped { keep } else { len }
    }

    /// Grows a mapping of `len` bytes to `need`, keeping its first `keep`
    /// bytes; the kernel moves the pages rather than copying them. `None`
    /// when the kernel cannot, with the mapping left as it was.
    ///
    /// # Safety
    ///
    /// `base` is a whole live mapping of `len < need` bytes, unused after a
    /// growth.
    #[cfg(target_os = "linux")]
    pub(super) unsafe fn grow(
        base: *mut u8,
        len: usize,
        need: usize,
        _keep: usize,
    ) -> Option<(*mut u8, usize)> {
        // SAFETY: forwarded from the caller; `MREMAP_MAYMOVE` may relocate
        // the mapping, whose old address is not used after.
        let p = unsafe { libc::mremap(base.cast(), len, need, libc::MREMAP_MAYMOVE) };
        (p != libc::MAP_FAILED).then_some((p.cast(), need))
    }

    /// Grows a mapping of `len` bytes to `need` through a fresh mapping,
    /// copying its first `keep` bytes, where the kernel cannot move pages.
    /// `None` when the kernel has no fresh mapping, with the old one kept.
    ///
    /// # Safety
    ///
    /// `base` is a whole live mapping of `len < need` bytes, unused after a
    /// growth.
    #[cfg(not(target_os = "linux"))]
    pub(super) unsafe fn grow(
        base: *mut u8,
        len: usize,
        need: usize,
        keep: usize,
    ) -> Option<(*mut u8, usize)> {
        let p = map(need);
        if p.is_null() {
            return None;
        }
        // SAFETY: `base` holds `len >= keep` bytes and `p` `need > len`;
        // distinct mappings.
        unsafe {
            std::ptr::copy_nonoverlapping(base, p, keep);
            unmap(base, len);
        }
        Some((p, need))
    }
}

#[cfg(all(windows, not(any(tsan, miri, fuzzing))))]
mod os {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc,
        VirtualFree,
    };

    /// A fresh, zeroed, writable region of `len` bytes, or null when the
    /// system has none.
    pub(super) fn map(len: usize) -> *mut u8 {
        // SAFETY: reserving and committing fresh pages at a system-chosen
        // address touches no existing memory.
        let p = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                len,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            )
        };
        p.cast()
    }

    /// # Safety
    ///
    /// `base` is the base of a whole live region, unused after the call.
    pub(super) unsafe fn unmap(base: *mut u8, _len: usize) {
        // SAFETY: `MEM_RELEASE` with size 0 frees the region `base` starts.
        unsafe { VirtualFree(base.cast(), 0, MEM_RELEASE) };
    }

    /// Hands the pages past `keep` back to the system, answering the length
    /// still committed. The reservation itself is released only whole, which
    /// `unmap` does whatever length it is given.
    ///
    /// # Safety
    ///
    /// `base` is a whole live mapping of `len` bytes, `keep <= len` is a
    /// whole number of pages, and nothing reads past `keep`.
    pub(super) unsafe fn trim(base: *mut u8, len: usize, keep: usize) -> usize {
        if keep == len {
            return len;
        }
        // SAFETY: the tail is a whole-page range of committed pages inside
        // the caller's reservation.
        let decommitted =
            unsafe { VirtualFree(base.add(keep).cast(), len - keep, MEM_DECOMMIT) } != 0;
        if decommitted { keep } else { len }
    }

    /// Grows a region of `len` bytes to `need` through a fresh region,
    /// copying its first `keep` bytes.
    ///
    /// # Safety
    ///
    /// `base` is a whole live region of `len < need` bytes, unused after.
    pub(super) unsafe fn grow(
        base: *mut u8,
        len: usize,
        need: usize,
        keep: usize,
    ) -> Option<(*mut u8, usize)> {
        let p = map(need);
        if p.is_null() {
            return None;
        }
        // SAFETY: `base` holds `len >= keep` bytes and `p` `need > len`;
        // distinct regions.
        unsafe {
            std::ptr::copy_nonoverlapping(base, p, keep);
            unmap(base, len);
        }
        Some((p, need))
    }
}

/// Builds without a mapping primitive never classify a buffer as mapped, so
/// nothing here is reached.
#[cfg(not(all(
    any(unix, windows),
    not(any(tsan, miri, fuzzing, target_arch = "wasm32"))
)))]
mod os {
    pub(super) fn map(_len: usize) -> *mut u8 {
        std::ptr::null_mut()
    }

    /// # Safety
    ///
    /// Never called: no buffer is mapped in this build.
    pub(super) unsafe fn unmap(_base: *mut u8, _len: usize) {}

    /// # Safety
    ///
    /// Never called: no buffer is mapped in this build.
    pub(super) unsafe fn trim(_base: *mut u8, len: usize, _keep: usize) -> usize {
        len
    }

    /// # Safety
    ///
    /// Never called: no buffer is mapped in this build.
    pub(super) unsafe fn grow(
        _base: *mut u8,
        _len: usize,
        need: usize,
        _keep: usize,
    ) -> Option<(*mut u8, usize)> {
        let _ = need;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_grown_mapping_keeps_its_bytes() {
        assert!(!is_mapped(MAPPED_BYTES.saturating_sub(1)));
        if MAPPED_BYTES == usize::MAX {
            return;
        }
        let p = map(MAPPED_BYTES);
        // SAFETY: `p` holds at least `MAPPED_BYTES` bytes.
        unsafe { p.write_bytes(0x5a, MAPPED_BYTES) };
        // SAFETY: `p` holds `MAPPED_BYTES` live bytes and is not used after.
        let q = unsafe { remap(p, MAPPED_BYTES, MAPPED_BYTES * 2) };
        // SAFETY: `q` holds the first `MAPPED_BYTES` bytes it kept.
        let kept = unsafe { std::slice::from_raw_parts(q, MAPPED_BYTES) };
        assert!(kept.iter().all(|&b| b == 0x5a));
        // SAFETY: `q` holds at least `2 * MAPPED_BYTES` bytes.
        assert!(unsafe { usable(q) } >= MAPPED_BYTES * 2);
        // SAFETY: the grown part of a mapping is writable.
        unsafe { q.add(MAPPED_BYTES * 2 - 1).write(1) };
        // SAFETY: `q` is a live buffer `remap` answered, unused after.
        unsafe { unmap(q) };
    }

    #[test]
    fn a_freed_mapping_serves_the_next_large_buffer() {
        if MAPPED_BYTES == usize::MAX || crate::allocator_purge_delay().is_zero() {
            return;
        }
        let p = map(MAPPED_BYTES * 2);
        // SAFETY: `p` is a live buffer `map` answered, unused after.
        unsafe { unmap(p) };
        let q = map(MAPPED_BYTES);
        // SAFETY: `q` is live.
        assert!(unsafe { usable(q) } >= MAPPED_BYTES);
        // SAFETY: `q` is a live buffer `map` answered, unused after.
        unsafe { unmap(q) };
        purge_expired();
    }

    #[test]
    fn a_growing_buffer_keeps_a_larger_cached_mapping_whole_and_a_sized_one_trims_it() {
        if MAPPED_BYTES == usize::MAX {
            return;
        }
        let big = needed_len(MAPPED_BYTES * 4);
        let need = needed_len(MAPPED_BYTES);
        let cache = parking_lot::const_mutex(Cache(Vec::new()));
        for (keep_tail, expected) in [(true, big), (false, need)] {
            cache.lock().push(Cached {
                base: os::map(big),
                len: big,
                freed_at: Instant::now(),
            });
            let (base, len) = take_from(&cache, need, keep_tail).expect("a cached mapping fits");
            assert_eq!(len, expected);
            assert!(cache.lock().is_empty());
            // SAFETY: the mapping was taken whole from the private cache and is `len` bytes.
            unsafe { os::unmap(base, len) };
        }
    }
}
