//! Goroutine stacks packed into shared address space.
//!
//! A stack that reserves its whole limit as address space needs page-table
//! pages of its own and two mappings, which bounds how many goroutines a
//! process holds. A slot is a short stack beside its neighbours, so the
//! page tables of a few serve them all. Compiled code checks the room left
//! against [`stack_limit`] as it enters a function that calls others, and
//! continues on a large stack once a slot runs low (see
//! [`crate::on_large_stack`]), so a goroutine still recurses as deep as the
//! large stack allows.

use std::cell::Cell;
use std::sync::OnceLock;

/// Stack kept free below the limit compiled code checks. Runtime calls and
/// the frames of functions that carry no check run in it.
pub const SLOT_RESERVE_BYTES: usize = 256 * 1024;

thread_local! {
    /// The address below which compiled code on this thread continues on a
    /// large stack; `0` where it never does.
    static STACK_LIMIT: Cell<usize> = const { Cell::new(0) };
    /// The program's own copy of [`STACK_LIMIT`] for this thread, which
    /// compiled code reads without a call.
    static LIMIT_WORD: Cell<*mut usize> = const { Cell::new(std::ptr::null_mut()) };
}

/// Answers the calling thread's limit word in the program, set by
/// [`adopt_stack_limit_word`].
static LIMIT_WORD_SOURCE: OnceLock<extern "C" fn() -> *mut usize> = OnceLock::new();

/// Records where a compiled program keeps each thread's stack limit. A
/// program that hands one over checks it on entry to its functions, so its
/// goroutines may run on slots.
pub fn adopt_stack_limit_word(source: extern "C" fn() -> *mut usize) {
    let _ = LIMIT_WORD_SOURCE.set(source);
}

/// Whether new goroutines run on slots: the program checks the limit, the
/// platform has slots, and no explicit stack size was asked for.
///
/// `AddressSanitizer` is told of each stack switch by the coroutine library,
/// which names a goroutine's first stack when it resumes one. A goroutine
/// that waited on a large stack would resume with the wrong bounds, so a
/// sanitized build gives every goroutine a whole stack.
#[must_use]
pub fn packed_stacks() -> bool {
    static PACKED: OnceLock<bool> = OnceLock::new();
    cfg!(all(unix, not(target_arch = "wasm32"), not(asan)))
        && LIMIT_WORD_SOURCE.get().is_some()
        && *PACKED.get_or_init(|| std::env::var_os("GOSSAMER_GOROUTINE_STACK").is_none())
}

/// The address below which the running code continues on a large stack, or
/// `0` when it runs where it never does: a thread's own stack, a stack
/// reserved whole, or a large stack already continued on.
#[must_use]
pub fn stack_limit() -> usize {
    STACK_LIMIT.with(Cell::get)
}

/// Replaces the calling thread's limit and answers the one it had.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn swap_stack_limit(limit: usize) -> usize {
    let word = LIMIT_WORD.with(Cell::get);
    let word = if word.is_null() {
        resolve_limit_word()
    } else {
        word
    };
    if !word.is_null() {
        // SAFETY: the word is this thread's own, lives as long as the thread,
        // and only this thread reads or writes it.
        unsafe { word.write(limit) };
    }
    STACK_LIMIT.with(|cell| cell.replace(limit))
}

#[cfg(not(target_arch = "wasm32"))]
#[cold]
fn resolve_limit_word() -> *mut usize {
    let word = LIMIT_WORD_SOURCE
        .get()
        .map_or(std::ptr::null_mut(), |source| source());
    LIMIT_WORD.with(|cell| cell.set(word));
    word
}

/// Whether the running code is on a slot with less room left than a
/// recursion in the runtime needs to go on in place.
#[must_use]
pub fn slot_runs_low() -> bool {
    let limit = stack_limit();
    limit != 0 && crate::current_stack_ptr() < limit - SLOT_RESERVE_BYTES / 2
}

/// Runs `f` where it has room to recurse: in place while the stack has it,
/// and on a large stack once a slot runs low. Runtime code that recurses as
/// deep as a program's data calls itself through this, since it carries no
/// check of its own.
#[inline]
pub fn with_room<R>(f: impl FnOnce() -> R) -> R {
    let limit = stack_limit();
    if limit != 0 && stack_ptr_here() < limit - SLOT_RESERVE_BYTES / 2 {
        crate::on_large_stack(f)
    } else {
        f()
    }
}

/// The stack pointer at the call, or just below it: the address of a local
/// where the register cannot be read.
#[inline]
fn stack_ptr_here() -> usize {
    #[cfg(all(not(miri), any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let sp: usize;
        // SAFETY: the instruction copies the stack pointer into a register and
        // touches neither memory nor flags.
        unsafe {
            #[cfg(target_arch = "x86_64")]
            std::arch::asm!("mov {}, rsp", out(reg) sp, options(nomem, nostack, preserves_flags));
            #[cfg(target_arch = "aarch64")]
            std::arch::asm!("mov {}, sp", out(reg) sp, options(nomem, nostack, preserves_flags));
        }
        sp
    }
    #[cfg(not(all(not(miri), any(target_arch = "x86_64", target_arch = "aarch64"))))]
    {
        let probe = 0u8;
        std::ptr::from_ref(&probe) as usize
    }
}

#[cfg(all(unix, not(target_arch = "wasm32")))]
pub(crate) use mapped::SlotStack;

#[cfg(all(unix, not(target_arch = "wasm32")))]
mod mapped {
    use std::sync::atomic::{AtomicU8, Ordering};

    use super::SLOT_RESERVE_BYTES;
    use crate::stacks::{page_size, release_touched};

    /// Address space of one slot, its guard page included.
    const SLOT_BYTES: usize = 512 * 1024;

    /// Slots mapped together.
    const ARENA_SLOTS: usize = 128;

    /// Slots not yet handed out, and those handed back.
    struct SlotSpace {
        /// The next slot of the newest arena, `end` when it is used up.
        next: usize,
        end: usize,
        free: Vec<usize>,
    }

    static SLOTS: parking_lot::Mutex<SlotSpace> = parking_lot::Mutex::new(SlotSpace {
        next: 0,
        end: 0,
        free: Vec::new(),
    });

    /// How a guard page is made: `0` untried, `1` by `MADV_GUARD_INSTALL`,
    /// `2` by `mprotect`.
    static GUARD_KIND: AtomicU8 = AtomicU8::new(0);

    /// Marks a page inaccessible without giving it a mapping of its own.
    #[cfg(target_os = "linux")]
    const MADV_GUARD_INSTALL: libc::c_int = 102;

    /// A goroutine stack of [`SLOT_BYTES`] of address space, its lowest page
    /// a guard. The arena it lies in stays mapped for the life of the process.
    pub(crate) struct SlotStack {
        floor: usize,
        top: usize,
    }

    impl SlotStack {
        /// A slot handed back earlier, else the next one of an arena.
        ///
        /// # Errors
        ///
        /// The `mmap`, `madvise` or `mprotect` failure of a fresh slot.
        pub(crate) fn new() -> std::io::Result<Self> {
            let page = page_size();
            let floor = {
                let mut space = SLOTS.lock();
                if let Some(floor) = space.free.pop() {
                    floor
                } else {
                    if space.next == space.end {
                        let base = map_arena()?;
                        space.next = base;
                        space.end = base + ARENA_SLOTS * SLOT_BYTES;
                    }
                    let floor = space.next;
                    install_guard(floor, page)?;
                    space.next += SLOT_BYTES;
                    floor
                }
            };
            // Frames start at the creating thread's offset within a page, as
            // on a stack reserved whole (see `GrowableStack::new`).
            let marker = 0u8;
            let offset = (std::ptr::from_ref(&marker) as usize) & (page - 1) & !15;
            Ok(Self {
                floor,
                top: floor + SLOT_BYTES - offset,
            })
        }

        /// The address below which compiled code continues on a large stack.
        pub(crate) fn compiled_limit(&self) -> usize {
            self.floor + page_size() + SLOT_RESERVE_BYTES
        }

        /// Hands every page below the top `keep` bytes back to the system.
        pub(crate) fn release_below(&self, keep: usize) {
            let page = page_size();
            let keep = keep.div_ceil(page) * page;
            let start = self.floor + page;
            let end = (self.floor + SLOT_BYTES).saturating_sub(keep);
            if end > start {
                // SAFETY: `[start, end)` lies inside this slot above its
                // guard page, and no frame is live there: the stack is idle.
                unsafe { release_touched(start, end) };
            }
        }
    }

    impl Drop for SlotStack {
        fn drop(&mut self) {
            self.release_below(0);
            SLOTS.lock().free.push(self.floor);
        }
    }

    // SAFETY: `base()` lies at most a page below the slot's end, 16-byte
    // aligned, and `limit()` is the first byte above the guard page; the
    // arena stays mapped, so both stay valid until drop.
    unsafe impl corosensei::stack::Stack for SlotStack {
        fn base(&self) -> corosensei::stack::StackPointer {
            corosensei::stack::StackPointer::new(self.top)
                .expect("a slot's end less part of a page is never zero")
        }

        fn limit(&self) -> corosensei::stack::StackPointer {
            corosensei::stack::StackPointer::new(self.floor + page_size())
                .expect("a slot's start plus a page is never zero")
        }
    }

    /// Maps the address space of [`ARENA_SLOTS`] slots. Nothing is committed:
    /// a page is backed the first time a frame touches it.
    fn map_arena() -> std::io::Result<usize> {
        let len = ARENA_SLOTS * SLOT_BYTES;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let reserve = libc::MAP_NORESERVE;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let reserve = 0;
        // SAFETY: an anonymous private mapping at an address the kernel
        // chooses; no existing memory is touched.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | reserve,
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        // A huge page under one slot's first frames would commit the slots
        // beside it too.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        // SAFETY: the range is the mapping made above. A kernel without
        // transparent huge pages refuses the advice, which changes nothing.
        unsafe {
            libc::madvise(base, len, libc::MADV_NOHUGEPAGE);
        }
        Ok(base as usize)
    }

    /// Makes the page at `floor` fault on any access.
    fn install_guard(floor: usize, page: usize) -> std::io::Result<()> {
        #[cfg(target_os = "linux")]
        if GUARD_KIND.load(Ordering::Relaxed) != 2 {
            // SAFETY: the page lies inside an arena and holds no frame.
            let advised =
                unsafe { libc::madvise(floor as *mut libc::c_void, page, MADV_GUARD_INSTALL) };
            if advised == 0 {
                GUARD_KIND.store(1, Ordering::Relaxed);
                return Ok(());
            }
            // An older kernel does not know the advice; a page of its own
            // mapping guards the slot there.
            GUARD_KIND.store(2, Ordering::Relaxed);
        }
        #[cfg(not(target_os = "linux"))]
        GUARD_KIND.store(2, Ordering::Relaxed);
        // SAFETY: the page lies inside an arena and holds no frame.
        let protected =
            unsafe { libc::mprotect(floor as *mut libc::c_void, page, libc::PROT_NONE) };
        if protected != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    const _: () = assert!(SLOT_RESERVE_BYTES < SLOT_BYTES / 2 + 1);
}
