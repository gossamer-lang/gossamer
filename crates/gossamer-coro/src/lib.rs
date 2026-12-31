//! Stackful coroutines for Gossamer goroutines.
//!
//! Wraps [`corosensei`] in just enough surface area to make every
//! Gossamer `go fn(args)` a real stackful coroutine: an OS-thread
//! worker (the M) resumes a coroutine; the coroutine runs user code;
//! when user code calls [`suspend`], control returns to the worker,
//! which can pick up another goroutine. The coroutine's stack is
//! preserved between resumes so the function can pick up exactly
//! where it left off.
//!
//! The crate is deliberately thin - it does not own scheduling,
//! parking semantics, or wakeup wiring. Those live in
//! `gossamer-runtime::sched` / `sched_global`. This crate only
//! exposes:
//!
//! - [`Goroutine`] - owns a `corosensei::Coroutine` plus a stable
//!   pointer to its [`corosensei::Yielder`].
//! - [`suspend`] - yields the currently running goroutine via a
//!   thread-local pointer to its yielder. The scheduler's worker
//!   loop sets this pointer before each resume.
//!
//! ## Send / Sync
//!
//! `corosensei::Coroutine` is `!Send` by default to guard against
//! TLS-binding accidents. Gossamer's M:N scheduler explicitly
//! migrates goroutines across worker threads, so [`Goroutine`]
//! provides an `unsafe impl Send`. The contract is:
//!
//! - User code inside a goroutine **must not assume** any TLS slot
//!   is preserved across [`suspend`] calls. If user code stashes
//!   thread-local state, suspend, and the goroutine resumes on a
//!   different worker, the TLS read returns the new worker's slot.
//!   This is the same constraint Go imposes on goroutines.
//! - The coroutine's saved register state and stack are
//!   pure-data and trivially `Send`.

#![forbid(unsafe_op_in_unsafe_fn)]

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};

/// Payload type for Gossamer-originated panics. Raised by the
/// runtime's `gos_rt_panic` on the goroutine path and recognised by
/// the process panic hook (which stays silent for it - the Gossamer
/// report has already been printed) and by the catch in
/// [`Goroutine::new`].
pub struct GosPanic(pub String);

/// Payload of `process::exit(code)` unwinding the calling goroutine: the
/// deferred expressions of every frame it leaves run on the way out, and the
/// goroutine's root then ends the process with `code` through the handler
/// the runtime installs.
pub struct GosExit(pub i32);

/// What ends the process once an exit has unwound a goroutine.
static EXIT_HANDLER: std::sync::OnceLock<fn(i32) -> !> = std::sync::OnceLock::new();

/// Installs what ends the process for a [`GosExit`]. The first wins.
pub fn install_exit_handler(handler: fn(i32) -> !) {
    let _ = EXIT_HANDLER.set(handler);
}

/// Ends the process when `payload` is a [`GosExit`] that unwound a
/// goroutine to its root; any other payload is left to the caller.
fn exit_on_request(payload: &(dyn std::any::Any + Send)) {
    if let Some(GosExit(code)) = payload.downcast_ref::<GosExit>()
        && let Some(handler) = EXIT_HANDLER.get()
    {
        handler(*code);
    }
}

/// Set to `true` whenever any spawned goroutine has panicked.
/// Tests / runtime status helpers read this flag via
/// [`any_goroutine_panicked`] to assert that long-running services
/// finished without hitting the M9 isolation path.
static GOROUTINE_PANICKED: AtomicBool = AtomicBool::new(false);

/// Returns `true` if any goroutine has panicked since this
/// process started. The flag is sticky - once set it stays set,
/// so a test that spawns multiple goroutines can check it after
/// the full batch joins.
#[must_use]
pub fn any_goroutine_panicked() -> bool {
    GOROUTINE_PANICKED.load(Ordering::Acquire)
}

thread_local! {
    /// `true` while the worker thread is running the body of a `spawn`ed
    /// (joinable) goroutine, `false` for a fire-and-forget `go`. A panic in a
    /// joinable body is OBSERVED through its `join()` handle, so `gos_rt_panic`
    /// suppresses its eager `error[GX0005]` report and lets the outcome guard
    /// deliver `Err` instead - matching the VM, whose `spawn`+`join` path is
    /// silent. Set on body entry and restored on exit (including the panic
    /// unwind) via [`JoinableScope`], so a synchronous panic - the dominant
    /// shape - reads the correct value.
    static IN_JOINABLE_SPAWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Returns `true` when the current worker is executing a joinable (`spawn`)
/// goroutine body, so a panic here is observed through `join()`.
#[must_use]
pub fn in_joinable_spawn() -> bool {
    IN_JOINABLE_SPAWN.with(std::cell::Cell::get)
}

/// Scopes `IN_JOINABLE_SPAWN` to a goroutine body, restoring the previous
/// value on drop (so the flag is reset even when the body unwinds, and nested
/// `go`-inside-`spawn` bodies see their own value).
pub struct JoinableScope(bool);

impl JoinableScope {
    /// Enters a goroutine body, marking it joinable (`spawn`) or not (`go`).
    #[must_use]
    pub fn enter(joinable: bool) -> Self {
        let prev = IN_JOINABLE_SPAWN.with(|c| c.replace(joinable));
        Self(prev)
    }
}

impl Drop for JoinableScope {
    fn drop(&mut self) {
        IN_JOINABLE_SPAWN.with(|c| c.set(self.0));
    }
}

/// Installs `joinable` as the running body's flag and answers the one it
/// replaces. A worker swaps a goroutine's own value in around each resume, so
/// goroutines sharing the worker never see one another's.
#[must_use]
pub fn swap_joinable_spawn(joinable: bool) -> bool {
    IN_JOINABLE_SPAWN.with(|c| c.replace(joinable))
}

#[cfg(not(target_arch = "wasm32"))]
mod asan_fiber;
mod slots;
mod stacks;
#[cfg(not(target_arch = "wasm32"))]
use corosensei::{Coroutine, CoroutineResult, Yielder};
pub use slots::{
    SLOT_RESERVE_BYTES, adopt_stack_limit_word, packed_stacks, slot_runs_low, stack_limit,
    with_room,
};
#[cfg(not(target_arch = "wasm32"))]
use stacks::GoroutineStack;
pub use stacks::{
    MAX_STACK_BYTES, memory_bytes, on_growable_stack, on_growable_stack_now, on_large_stack,
    stack_limit_bytes,
};

/// Finished goroutines' stacks, shared by every thread: a goroutine is
/// spawned on one thread and finishes on whichever worker ran it last, so a
/// per-thread cache would hold stacks where no spawn takes them. Reusing one
/// saves `mmap`, the guard page's `mprotect`, the page tables a fresh
/// reservation needs, and the later `munmap`.
#[cfg(not(target_arch = "wasm32"))]
const STACK_POOL_DEPTH: usize = 1024;

/// Bytes at the top of a pooled goroutine stack left committed for the next
/// goroutine to use; the rest is handed back to the system. It covers the
/// call chain of an ordinary handler, a server connection's included, so
/// only a stack something deeper filled pays to hand pages back and fault
/// them in again.
#[cfg(all(unix, not(target_arch = "wasm32")))]
const RECYCLED_STACK_KEEP_BYTES: usize = 64 * 1024;

#[cfg(not(target_arch = "wasm32"))]
static STACK_POOL: parking_lot::Mutex<Vec<GoroutineStack>> = parking_lot::Mutex::new(Vec::new());

/// A stack for a new goroutine: a pooled one, else a fresh slot, or a
/// reservation of [`stack_size`] bytes where goroutines do not run on slots.
#[cfg(not(target_arch = "wasm32"))]
fn take_stack() -> std::io::Result<GoroutineStack> {
    if let Some(pooled) = STACK_POOL.lock().pop() {
        return Ok(pooled);
    }
    #[cfg(unix)]
    {
        if packed_stacks() {
            slots::SlotStack::new().map(GoroutineStack::Slot)
        } else {
            stacks::GrowableStack::new(stack_size()).map(GoroutineStack::Whole)
        }
    }
    #[cfg(not(unix))]
    GoroutineStack::new(stack_size())
}

/// Returns a finished goroutine's stack to the pool, or unmaps it when the
/// pool is full.
#[cfg(not(target_arch = "wasm32"))]
fn recycle_stack(stack: GoroutineStack) {
    // A pooled stack holds only the pages a shallow goroutine uses, whatever
    // depth its last goroutine reached.
    #[cfg(unix)]
    stack.release_below(RECYCLED_STACK_KEEP_BYTES);
    let mut pool = STACK_POOL.lock();
    if pool.len() < STACK_POOL_DEPTH {
        pool.push(stack);
    }
}

/// Unmaps pooled goroutine stacks beyond the first `keep`, so a program
/// that goes idle stops holding the pages and page tables they keep.
pub fn trim_stack_cache(keep: usize) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let surplus: Vec<GoroutineStack> = {
            let mut pool = STACK_POOL.lock();
            let at = keep.min(pool.len());
            pool.split_off(at)
        };
        drop(surplus);
    }
    #[cfg(target_arch = "wasm32")]
    let _ = keep;
}

/// The stack assumed for a thread whose bounds the platform does not report.
pub const UNKNOWN_STACK_BYTES: usize = 1024 * 1024;

/// Minimum allowed stack size in bytes (32 KiB). Overrides smaller
/// than this are clamped up - anything less risks overflowing into
/// the guard page from a single function prologue.
pub const MIN_STACK_BYTES: usize = 32 * 1024;

/// Reads the configured goroutine stack size: [`stack_limit_bytes`],
/// reserved as address space and committed as frames reach it, unless
/// `GOSSAMER_GOROUTINE_STACK` (parsed once and cached) names another size.
/// Values below [`MIN_STACK_BYTES`] are clamped up, since a smaller stack
/// can overflow from a single function prologue.
#[must_use]
pub fn stack_size() -> usize {
    use std::sync::OnceLock;
    static SIZE: OnceLock<usize> = OnceLock::new();
    *SIZE.get_or_init(|| {
        std::env::var("GOSSAMER_GOROUTINE_STACK")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .map_or_else(stack_limit_bytes, |n| n.max(MIN_STACK_BYTES))
    })
}

/// Headroom reserved below the stack limit by the byte-budget
/// recursion guard, in bytes. Must comfortably exceed one deep
/// interpreter frame plus the error-construction / unwind path that
/// runs *after* the guard fires. 256 KiB leaves room for several fat
/// frames before the real guard page.
pub const STACK_GUARD_MARGIN: usize = 256 * 1024;

thread_local! {
    /// Stack address captured at a shallow point (goroutine body
    /// entry, or program start for the main thread) as the baseline
    /// for the byte-budget recursion guard. `0` means unarmed -
    /// callers fall back to a frame count.
    static STACK_ORIGIN: Cell<usize> = const { Cell::new(0) };
    /// Bytes of stack growth allowed past [`STACK_ORIGIN`] before the
    /// guard trips. Set alongside the origin.
    static STACK_BUDGET: Cell<usize> = const { Cell::new(0) };
}

/// Current stack pointer. Stacks grow downward on every platform Gossamer
/// targets, so a larger value is a shallower stack.
///
/// The register is read where the architecture allows it: an address
/// sanitizer may keep locals on a heap stack of its own, so a local's address
/// is not always on the stack. Elsewhere a local's address stands in for it.
#[inline(never)]
#[must_use]
pub fn current_stack_ptr() -> usize {
    #[cfg(all(
        not(miri),
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64"
        )
    ))]
    {
        let sp: usize;
        // SAFETY: the instruction copies the stack pointer into a register and
        // touches neither memory nor flags.
        unsafe {
            #[cfg(target_arch = "x86_64")]
            std::arch::asm!("mov {}, rsp", out(reg) sp, options(nomem, nostack, preserves_flags));
            #[cfg(target_arch = "aarch64")]
            std::arch::asm!("mov {}, sp", out(reg) sp, options(nomem, nostack, preserves_flags));
            #[cfg(target_arch = "riscv64")]
            std::arch::asm!("mv {}, sp", out(reg) sp, options(nomem, nostack, preserves_flags));
        }
        sp
    }
    #[cfg(not(all(
        not(miri),
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64"
        )
    )))]
    {
        let probe = 0u8;
        std::ptr::from_ref(&probe) as usize
    }
}

/// Arms the byte-budget recursion guard on the current thread:
/// records the current (shallow) stack pointer as the origin and the
/// bytes of growth allowed past it before [`stack_guard_tripped`]
/// fires. Call at a shallow point - goroutine body entry (`budget =
/// stack_size() - STACK_GUARD_MARGIN`) or program start.
pub fn arm_stack_guard(budget: usize) {
    STACK_ORIGIN.with(|o| o.set(current_stack_ptr()));
    STACK_BUDGET.with(|b| b.set(budget));
}

/// The guard's origin and budget on this thread, `(0, 0)` when unarmed.
#[cfg(not(target_arch = "wasm32"))]
fn stack_guard() -> (usize, usize) {
    (STACK_ORIGIN.with(Cell::get), STACK_BUDGET.with(Cell::get))
}

/// Overwrites the guard origin/budget and returns the previous pair,
/// so [`Goroutine::resume`] can re-arm a migrated goroutine on its
/// new worker and restore the worker's prior state afterward.
// Not inlined: a goroutine may have changed threads since its last call, and
// each call must find the thread-locals of the thread it runs on.
#[cfg(not(target_arch = "wasm32"))]
#[inline(never)]
fn set_stack_guard(origin: usize, budget: usize) -> (usize, usize) {
    let prev = stack_guard();
    STACK_ORIGIN.with(|o| o.set(origin));
    STACK_BUDGET.with(|b| b.set(budget));
    prev
}

/// Whether the byte-budget guard is armed on this thread. When it is,
/// recursion-depth checks should consult [`stack_guard_tripped`]
/// (precise, frame-fatness-aware) rather than a frame count.
#[must_use]
pub fn stack_guard_armed() -> bool {
    STACK_ORIGIN.with(Cell::get) != 0
}

/// Returns `true` when the armed guard's stack has grown past its
/// budget - the caller must stop recursing and raise a clean
/// stack-overflow error rather than let the native stack overflow
/// (which aborts the whole process, fatal on a 1 MiB goroutine
/// stack). Always `false` when unarmed.
#[must_use]
pub fn stack_guard_tripped() -> bool {
    let origin = STACK_ORIGIN.with(Cell::get);
    if origin == 0 {
        return false;
    }
    let budget = STACK_BUDGET.with(Cell::get);
    origin.saturating_sub(current_stack_ptr()) > budget
}

/// `(lo, hi)` byte bounds of the stack the calling code is running on
/// when that stack is a goroutine's, or `None` on a bare OS thread.
///
/// A goroutine runs on its own allocated stack, so the OS thread's
/// bounds do not describe it. The guard already records the shallow
/// origin and the growth budget, which is exactly that window.
#[must_use]
pub fn goroutine_stack_bounds() -> Option<(usize, usize)> {
    let origin = STACK_ORIGIN.with(Cell::get);
    if origin == 0 {
        return None;
    }
    let budget = STACK_BUDGET.with(Cell::get);
    Some((origin.saturating_sub(budget), origin))
}

/// Returns the unused stack pages below the current frame to the system. Useful
/// after a call that went much deeper than any later one will. Does nothing
/// outside a goroutine.
#[inline(never)]
pub fn release_unused_stack() {
    #[cfg(all(unix, not(target_arch = "wasm32")))]
    if in_goroutine()
        && let Some((floor, origin)) = goroutine_stack_bounds()
    {
        stacks::release_range_below(floor, origin);
    }
}

/// Whether `addr` lies in the band an armed guard reserves below its budget:
/// the [`STACK_GUARD_MARGIN`] above the stack's floor and the guard page under
/// it, with `slack` bytes of further reach for a frame that skips past the
/// page. Code that never consults the budget - compiled recursion - runs into
/// this band, so a fault there is the stack running out. Async-signal-safe:
/// two thread-local reads of constant-initialized cells.
#[must_use]
pub fn in_stack_guard_band(addr: usize, slack: usize) -> bool {
    let origin = STACK_ORIGIN.with(Cell::get);
    if origin == 0 || addr == 0 {
        return false;
    }
    let budget_floor = origin.saturating_sub(STACK_BUDGET.with(Cell::get));
    let band_bottom = budget_floor.saturating_sub(STACK_GUARD_MARGIN + slack);
    addr >= band_bottom && addr < budget_floor
}

/// Unarms the guard on this thread, so a caller that has just tripped
/// it can run its reporting and unwind path with the guard's own margin
/// to work in rather than tripping again on every frame.
pub fn disarm_stack_guard() {
    STACK_ORIGIN.with(|o| o.set(0));
    STACK_BUDGET.with(|b| b.set(0));
}

/// Stackful coroutine that runs a single Gossamer goroutine to
/// completion across one or more `resume()` calls.
#[cfg(not(target_arch = "wasm32"))]
pub struct Goroutine {
    /// Taken out only by `drop`, which hands a finished coroutine's stack
    /// to [`recycle_stack`].
    coro: std::mem::ManuallyDrop<Coroutine<(), (), (), GoroutineStack>>,
    /// The goroutine's yielder, null until its body starts.
    yielder: *mut (),
    /// The stack pointer at its last [`suspend`], or `0` before the first.
    suspended_at: usize,
    /// This goroutine's [`local_word`], held here while it is suspended.
    local: usize,
    /// Its [`stack_limit`], held here while it is suspended: its slot's, or
    /// `0` on a stack that holds the whole limit.
    limit: usize,
    /// The recursion guard's origin and budget for the stack it suspended
    /// on, `(0, 0)` before its body armed one.
    guard: (usize, usize),
    /// The bounds of the stack it suspended on, for the sanitizer.
    bounds: asan_fiber::Bounds,
}

// SAFETY: the coroutine's stack and saved register state are
// plain data. Migration across OS threads is deliberate: the
// Gossamer M:N scheduler's worker pool steals goroutines off
// peer deques. User code is documented to not rely on
// TLS-stable-across-yield semantics.
#[cfg(not(target_arch = "wasm32"))]
unsafe impl Send for Goroutine {}

#[cfg(not(target_arch = "wasm32"))]
impl Goroutine {
    /// Constructs a new goroutine whose entry point is `main`. The
    /// goroutine does not start running until [`Self::resume`] is
    /// called.
    ///
    /// # Panics
    ///
    /// Panics if the coroutine stack cannot be allocated. Callers that can
    /// report the failure instead of aborting the process should use
    /// [`Self::try_new`]: a host at its mapping limit fails here for every
    /// subsequent goroutine, and a panic gives the scheduler nothing to say
    /// about why.
    #[must_use]
    pub fn new(main: Box<dyn FnOnce() + Send + 'static>) -> Self {
        Self::try_new(main).expect("alloc goroutine stack")
    }

    /// Constructs a new goroutine, returning the mapping error instead of
    /// panicking when its stack cannot be allocated.
    ///
    /// # Errors
    ///
    /// Returns the underlying `mmap` failure - typically `ENOMEM` from an
    /// exhausted address space or from the per-process mapping limit
    /// (`vm.max_map_count`), which a stack's guard page makes a program hit at
    /// roughly half that many live goroutines.
    pub fn try_new(main: Box<dyn FnOnce() + Send + 'static>) -> std::io::Result<Self> {
        let stack = take_stack()?;
        #[cfg(unix)]
        let (limit, floor) = (stack.compiled_limit(), stack.guard_floor());
        #[cfg(not(unix))]
        let (limit, floor) = (0, None::<usize>);
        let bounds = asan_fiber::bounds_of(&stack);
        let coro = Coroutine::with_stack(stack, move |yielder: &Yielder<(), ()>, ()| {
            let _stay = asan_fiber::Stay::for_goroutine();
            // The yielder is a stack value with an address that is
            // stable for the lifetime of the coroutine. The resume that
            // starts the body reads it back from the thread-local once the
            // body suspends, and a later resume, on whichever worker, sets
            // it from there.
            let ptr = std::ptr::from_ref::<Yielder<(), ()>>(yielder)
                .cast::<()>()
                .cast_mut();
            set_current_yielder(ptr);
            // Arm the byte-budget recursion guard at the shallowest
            // point of this goroutine's stack. `resume` keeps what is
            // armed with the goroutine from then on.
            let origin = current_stack_ptr();
            let budget = floor.map_or_else(
                || stack_size().saturating_sub(STACK_GUARD_MARGIN),
                |floor| origin.saturating_sub(floor),
            );
            let _ = set_stack_guard(origin, budget);
            // contain panics inside the
            // goroutine body so they don't propagate to the
            // scheduler's `resume()` and abort the worker (and
            // the process). The goroutine state machine on the
            // outside observes the goroutine as `done` and the
            // global panicked-flag flips so test programs can
            // assert clean execution.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(main));
            if let Err(payload) = result {
                exit_on_request(payload.as_ref());
                // The panic's `error[GX0005]` report was already printed
                // eagerly by `gos_rt_panic` for an unobserved goroutine (and
                // suppressed for a joinable one, whose `join()` handle delivers
                // the error instead). Nothing to print here - just record that
                // a goroutine panicked and isolate it from the scheduler.
                let _ = &payload;
                GOROUTINE_PANICKED.store(true, Ordering::Release);
            }
        });
        Ok(Self {
            coro: std::mem::ManuallyDrop::new(coro),
            yielder: std::ptr::null_mut(),
            suspended_at: 0,
            local: 0,
            limit,
            guard: (0, 0),
            bounds,
        })
    }

    /// Returns the yielder pointer for this goroutine, or null if
    /// the coroutine has not yet been resumed for the first time.
    /// The scheduler's worker loop reads this and pushes it into
    /// thread-local state before calling [`Self::resume`].
    #[must_use]
    pub fn yielder_ptr(&self) -> *mut () {
        self.yielder
    }

    /// Resumes execution of the goroutine. Returns `true` when the
    /// goroutine has completed (its entry function returned).
    /// Returns `false` when the goroutine called [`suspend`] -
    /// the caller should re-resume later when the wakeup event
    /// fires.
    ///
    /// # Panics
    ///
    /// Panics if the goroutine itself panics; the panic is propagated
    /// to the caller. (Suspended-then-resumed coroutines do not panic
    /// from the resume site itself.)
    pub fn resume(&mut self) -> bool {
        // The guard and the limit describe the stack the goroutine is on,
        // a large one it continued on included, and it may resume on a
        // different worker than the one it last ran on, so both travel
        // with it. The body arms the guard itself on the first resume.
        let worker_guard = stack_guard();
        if self.guard.0 != 0 {
            let _ = set_stack_guard(self.guard.0, self.guard.1);
        }
        let worker_limit = slots::swap_stack_limit(self.limit);
        let outer = LOCAL_WORD.with(|word| word.replace(self.local));
        let away = asan_fiber::Away::to_goroutine(self.bounds);
        let resumed = self.coro.resume(());
        self.bounds = away.back();
        let done = match resumed {
            CoroutineResult::Yield(()) => {
                self.yielder = CURRENT_YIELDER.with(Cell::get);
                self.suspended_at = SUSPENDED_AT.with(Cell::get);
                false
            }
            CoroutineResult::Return(()) => true,
        };
        self.local = LOCAL_WORD.with(|word| word.replace(outer));
        self.limit = slots::swap_stack_limit(worker_limit);
        self.guard = set_stack_guard(worker_guard.0, worker_guard.1);
        done
    }

    /// The addresses of the frames a suspended goroutine returns through once
    /// it resumes, innermost first. Empty before its first [`suspend`].
    #[must_use]
    pub fn live_frames(&self) -> std::ops::Range<usize> {
        if self.suspended_at == 0 || self.suspended_at > self.guard.0 {
            return 0..0;
        }
        self.suspended_at..self.guard.0
    }

    /// Returns whether the goroutine has finished.
    #[must_use]
    pub fn done(&self) -> bool {
        self.coro.done()
    }
}

/// Cooperative eager goroutine shim for single-threaded wasm32, where
/// stackful coroutines are unavailable (no native stack switching).
/// The body runs to completion on the first [`Self::resume`]; a body
/// that reaches a blocking point calls [`suspend`], which is
/// unsupported here and raises a clean error. This is the wasm
/// playground's documented concurrency limit: `go`/`spawn` bodies that
/// run to completion without blocking on another goroutine work; true
/// interleaving needs the native runtime.
#[cfg(target_arch = "wasm32")]
pub struct Goroutine {
    body: Option<Box<dyn FnOnce() + Send + 'static>>,
    done: bool,
}

#[cfg(target_arch = "wasm32")]
impl Goroutine {
    /// Constructs a goroutine whose entry point is `main`. It does not
    /// run until [`Self::resume`].
    #[must_use]
    pub fn new(main: Box<dyn FnOnce() + Send + 'static>) -> Self {
        Self {
            body: Some(main),
            done: false,
        }
    }

    /// Yielder pointer is meaningless without stackful coroutines.
    #[must_use]
    pub fn yielder_ptr(&self) -> *mut () {
        std::ptr::null_mut()
    }

    /// Runs the body to completion and returns `true` (done). A panic
    /// inside the body is contained and recorded, matching the native
    /// goroutine isolation contract.
    pub fn resume(&mut self) -> bool {
        if let Some(body) = self.body.take() {
            // The body runs to completion here, so its local word lives and
            // ends within this call.
            let outer = LOCAL_WORD.with(|word| word.replace(0));
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
            let local = LOCAL_WORD.with(|word| word.replace(outer));
            if local != 0
                && let Some(drop_word) = LOCAL_WORD_DROP.get()
            {
                drop_word(local);
            }
            if let Err(payload) = &result {
                exit_on_request(payload.as_ref());
                GOROUTINE_PANICKED.store(true, Ordering::Release);
            }
            self.done = true;
        }
        true
    }

    /// Returns whether the goroutine has finished.
    #[must_use]
    pub fn done(&self) -> bool {
        self.done
    }
}

thread_local! {
    /// The running goroutine's [`local_word`], or the thread's own when no
    /// goroutine runs on it.
    static LOCAL_WORD: Cell<usize> = const { Cell::new(0) };
}

/// Frees a goroutine's nonzero [`local_word`] when the goroutine is dropped.
static LOCAL_WORD_DROP: std::sync::OnceLock<fn(usize)> = std::sync::OnceLock::new();

/// A word of state that belongs to the running goroutine and follows it
/// across worker threads, or to the thread when no goroutine runs on it.
/// `0` until [`set_local_word`] stores one.
#[must_use]
pub fn local_word() -> usize {
    LOCAL_WORD.with(Cell::get)
}

/// Replaces the running goroutine's (or thread's) [`local_word`].
pub fn set_local_word(word: usize) {
    LOCAL_WORD.with(|cell| cell.set(word));
}

/// Registers how a dropped goroutine's nonzero [`local_word`] is freed. The
/// first registration wins.
pub fn set_local_word_drop(drop_word: fn(usize)) {
    let _ = LOCAL_WORD_DROP.set(drop_word);
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for Goroutine {
    fn drop(&mut self) {
        if self.local != 0
            && let Some(drop_word) = LOCAL_WORD_DROP.get()
        {
            drop_word(self.local);
        }
        if self.coro.done() {
            // SAFETY: `drop` runs once and nothing reads `self.coro` after this take.
            let coro = unsafe { std::mem::ManuallyDrop::take(&mut self.coro) };
            recycle_stack(coro.into_stack());
        } else {
            // A coroutine that never started has no stack to go to.
            let _away =
                (!self.yielder.is_null()).then(|| asan_fiber::Away::to_goroutine(self.bounds));
            // SAFETY: `drop` runs once and nothing reads `self.coro` after this drop; a
            // suspended coroutine unwinds its own stack here.
            unsafe { std::mem::ManuallyDrop::drop(&mut self.coro) };
        }
    }
}

thread_local! {
    /// Pointer to the [`Yielder`] of the goroutine currently
    /// running on this OS thread. Set by the scheduler's worker
    /// loop immediately before each `resume()` call; cleared after.
    /// Code paths that want to suspend the calling goroutine read
    /// this and call `suspend()` on the yielder.
    static CURRENT_YIELDER: Cell<*mut ()> = const { Cell::new(std::ptr::null_mut()) };
}

#[cfg(not(target_arch = "wasm32"))]
thread_local! {
    /// Where the goroutine that last suspended on this thread left its stack.
    static SUSPENDED_AT: Cell<usize> = const { Cell::new(0) };
}

/// Sets the thread-local current-yielder pointer. Called by the
/// scheduler's worker loop before resuming a goroutine.
pub fn set_current_yielder(ptr: *mut ()) {
    CURRENT_YIELDER.with(|c| c.set(ptr));
}

/// Clears the thread-local current-yielder pointer. Called by the
/// scheduler's worker loop after a resume returns.
pub fn clear_current_yielder() {
    CURRENT_YIELDER.with(|c| c.set(std::ptr::null_mut()));
}

/// Returns whether the calling thread is currently executing inside
/// a goroutine. Equivalent to `current_yielder().is_some()`.
#[must_use]
pub fn in_goroutine() -> bool {
    CURRENT_YIELDER.with(|c| !c.get().is_null())
}

/// Suspends the goroutine currently running on this OS thread.
/// Control returns to the scheduler at the resume site; the
/// goroutine becomes runnable again only when the scheduler's
/// `unpark(gid)` is called by whatever the goroutine was waiting
/// on (a channel, a poller readiness, a mutex release, ...).
///
/// # Panics
///
/// Panics if called from outside a goroutine (i.e. when the
/// thread-local current-yielder pointer is null). This is a
/// programming error: stdlib code that may suspend the calling
/// goroutine must check [`in_goroutine`] first if it can be
/// invoked from a non-goroutine thread.
#[cfg(not(target_arch = "wasm32"))]
pub fn suspend() {
    let ptr = CURRENT_YIELDER.with(Cell::get);
    assert!(
        !ptr.is_null(),
        "gossamer_coro::suspend() called outside a goroutine context",
    );
    // SAFETY: the scheduler's worker loop sets this pointer to the
    // yielder of the goroutine currently executing on this OS
    // thread, and clears it after the resume returns. `suspend()`
    // is therefore only ever called between matching set/clear
    // calls, while the pointed-to yielder's coroutine is alive on
    // the worker's stack.
    let yielder: &Yielder<(), ()> = unsafe { &*ptr.cast::<Yielder<(), ()>>() };
    SUSPENDED_AT.with(|at| at.set(current_stack_ptr()));
    let _away = asan_fiber::Away::to_worker();
    yielder.suspend(());
}

/// Runs `f` on the stack of the worker thread that resumed the calling
/// goroutine, or in place when the caller is no goroutine.
///
/// A worker's own stack is in use all the time, so it stays in the
/// processor's caches, where the stack of a goroutine that waited behind
/// thousands of others does not. What the runtime does for a goroutine
/// between two waits is cheaper there, and leaves the goroutine's stack with
/// little to hold.
///
/// `f` must not suspend: until it returns it counts as code outside any
/// goroutine, so [`in_goroutine`] is false and [`suspend`] panics. It must
/// not run Gossamer code either, which relies on the stack it runs on being
/// able to grow.
#[cfg(not(target_arch = "wasm32"))]
pub fn on_worker_stack<R>(f: impl FnOnce() -> R) -> R {
    /// Puts back what describes the goroutine's stack, on an unwind too.
    struct Returned {
        yielder: *mut (),
        guard: (usize, usize),
        limit: usize,
    }
    impl Drop for Returned {
        fn drop(&mut self) {
            let _ = slots::swap_stack_limit(self.limit);
            let _ = set_stack_guard(self.guard.0, self.guard.1);
            set_current_yielder(self.yielder);
        }
    }
    /// Lets a closure cross to the other stack, which belongs to this thread.
    struct SameThread<F>(F);
    // SAFETY: the closure runs on the calling thread and has returned before
    // the caller goes on, so nothing in it reaches another thread.
    unsafe impl<F> Send for SameThread<F> {}
    impl<R, F: FnOnce() -> R> SameThread<F> {
        fn run(self) -> R {
            (self.0)()
        }
    }

    let ptr = CURRENT_YIELDER.with(Cell::get);
    if ptr.is_null() {
        return f();
    }
    let _returned = Returned {
        yielder: ptr,
        guard: set_stack_guard(0, 0),
        limit: slots::swap_stack_limit(0),
    };
    clear_current_yielder();
    // SAFETY: the scheduler sets this pointer to the yielder of the goroutine
    // running on this thread, which is the caller, so the yielder is live and
    // the worker below it is suspended in the resume that runs the caller.
    let yielder: &Yielder<(), ()> = unsafe { &*ptr.cast::<Yielder<(), ()>>() };
    let f = SameThread(f);
    let _away = asan_fiber::Away::to_worker();
    yielder.on_parent_stack(move || {
        let _visit = asan_fiber::Visit::new();
        f.run()
    })
}

/// Runs `f` in place: a goroutine runs on the one stack there is.
#[cfg(target_arch = "wasm32")]
pub fn on_worker_stack<R>(f: impl FnOnce() -> R) -> R {
    f()
}

/// Suspension is unavailable on single-threaded wasm32 (no stackful
/// coroutines). A goroutine that reaches a blocking point raises this
/// rather than deadlocking the browser tab. The wasm runtime maps it
/// to a Gossamer panic surfaced in the playground output.
#[cfg(target_arch = "wasm32")]
pub fn suspend() {
    panic!(
        "goroutine blocking/suspension is not supported in the Gossamer wasm playground; \
         run concurrent programs with `gos` locally",
    );
}

// `corosensei` allocates each goroutine's stack via `mmap(PROT_NONE)` for
// the guard page, then `mprotect` to make it readable. Miri doesn't
// simulate guard-page protection toggles, so the entire goroutine test
// suite is gated behind `not(miri)`. Runtime-level coroutine coverage
// stays exercised by the host-CPU tests; Miri continues to check the
// non-coroutine paths (channels, schedulers, GC, FFI argument coercion).
#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::Mutex;

    #[test]
    fn coroutine_runs_to_completion() {
        let trace: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        let trace_for_main = Arc::clone(&trace);
        let mut g = Goroutine::new(Box::new(move || {
            trace_for_main.lock().unwrap().push("a");
        }));
        // Worker shim: stash yielder, resume, clear.
        set_current_yielder(g.yielder_ptr());
        let done = g.resume();
        clear_current_yielder();
        assert!(done);
        assert_eq!(*trace.lock().unwrap(), vec!["a"]);
    }

    /// Runs a call that touches `bytes` of stack.
    #[cfg(all(target_os = "linux", not(miri)))]
    #[inline(never)]
    fn touch_stack(bytes: usize) -> u8 {
        let frame = std::hint::black_box([1u8; 4096]);
        let below = if bytes > frame.len() {
            touch_stack(bytes - frame.len())
        } else {
            0
        };
        frame[0] ^ below
    }

    /// Bytes resident in the mapping `addr` lies in.
    #[cfg(all(target_os = "linux", not(miri)))]
    fn resident_around(addr: usize) -> usize {
        let maps = std::fs::read_to_string("/proc/self/smaps").expect("smaps");
        let mut inside = false;
        for line in maps.lines() {
            if let Some((range, _)) = line.split_once(' ')
                && let Some((lo, hi)) = range.split_once('-')
                && let (Ok(lo), Ok(hi)) =
                    (usize::from_str_radix(lo, 16), usize::from_str_radix(hi, 16))
            {
                inside = (lo..hi).contains(&addr);
            } else if inside && let Some(kib) = line.strip_prefix("Rss:") {
                let kib = kib.trim().trim_end_matches(" kB").trim();
                return kib.parse::<usize>().expect("a size") * 1024;
            }
        }
        panic!("no mapping holds {addr:x}");
    }

    #[test]
    #[cfg(all(target_os = "linux", not(miri)))]
    fn a_goroutine_gives_back_the_stack_a_deep_call_used() {
        let seen = Arc::new(std::sync::Mutex::new((0, 0, 0)));
        let out = Arc::clone(&seen);
        let mut goroutine = Goroutine::new(Box::new(move || {
            let kept = std::hint::black_box([7u8; 512]);
            std::hint::black_box(touch_stack(512 * 1024));
            let deep = resident_around(current_stack_ptr());
            release_unused_stack();
            let after = resident_around(current_stack_ptr());
            *out.lock().expect("lock") = (deep, after, kept[511]);
        }));
        while !goroutine.resume() {}
        let (deep, after, kept) = *seen.lock().expect("lock");
        assert!(deep >= 512 * 1024, "{deep}");
        assert!(after <= 128 * 1024, "{after}");
        assert_eq!(kept, 7, "a live frame keeps its bytes");
    }

    /// Suspends `depth` calls down, each call keeping a frame of its own.
    #[inline(never)]
    fn suspend_at_depth(depth: usize) -> usize {
        if depth == 0 {
            suspend();
            return 0;
        }
        std::hint::black_box(suspend_at_depth(depth - 1)) + 1
    }

    /// The frames a goroutine holds once it has suspended `depth` calls down.
    fn frames_held_at_depth(depth: usize) -> std::ops::Range<usize> {
        let mut g = Goroutine::new(Box::new(move || {
            std::hint::black_box(suspend_at_depth(depth));
        }));
        assert!(g.live_frames().is_empty());
        set_current_yielder(g.yielder_ptr());
        assert!(!g.resume());
        clear_current_yielder();
        let held = g.live_frames();
        set_current_yielder(g.yielder_ptr());
        assert!(g.resume());
        clear_current_yielder();
        held
    }

    #[test]
    fn live_frames_cover_every_call_a_suspended_goroutine_is_inside() {
        let shallow = frames_held_at_depth(0);
        let deep = frames_held_at_depth(32);
        assert!(!shallow.is_empty());
        assert!(deep.len() > shallow.len());
    }

    #[test]
    fn worker_stack_is_the_resuming_threads_and_the_goroutine_goes_on_after() {
        let seen: Arc<Mutex<Vec<usize>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_inside = Arc::clone(&seen);
        let mut g = Goroutine::new(Box::new(move || {
            let own = current_stack_ptr();
            let guard = stack_guard();
            let there = on_worker_stack(|| {
                assert!(!in_goroutine());
                current_stack_ptr()
            });
            let unwound = std::panic::catch_unwind(|| on_worker_stack(|| panic!("inside")));
            assert!(unwound.is_err());
            assert!(in_goroutine());
            assert_eq!(stack_guard(), guard);
            suspend();
            let again = on_worker_stack(current_stack_ptr);
            *seen_inside.lock().unwrap() = vec![own, there, again];
        }));
        let here = current_stack_ptr();
        set_current_yielder(g.yielder_ptr());
        assert!(!g.resume());
        set_current_yielder(g.yielder_ptr());
        assert!(g.resume());
        clear_current_yielder();
        let seen = seen.lock().unwrap();
        let near = |at: usize| here.abs_diff(at) < 256 * 1024;
        assert!(!near(seen[0]), "the goroutine has a stack of its own");
        assert!(near(seen[1]) && near(seen[2]));
    }

    #[test]
    fn a_goroutine_moves_between_threads_and_unwinds_when_dropped_suspended() {
        struct Dropped(Arc<AtomicBool>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let held = Dropped(Arc::clone(&dropped));
        let mut g = Goroutine::new(Box::new(move || {
            let _held = held;
            loop {
                let caught = std::panic::catch_unwind(|| on_worker_stack(|| panic!("inside")));
                assert!(caught.is_err());
                suspend();
            }
        }));
        let turn = |mut g: Goroutine| {
            set_current_yielder(g.yielder_ptr());
            assert!(!g.resume());
            clear_current_yielder();
            g
        };
        g = turn(g);
        g = std::thread::spawn(move || turn(g)).join().unwrap();
        g = turn(g);
        assert!(!dropped.load(Ordering::Acquire));
        drop(g);
        assert!(dropped.load(Ordering::Acquire));
    }

    #[test]
    fn coroutine_suspends_and_resumes() {
        let trace: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        let trace_for_main = Arc::clone(&trace);
        let mut g = Goroutine::new(Box::new(move || {
            trace_for_main.lock().unwrap().push("a");
            suspend();
            trace_for_main.lock().unwrap().push("b");
            suspend();
            trace_for_main.lock().unwrap().push("c");
        }));
        // First resume: runs until first suspend.
        set_current_yielder(g.yielder_ptr());
        assert!(!g.resume());
        clear_current_yielder();
        assert_eq!(*trace.lock().unwrap(), vec!["a"]);
        // Second resume: runs until second suspend.
        set_current_yielder(g.yielder_ptr());
        assert!(!g.resume());
        clear_current_yielder();
        assert_eq!(*trace.lock().unwrap(), vec!["a", "b"]);
        // Third resume: runs to completion.
        set_current_yielder(g.yielder_ptr());
        assert!(g.resume());
        clear_current_yielder();
        assert_eq!(*trace.lock().unwrap(), vec!["a", "b", "c"]);
    }

    #[test]
    fn in_goroutine_returns_true_inside_running_coroutine() {
        let observation: Arc<Mutex<Option<bool>>> = Arc::new(Mutex::new(None));
        let observation_for_main = Arc::clone(&observation);
        let mut g = Goroutine::new(Box::new(move || {
            *observation_for_main.lock().unwrap() = Some(in_goroutine());
        }));
        assert!(!in_goroutine());
        set_current_yielder(g.yielder_ptr());
        let _ = g.resume();
        clear_current_yielder();
        assert_eq!(*observation.lock().unwrap(), Some(true));
        assert!(!in_goroutine());
    }
}
