//! Cooperative single-threaded process-global scheduler for
//! wasm32-unknown-unknown.
//!
//! The native [`sched_global`](super::sched_global) wires the
//! work-stealing M:N scheduler to a mio netpoller and a dedicated
//! poller thread. The browser playground has neither threads nor a
//! netpoller, so this module provides the same public surface with
//! cooperative single-threaded semantics:
//!
//! - [`spawn`] / [`try_spawn`] run the goroutine body to completion
//!   immediately (the eager `gossamer_coro::Goroutine` shim).
//! - [`park`] diverges through `gossamer_coro::suspend`: a goroutine
//!   that genuinely needs to block cannot make progress with no other
//!   thread to run, which is the documented v1 limit.
//! - the poller / timer / waker entry points are inert no-ops so that
//!   non-blocking programs run unchanged.

#![forbid(unsafe_code)]

use std::cell::Cell;
use std::io;
use std::panic::AssertUnwindSafe;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::platform::Instant;
use crate::sched::{Gid, Interest, MultiScheduler, OsPoller, ParkReason, Readiness, Step, Task};

static SCHEDULER: OnceLock<MultiScheduler> = OnceLock::new();
static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
static GID_ALLOC: AtomicU64 = AtomicU64::new(1_000_000);

/// Returns the process-wide cooperative scheduler.
#[must_use]
pub fn scheduler() -> &'static MultiScheduler {
    SCHEDULER.get_or_init(|| MultiScheduler::new(1))
}

/// Flags the runtime as shutting down. No poller thread to wake.
pub fn request_shutdown() {
    SHUTDOWN_REQUESTED.store(true, Ordering::Release);
}

/// Whether a goroutine other than the caller's could run now: never on wasm,
/// where each goroutine runs to completion when it is spawned.
#[must_use]
pub fn others_runnable() -> bool {
    false
}

/// No-op: every goroutine has already run to completion eagerly, so
/// there is nothing outstanding to drain at exit.
pub fn drain_goroutines_for_exit() {}

/// WebAssembly runs the scheduler eagerly, leaving no live work at exit.
pub(crate) fn program_storage_is_idle() -> bool {
    true
}

/// The eager WebAssembly scheduler has no native threads to join.
pub(crate) fn finish_idle_runtime() -> bool {
    true
}

/// Returns `true` once [`request_shutdown`] has been called.
#[must_use]
pub fn is_shutdown_requested() -> bool {
    SHUTDOWN_REQUESTED.load(Ordering::Acquire)
}

/// No-op: there is no poller thread to interrupt.
pub fn wake_poller() {}

/// Allocates a fresh gid for park/unpark bookkeeping outside of a
/// spawn (timers, callbacks). Monotonic, process-global.
#[must_use]
pub fn alloc_runtime_gid() -> Gid {
    Gid(GID_ALLOC.fetch_add(1, Ordering::Relaxed) as u32)
}

/// No-op: nothing is ever parked, so no waker is ever delivered.
pub fn register_waker(_gid: Gid, _waker: Box<dyn Fn() + Send + Sync>) {}

/// No-op counterpart to [`register_waker`].
pub fn forget_waker(_gid: Gid) {}

/// A one-shot timer handle; on the single-threaded runtime it never fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimerHandle {
    gid: Gid,
}

/// Returns a handle for a timer that never fires (no poller), which is
/// consistent with [`sleep_until`] returning immediately.
#[must_use]
pub fn add_timer(_deadline: Instant, _waker: Box<dyn Fn() + Send + Sync>) -> TimerHandle {
    TimerHandle {
        gid: alloc_runtime_gid(),
    }
}

/// No-op counterpart to [`add_timer`].
pub fn cancel_timer(_timer: TimerHandle) {}

/// Wakes goroutine `gid` on the one cooperative scheduler.
pub fn unpark(gid: Gid) {
    scheduler().unpark(gid);
}

/// Wakes the parked goroutines a cancellation reaches. A wasm goroutine runs
/// to completion when it is spawned and never parks, so there are none.
pub fn unpark_parked_where(_woken: fn(i64) -> bool) {}

/// Runs `f` against a stub poller. Reachable only from network std
/// modules, which are gated out of the wasm build; present so the
/// signature stays source-compatible with native.
pub fn with_poller<R>(f: impl FnOnce(&mut OsPoller) -> R) -> R {
    let mut poller = OsPoller::new().expect("stub OsPoller::new is infallible");
    f(&mut poller)
}

/// No readiness ever arrives on the single-threaded runtime.
pub fn drain_ready() -> io::Result<Vec<Readiness>> {
    Ok(Vec::new())
}

thread_local! {
    /// Gid of the goroutine currently running, biased by `+1` so `0`
    /// means "no goroutine" (matching the native convention).
    static CURRENT_GID: Cell<u32> = const { Cell::new(0) };
}

/// Returns the gid of the goroutine currently running, or `None` when
/// the caller is the main goroutine.
#[must_use]
pub fn current_gid() -> Option<Gid> {
    let raw = CURRENT_GID.with(Cell::get);
    if raw == 0 { None } else { Some(Gid(raw - 1)) }
}

pub(crate) fn current_gid_raw() -> u32 {
    CURRENT_GID.with(Cell::get)
}

pub(crate) fn set_current_gid_raw(raw: u32) {
    CURRENT_GID.with(|c| c.set(raw));
}

pub(crate) fn set_current_gid(gid: Gid) {
    set_current_gid_raw(gid.as_u32().wrapping_add(1));
}

/// Parker handle handed to the closure in [`park`].
#[derive(Debug, Clone, Copy)]
pub struct Parker {
    /// Identifier of the goroutine being parked.
    pub gid: Gid,
    /// Reason the goroutine is parking.
    pub reason: ParkReason,
}

/// Counts a channel becoming able to hand a value over. Kept for surface
/// parity with the native scheduler; nothing on wasm reads it, because the
/// state it guards against - a goroutine waiting for one that never runs -
/// cannot arise where every goroutine runs to completion at its spawn.
pub fn adjust_pending_handoffs(_ready: bool) {}

/// Counts the caller entering or leaving a channel wait. Inert here for the
/// same reason as [`adjust_pending_handoffs`].
pub fn adjust_channel_waiters(_entering: bool) {}

/// Counts a non-goroutine actor in or out. Inert on wasm, where no deadlock
/// report runs.
pub fn adjust_external_actors(_entering: bool) {}

/// The live non-goroutine actors; none are counted on wasm.
pub fn external_actors() -> usize {
    0
}

/// Marks the process as a running Gossamer program. Native uses this to keep
/// deadlock reporting off inside an embedder; the playground is only ever a
/// program, and reports nothing, so it records nothing.
pub fn mark_program_entered() {}

/// Records the calling thread as the one `main` runs on; the playground has
/// that thread alone.
pub fn mark_main_thread() {}

/// Whether the caller runs on the thread `main` runs on, which on wasm is
/// every caller.
#[must_use]
pub fn on_main_thread() -> bool {
    true
}

/// Whether a program's `main` has started. The playground is only ever a
/// program, never a library a host calls into.
#[must_use]
pub fn program_entered() -> bool {
    true
}

/// Reports a deadlock before blocking. Inert on wasm: a channel operation
/// that cannot complete immediately goes on to [`park`], which diverges with
/// the documented "blocking not supported" message. That message names the
/// real limit of this target, so a second report would say less, not more.
pub fn report_deadlock_if_stuck(_op: &str) {}

/// The browser build has no other actor to wait on; see
/// [`report_deadlock_if_stuck`].
pub fn report_cancellable_wait_if_stuck(
    _op: &str,
    _still_waiting: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
) {
}

/// Records `main` waiting on the program. Inert here for the same reason as
/// [`report_deadlock_if_stuck`].
pub fn main_waits_on(_op: &str, _still_waiting: std::sync::Arc<dyn Fn() -> bool + Send + Sync>) {}

/// The browser settles every goroutine at its spawn, so `main` never drains
/// one that is still waiting.
pub fn main_drains(
    _op: &str,
    _still_waiting: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
    _on_blocked: std::sync::Arc<dyn Fn() + Send + Sync>,
) {
}

/// Records `main` leaving a wait. Inert on wasm.
pub fn end_main_wait() {}

/// Suspends the calling goroutine. With no other thread to make
/// progress, a real block cannot be satisfied, so after running `arm`
/// (which would register the wakeup source on native) this diverges
/// through `gossamer_coro::suspend`, panicking with the documented
/// "blocking not supported in the wasm playground" message.
pub fn park(reason: ParkReason, arm: impl FnOnce(&Parker)) {
    let gid = current_gid().unwrap_or(Gid(0));
    let parker = Parker { gid, reason };
    arm(&parker);
    gossamer_coro::suspend();
}

/// Would suspend on `io` readiness; the network std modules that call
/// this are gated out of the wasm build, so this is unreachable in
/// practice. Diverges if ever reached.
pub fn wait_io<S: ?Sized>(_io: &mut S, _interest: Interest) -> io::Result<()> {
    park(ParkReason::Io, |_parker| {});
    Ok(())
}

/// Wasm has no OS netpoller.  This follows [`wait_io`] and diverges through
/// the documented unsupported-blocking path when reached.
pub fn wait_io_until<S: ?Sized>(
    _io: &mut S,
    _interest: Interest,
    _deadline: Instant,
) -> io::Result<bool> {
    park(ParkReason::Io, |_parker| {});
    Ok(false)
}

/// Returns immediately. Cooperative single-threaded time cannot block
/// the only thread; programs that depend on real sleeping should run
/// with `gos` locally.
pub fn sleep_until(_deadline: Instant) {}

/// Wasm has no worker threads. Run the closure inline; callers that need true
/// blocking already reach the documented unsupported-blocking path elsewhere.
pub fn run_blocking<T, F>(label: &'static str, f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    std::panic::catch_unwind(AssertUnwindSafe(f)).map_err(|panic| {
        if let Some(s) = panic.downcast_ref::<&str>() {
            format!("{label}: blocking operation panicked: {s}")
        } else if let Some(s) = panic.downcast_ref::<String>() {
            format!("{label}: blocking operation panicked: {s}")
        } else {
            format!("{label}: blocking operation panicked: panic")
        }
    })
}

/// Runs `task` to completion immediately, returning `Some(gid)`.
#[must_use]
pub fn try_spawn(task: Box<dyn FnOnce() + Send + 'static>) -> Option<Gid> {
    let coro = gossamer_coro::Goroutine::new(task);
    scheduler().try_spawn(GoroutineTask {
        coro,
        cohort: 0,
        waiting_under: 0,
    })
}

/// Runs `task` to completion immediately, returning its gid.
#[allow(
    clippy::must_use_candidate,
    reason = "fire-and-forget spawn is the common shape; Gid is informational"
)]
pub fn spawn(task: Box<dyn FnOnce() + Send + 'static>) -> Gid {
    let coro = gossamer_coro::Goroutine::new(task);
    scheduler().spawn(GoroutineTask {
        coro,
        cohort: 0,
        waiting_under: 0,
    })
}

/// Adapts a [`gossamer_coro::Goroutine`] into the scheduler's [`Task`].
/// On wasm the coro resumes the body to completion (or catches its
/// panic) on the first step, so one `step` always settles it.
struct GoroutineTask {
    coro: gossamer_coro::Goroutine,
    /// The goroutine's current cohort and the cohort it waits under, put in
    /// place while it runs so its spawner's are back when it returns.
    cohort: i64,
    waiting_under: i64,
}

impl Task for GoroutineTask {
    fn step(&mut self) -> Step {
        let spawner = crate::c_abi::cohort::swap_current(self.cohort, self.waiting_under);
        let done = self.coro.resume();
        (self.cohort, self.waiting_under) =
            crate::c_abi::cohort::swap_current(spawner.0, spawner.1);
        if done { Step::Done } else { Step::Yield }
    }
}

/// The marker [`syscall_enter`] answers; it holds nothing to release.
pub struct SyscallGuard;

/// Marks the caller as inside a blocking system call. A wasm build runs one
/// thread with no workers to hand off to, so there is nothing to mark.
#[must_use]
pub fn syscall_enter() -> SyscallGuard {
    SyscallGuard
}

/// [`syscall_enter`] without a guard; nothing to mark on wasm.
pub fn syscall_mark() {}

/// Leaves a [`syscall_mark`]; nothing to leave on wasm.
pub fn syscall_unmark() {}

/// The index of the thread running the caller. A wasm build runs one thread.
#[must_use]
pub fn worker_index() -> usize {
    0
}

/// Whether the caller is a scheduler worker; wasm runs no workers.
#[must_use]
pub fn on_worker() -> bool {
    false
}

/// The wasm runtime runs goroutines on one worker.
#[must_use]
pub fn max_procs() -> usize {
    1
}

/// The wasm runtime runs goroutines on one worker whatever is asked.
pub fn set_max_procs(_n: usize) -> usize {
    1
}
