//! Stacks that grow on demand to a limit set by the memory the program may
//! use.
//!
//! A stack is reserved as address space and committed a page at a time as
//! frames reach it, so a shallow program costs a few pages and a deep
//! recursion costs the memory its frames take. Recursion is bounded by that
//! memory, not by a frame count: past the limit the guard page below the
//! stack faults, and the runtime reports `GX0008`.

use std::sync::OnceLock;

/// The most any stack grows to, `main`'s and every goroutine's: Go's limit
/// for a goroutine on a 64-bit host. A stack is reserved address space, so
/// the bound also keeps as many goroutines as the host's mapping limit
/// allows within the address space, and a runaway recursion stops here.
pub const MAX_STACK_BYTES: usize = 1 << 30;

/// The least any stack reserves, below which a host's memory reading is not
/// trusted to size one.
pub(crate) const MIN_GROWABLE_STACK_BYTES: usize = 64 << 20;

/// Bytes of memory the program may use: the control group's limit where one
/// is set, otherwise the host's physical memory. `None` where the platform
/// does not say.
#[must_use]
pub fn memory_bytes() -> Option<u64> {
    static MEMORY: OnceLock<Option<u64>> = OnceLock::new();
    *MEMORY.get_or_init(|| {
        let physical = physical_memory_bytes();
        match (cgroup_memory_limit(), physical) {
            (Some(limit), Some(physical)) => Some(limit.min(physical)),
            (limit, physical) => limit.or(physical),
        }
    })
}

/// The stack `main` and every goroutine may grow to: [`MAX_STACK_BYTES`],
/// or half the memory the program may use where that is less, so a deep
/// recursion reports `GX0008` before the system runs out of memory.
#[must_use]
pub fn stack_limit_bytes() -> usize {
    static BYTES: OnceLock<usize> = OnceLock::new();
    *BYTES.get_or_init(|| {
        memory_bytes()
            .map_or(MAX_STACK_BYTES, |memory| {
                usize::try_from(memory / 2).unwrap_or(usize::MAX)
            })
            .clamp(MIN_GROWABLE_STACK_BYTES, MAX_STACK_BYTES)
    })
}

#[cfg(target_os = "linux")]
fn cgroup_memory_limit() -> Option<u64> {
    let parse = |text: &str| text.trim().parse::<u64>().ok();
    // cgroup v2: the unified hierarchy names this process's group on the
    // `0::` line, and every group above it may set a tighter limit.
    if let Ok(groups) = std::fs::read_to_string("/proc/self/cgroup")
        && let Some(path) = groups.lines().find_map(|line| line.strip_prefix("0::"))
    {
        let mut limit: Option<u64> = None;
        let mut dir = std::path::PathBuf::from("/sys/fs/cgroup").join(path.trim_start_matches('/'));
        loop {
            if let Some(value) = std::fs::read_to_string(dir.join("memory.max"))
                .ok()
                .as_deref()
                .and_then(parse)
            {
                limit = Some(limit.map_or(value, |l| l.min(value)));
            }
            if dir == std::path::Path::new("/sys/fs/cgroup") || !dir.pop() {
                break;
            }
        }
        if limit.is_some() {
            return limit;
        }
    }
    // cgroup v1 reports "no limit" as a value near `i64::MAX`, which the
    // physical-memory bound then wins against.
    std::fs::read_to_string("/sys/fs/cgroup/memory/memory.limit_in_bytes")
        .ok()
        .as_deref()
        .and_then(parse)
}

#[cfg(not(target_os = "linux"))]
fn cgroup_memory_limit() -> Option<u64> {
    None
}

#[cfg(unix)]
fn physical_memory_bytes() -> Option<u64> {
    // SAFETY: `sysconf` reads a system constant and touches no memory.
    let pages = unsafe { libc::sysconf(libc::_SC_PHYS_PAGES) };
    // SAFETY: as above.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    (pages > 0 && page > 0).then(|| (pages as u64).saturating_mul(page as u64))
}

#[cfg(not(unix))]
fn physical_memory_bytes() -> Option<u64> {
    None
}

/// Returns the stack pages in `[start, end)` to the system if the stack ever
/// used them.
///
/// # Safety
///
/// The range is page aligned, not empty, inside one stack's writable mapping,
/// and holds no live frame.
#[cfg(all(unix, not(target_arch = "wasm32")))]
pub(crate) unsafe fn release_touched(start: usize, end: usize) {
    let page = page_size();
    // Stacks grow one page at a time, so if the page just under `end` was never
    // touched, none of the range was. Checking that one page is enough.
    let mut resident = 0u8;
    // SAFETY: the page `[end - page, end)` lies inside the mapping (the
    // caller's contract), and `resident` holds the one byte `mincore` writes
    // for one page.
    let probed = unsafe {
        libc::mincore(
            (end - page) as *mut libc::c_void,
            page,
            std::ptr::from_mut(&mut resident).cast(),
        )
    };
    if probed == 0 && resident & 1 == 0 {
        return;
    }
    // SAFETY: the caller's contract: the range is writable stack with no live
    // frame.
    unsafe {
        libc::madvise(start as *mut libc::c_void, end - start, libc::MADV_DONTNEED);
    }
}

/// Returns the pages of the running stack between `floor`, just above the guard
/// page, and the current frame. `origin` is the top of the stack; a stack
/// pointer outside `[floor, origin]` releases nothing.
#[cfg(all(unix, not(target_arch = "wasm32")))]
#[inline(never)]
pub(crate) fn release_range_below(floor: usize, origin: usize) {
    let sp = crate::current_stack_ptr();
    if !(floor..=origin).contains(&sp) {
        return;
    }
    let page = page_size();
    let start = floor.div_ceil(page) * page;
    // Keep the page under the current one, because the calls below use it for their
    // own frames.
    let end = (sp / page * page).saturating_sub(page);
    if end > start {
        // SAFETY: `floor` and `sp` bound the running stack, so the range lies
        // inside its mapping, and it ends a page below the deepest live frame.
        // A signal handler's frames are gone whenever this code runs.
        unsafe { release_touched(start, end) };
    }
}

/// A stack reserved as address space and committed as frames reach it, with
/// an inaccessible guard page below it.
#[cfg(all(unix, not(target_arch = "wasm32")))]
pub(crate) struct GrowableStack {
    base: usize,
    len: usize,
    /// Where the first frame starts, below the mapping's end by the offset
    /// within a page that the creating thread's own stack has.
    top: usize,
}

#[cfg(all(unix, not(target_arch = "wasm32")))]
pub(crate) fn page_size() -> usize {
    // SAFETY: `sysconf` reads a system constant and touches no memory.
    usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(4096)
}

#[cfg(all(unix, not(target_arch = "wasm32")))]
impl GrowableStack {
    /// Reserves `size` bytes of stack plus a guard page. The reservation
    /// commits nothing: it stays out of the commit charge, and a page is
    /// backed the first time a frame touches it.
    ///
    /// # Errors
    ///
    /// The `mmap` or `mprotect` failure, typically `ENOMEM` once the address
    /// space or the mapping count is exhausted.
    pub(crate) fn new(size: usize) -> std::io::Result<Self> {
        let page = page_size();
        let size = size.div_ceil(page) * page;
        let len = size + page;
        // Linux charges a private mapping against the commit limit when it is
        // made writable unless it was reserved `MAP_NORESERVE`; other systems
        // charge pages only as they are touched and take no such flag.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let reserve = libc::MAP_NORESERVE;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let reserve = 0;
        // SAFETY: an anonymous private mapping of `len` bytes at an address
        // the kernel chooses; no existing memory is touched.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | reserve,
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        // A mapping's end is page aligned, so frames on it would keep the
        // same addresses within a page on every run, and a heap object that
        // shares a frame's offset within a page (which a load waiting on a
        // store mistakes for the same address) would do so every time. The
        // kernel starts a thread's own stack at a varying offset within a
        // page; starting here at the creating thread's offset keeps frames
        // placed relative to the heap as they would be on that stack. The
        // ABI wants the stack 16-byte aligned.
        let marker = 0u8;
        let offset = (std::ptr::from_ref(&marker) as usize) & (page - 1) & !15;
        let stack = Self {
            base: base as usize,
            len,
            top: base as usize + len - offset,
        };
        // SAFETY: `[base + page, base + len)` lies inside the mapping made
        // above; the lowest page stays `PROT_NONE` as the guard.
        let protected = unsafe {
            libc::mprotect(
                (stack.base + page) as *mut libc::c_void,
                size,
                libc::PROT_READ | libc::PROT_WRITE,
            )
        };
        if protected != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(stack)
    }

    /// Hands every page below the top `keep` bytes back to the system, so
    /// a stack a deep recursion once filled holds only what a fresh one
    /// would.
    pub(crate) fn release_below(&self, keep: usize) {
        let page = page_size();
        let keep = keep.div_ceil(page) * page;
        let start = self.base + page;
        let end = (self.base + self.len).saturating_sub(keep);
        if end <= start {
            return;
        }
        // SAFETY: `[start, end)` lies inside this stack's writable mapping,
        // and no frame is live there: the stack is idle.
        unsafe { release_touched(start, end) };
    }
}

#[cfg(all(unix, not(target_arch = "wasm32")))]
impl Drop for GrowableStack {
    fn drop(&mut self) {
        // SAFETY: `[base, base + len)` is the mapping `new` made, and the
        // stack is no longer in use.
        unsafe {
            libc::munmap(self.base as *mut libc::c_void, self.len);
        }
    }
}

// SAFETY: `base()` lies at most a page below the top of a writable region of
// `len - page` bytes, 16-byte aligned, and `limit()` is that region's bottom,
// above the guard page; both stay valid until drop.
#[cfg(all(unix, not(target_arch = "wasm32")))]
unsafe impl corosensei::stack::Stack for GrowableStack {
    fn base(&self) -> corosensei::stack::StackPointer {
        corosensei::stack::StackPointer::new(self.top)
            .expect("a mapping's end less part of a page is never zero")
    }

    fn limit(&self) -> corosensei::stack::StackPointer {
        corosensei::stack::StackPointer::new(self.base + page_size())
            .expect("a mapping's start plus a page is never zero")
    }
}

/// The stack `main` runs on, and a goroutine once its slot runs low.
#[cfg(all(unix, not(target_arch = "wasm32")))]
pub(crate) type ProgramStack = GrowableStack;

/// The stack a goroutine starts on.
#[cfg(all(unix, not(target_arch = "wasm32")))]
pub(crate) enum GoroutineStack {
    /// A slot beside others, continued on a large stack when it runs low.
    Slot(crate::slots::SlotStack),
    /// Address space for the whole limit, for a program that does not
    /// check the room left.
    Whole(GrowableStack),
}

#[cfg(all(unix, not(target_arch = "wasm32")))]
impl GoroutineStack {
    /// The address below which compiled code continues on a large stack;
    /// `0` for a stack that holds the whole limit.
    pub(crate) fn compiled_limit(&self) -> usize {
        match self {
            Self::Slot(slot) => slot.compiled_limit(),
            Self::Whole(_) => 0,
        }
    }

    /// The lowest address frames may reach on a slot, just above its guard
    /// page: the recursion guard's budget ends there, so a fault on the
    /// guard page reads as the stack running out. `None` for a stack that
    /// holds the whole limit, which keeps a margin above its guard page.
    pub(crate) fn guard_floor(&self) -> Option<usize> {
        match self {
            Self::Slot(slot) => Some(corosensei::stack::Stack::limit(slot).get()),
            Self::Whole(_) => None,
        }
    }

    /// Hands every page below the top `keep` bytes back to the system.
    pub(crate) fn release_below(&self, keep: usize) {
        match self {
            Self::Slot(slot) => slot.release_below(keep),
            Self::Whole(stack) => stack.release_below(keep),
        }
    }
}

// SAFETY: each variant upholds the contract itself.
#[cfg(all(unix, not(target_arch = "wasm32")))]
unsafe impl corosensei::stack::Stack for GoroutineStack {
    fn base(&self) -> corosensei::stack::StackPointer {
        match self {
            Self::Slot(slot) => slot.base(),
            Self::Whole(stack) => stack.base(),
        }
    }

    fn limit(&self) -> corosensei::stack::StackPointer {
        match self {
            Self::Slot(slot) => slot.limit(),
            Self::Whole(stack) => stack.limit(),
        }
    }
}

/// Windows grows a default stack in place, so a goroutine starts on one.
#[cfg(all(not(unix), not(target_arch = "wasm32")))]
pub(crate) type GoroutineStack = corosensei::stack::DefaultStack;

/// Windows reserves a default stack's address space and commits it a guard
/// page at a time as it grows, which is the growth this module asks for.
#[cfg(all(not(unix), not(target_arch = "wasm32")))]
pub(crate) type ProgramStack = corosensei::stack::DefaultStack;

#[cfg(not(target_arch = "wasm32"))]
thread_local! {
    /// Whether the calling thread runs on a stack [`on_growable_stack`]
    /// switched it to.
    static ON_GROWABLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the calling thread already runs on a growable stack.
#[must_use]
pub fn on_growable_stack_now() -> bool {
    #[cfg(not(target_arch = "wasm32"))]
    {
        ON_GROWABLE.with(std::cell::Cell::get)
    }
    #[cfg(target_arch = "wasm32")]
    {
        false
    }
}

/// Runs `f` on a fresh stack of `bytes` that grows on demand, with the
/// recursion guard armed for it, and answers what `f` answers. A panic in
/// `f` resumes on the caller's stack. A thread already on one stays there,
/// so the pages its earlier work touched serve `f` too.
#[cfg(not(target_arch = "wasm32"))]
pub fn on_growable_stack<R>(bytes: usize, f: impl FnOnce() -> R) -> R {
    if on_growable_stack_now() {
        return f();
    }
    let Ok(stack) = ProgramStack::new(bytes) else {
        return f();
    };
    let fiber = asan_fiber::enter(&stack);
    let outcome = corosensei::on_stack(stack, move || {
        let caller = asan_fiber::entered(fiber);
        let restore = GuardRestore(crate::set_stack_guard(
            crate::current_stack_ptr(),
            bytes.saturating_sub(crate::STACK_GUARD_MARGIN),
        ));
        ON_GROWABLE.with(|on| on.set(true));
        // The switch back is announced before the stack is left, a panic's
        // included, so the panic travels out as a value.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        drop(restore);
        asan_fiber::leave(caller);
        outcome
    });
    asan_fiber::returned(fiber);
    outcome.unwrap_or_else(|payload| std::panic::resume_unwind(payload))
}

#[cfg(all(unix, not(target_arch = "wasm32")))]
thread_local! {
    /// A large stack kept for the next goroutine on this thread whose slot
    /// runs low, so a call that crosses the limit again and again maps
    /// nothing.
    static LARGE_STACK: std::cell::RefCell<Option<GrowableStack>> =
        const { std::cell::RefCell::new(None) };
}

/// Bytes at the top of a kept large stack left committed.
#[cfg(all(unix, not(target_arch = "wasm32")))]
const LARGE_STACK_KEEP_BYTES: usize = 64 * 1024;

/// Runs `f` on a large stack when the calling goroutine is on a slot, and
/// in place otherwise. The large stack holds the whole stack limit, so
/// nothing running on it continues elsewhere again: recursion past the
/// limit reaches its guard page. A panic in `f` resumes on the slot.
#[cfg(all(unix, not(target_arch = "wasm32")))]
pub fn on_large_stack<R>(f: impl FnOnce() -> R) -> R {
    if crate::slots::stack_limit() == 0 {
        return f();
    }
    let kept = LARGE_STACK.with(|kept| kept.borrow_mut().take());
    let Ok(mut stack) = kept.map_or_else(|| GrowableStack::new(crate::stack_size()), Ok) else {
        return f();
    };
    let budget = (stack.len - page_size()).saturating_sub(crate::STACK_GUARD_MARGIN);
    let slot_limit = crate::slots::swap_stack_limit(0);
    let fiber = asan_fiber::enter(&stack);
    let outcome = corosensei::on_stack(&mut stack, move || {
        let caller = asan_fiber::entered(fiber);
        let slot_guard = crate::set_stack_guard(crate::current_stack_ptr(), budget);
        // The switch back is announced before the stack is left, a panic's
        // included, so the panic travels out as a value.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        crate::set_stack_guard(slot_guard.0, slot_guard.1);
        asan_fiber::leave(caller);
        outcome
    });
    asan_fiber::returned(fiber);
    // The goroutine may have moved to another thread while `f` waited, so
    // the limit goes to the thread it runs on now.
    crate::slots::swap_stack_limit(slot_limit);
    stack.release_below(LARGE_STACK_KEEP_BYTES);
    LARGE_STACK.with(|kept| {
        let mut kept = kept.borrow_mut();
        if kept.is_none() {
            *kept = Some(stack);
        }
    });
    outcome.unwrap_or_else(|payload| std::panic::resume_unwind(payload))
}

/// Without slots every stack holds the whole limit already.
#[cfg(not(all(unix, not(target_arch = "wasm32"))))]
pub fn on_large_stack<R>(f: impl FnOnce() -> R) -> R {
    f()
}

/// `AddressSanitizer` keeps shadow memory per stack and must be told of each
/// switch between stacks, or a panic's unwinding on the growable stack
/// clears shadow it attributes to the thread's own stack.
#[cfg(all(asan, not(target_arch = "wasm32")))]
mod asan_fiber {
    use std::ffi::c_void;

    unsafe extern "C" {
        fn __sanitizer_start_switch_fiber(
            fake_stack_save: *mut *mut c_void,
            bottom: *const c_void,
            size: usize,
        );
        fn __sanitizer_finish_switch_fiber(
            fake_stack_save: *mut c_void,
            bottom_old: *mut *const c_void,
            size_old: *mut usize,
        );
    }

    /// A switch from the caller's stack onto a growable one.
    #[derive(Clone, Copy)]
    pub(super) struct Switch(*mut c_void);

    // SAFETY: the saved fake-stack pointer is only handed back to the
    // sanitizer on the thread that made the switch.
    unsafe impl Send for Switch {}

    /// The caller's stack, recorded on the growable one for the switch back.
    pub(super) struct Caller(*const c_void, usize);

    /// Announces the switch onto `stack`, made right after this call.
    pub(super) fn enter(stack: &impl corosensei::stack::Stack) -> Switch {
        let bottom = stack.limit().get();
        let size = stack.base().get() - bottom;
        let mut fake_stack = std::ptr::null_mut();
        // SAFETY: `bottom..bottom + size` is the mapped stack the switch
        // after this call lands on.
        unsafe {
            __sanitizer_start_switch_fiber(&raw mut fake_stack, bottom as *const c_void, size);
        }
        Switch(fake_stack)
    }

    /// Completes the switch, first thing on the growable stack.
    pub(super) fn entered(_switch: Switch) -> Caller {
        let mut bottom = std::ptr::null();
        let mut size = 0;
        // SAFETY: called once, on the new stack, after `enter`.
        unsafe {
            __sanitizer_finish_switch_fiber(std::ptr::null_mut(), &raw mut bottom, &raw mut size);
        }
        Caller(bottom, size)
    }

    /// Announces the switch back to the caller's stack; the growable stack
    /// is not entered again, so it keeps no fake stack.
    pub(super) fn leave(caller: Caller) {
        // SAFETY: the bounds `entered` read of the stack switched back to.
        unsafe { __sanitizer_start_switch_fiber(std::ptr::null_mut(), caller.0, caller.1) }
    }

    /// Completes the switch back, first thing on the caller's stack.
    pub(super) fn returned(switch: Switch) {
        // SAFETY: the fake stack `enter` saved on this thread.
        unsafe {
            __sanitizer_finish_switch_fiber(switch.0, std::ptr::null_mut(), std::ptr::null_mut());
        }
    }
}

/// Without the sanitizer a stack switch needs announcing to nothing.
#[cfg(all(not(asan), not(target_arch = "wasm32")))]
mod asan_fiber {
    #[derive(Clone, Copy)]
    pub(super) struct Switch;
    pub(super) struct Caller;

    pub(super) fn enter(_stack: &impl corosensei::stack::Stack) -> Switch {
        Switch
    }

    pub(super) fn entered(_switch: Switch) -> Caller {
        Caller
    }

    pub(super) fn leave(_caller: Caller) {}

    pub(super) fn returned(_switch: Switch) {}
}

/// Puts back the recursion guard a stack switch replaced, and leaves the
/// growable stack, on every exit.
#[cfg(not(target_arch = "wasm32"))]
struct GuardRestore((usize, usize));

#[cfg(not(target_arch = "wasm32"))]
impl Drop for GuardRestore {
    fn drop(&mut self) {
        ON_GROWABLE.with(|on| on.set(false));
        crate::set_stack_guard(self.0.0, self.0.1);
    }
}

/// The browser build has no native stacks to switch.
#[cfg(target_arch = "wasm32")]
pub fn on_growable_stack<R>(_bytes: usize, f: impl FnOnce() -> R) -> R {
    f()
}
