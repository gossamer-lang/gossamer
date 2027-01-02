//! Work-stealing M:N scheduler.
//!
//! Each worker thread owns a [`crossbeam_deque::Worker`] local deque
//! plus a [`Stealer`] handle published into the shared `MultiState`.
//! When a worker drains its local deque it first tries the global
//! [`Injector`], then steals from a peer chosen round-robin. Spawning
//! from outside the scheduler pushes onto the injector so any worker
//! can pick the new task up.
//!
//! The model follows Go's P/M split:
//!
//! - A `Worker<SendTask>` is the "P" - the run-queue half a worker
//!   thread owns exclusively.
//! - The OS thread driving a `Worker` is the "M".
//! - Goroutines (`SendTask`) are the "G".
//!
//! When a goroutine parks (e.g. blocked on I/O or a mutex), the M
//! removes it from the local deque, hands it to the side `parked` map
//! keyed by [`Gid`], and continues running other tasks. An external
//! agent (poller, mutex-release, channel-send) calls
//! [`MultiScheduler::unpark`] to resurrect the parked goroutine onto a
//! ready queue. Workers waiting on an empty deque park themselves on a
//! per-worker [`Condvar`] until either new work lands or another
//! worker shouts via the `wake_one` helper.

#![forbid(unsafe_code)]

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_deque::{Injector, Steal, Stealer, Worker as Deque};
use parking_lot::{Condvar, Mutex};

use super::task::{Gid, GidMap, GidSet, Step, Task};
use crate::platform::Instant;

/// Monotonic process-start anchor. Yield timestamps are encoded as
/// `Instant::now().duration_since(*PROCESS_START).as_micros() as u64`
/// so a single `AtomicU64::store` per Yield replaces the prior
/// `Mutex<Vec<Instant>>` write.
fn process_start() -> &'static Instant {
    static PROCESS_START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    PROCESS_START.get_or_init(Instant::now)
}

/// How long ago `since`, a coarse reading, was.
fn waited_since(since: Instant) -> Duration {
    crate::platform::coarse_now().saturating_duration_since(since)
}

fn micros_since_start(at: Instant) -> u64 {
    at.saturating_duration_since(*process_start())
        .as_micros()
        .min(u128::from(u64::MAX)) as u64
}

/// The time a worker records at each change of goroutine, to within a timer
/// tick. The watchdog compares it with a reading of the same clock.
#[inline]
fn now_micros_since_start() -> u64 {
    micros_since_start(crate::platform::coarse_now())
}

fn nanos_since_start(at: Instant) -> u64 {
    u64::try_from(at.saturating_duration_since(*process_start()).as_nanos()).unwrap_or(u64::MAX)
}

/// The time a worker has spent waiting. Only the worker writes it; its peers
/// read it to tell how much more it could do.
#[derive(Default)]
struct WaitClock {
    /// Nanoseconds spent in the waits that ended.
    ended: AtomicU64,
    /// When the current wait began, in nanoseconds since the process started,
    /// or zero outside one.
    since: AtomicU64,
}

impl WaitClock {
    fn begin(&self, now: Instant) {
        self.since
            .store(nanos_since_start(now).max(1), Ordering::Relaxed);
    }

    fn end(&self, now: Instant) {
        let waited = nanos_since_start(now).saturating_sub(self.since.load(Ordering::Relaxed));
        self.since.store(0, Ordering::Relaxed);
        let ended = self.ended.load(Ordering::Relaxed) + waited;
        self.ended.store(ended, Ordering::Release);
    }

    /// Nanoseconds waited until `now`, the current wait included. A reading
    /// taken as a wait ends may leave that one out.
    fn total(&self, now: u64) -> u64 {
        let ended = self.ended.load(Ordering::Acquire);
        match self.since.load(Ordering::Relaxed) {
            0 => ended,
            since => ended + now.saturating_sub(since),
        }
    }
}

/// Task stored in the multi-M scheduler. Requires `Send` so workers
/// on different threads can pull from a shared queue.
pub trait SchedTask: Task + Send {}
impl<T: Task + Send> SchedTask for T {}

/// Boxed schedulable task moved through the deques and injector.
pub type SendTask = Box<GidStamped<dyn SchedTask + Send>>;

/// Reason a goroutine has been parked. Carried alongside the task in
/// the `parked` table so introspection / debugging tools can attribute
/// the wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParkReason {
    /// Generic park - the runtime did not specify a more specific
    /// reason.
    Other,
    /// Waiting on a channel send / receive.
    Chan,
    /// Waiting on a mutex / rwlock / once / wait-group.
    Sync,
    /// Waiting on the netpoller for a socket to become readable /
    /// writable.
    Io,
    /// Waiting on a timer to expire.
    Timer,
}

/// Snapshot of goroutines currently parked by wait category.
///
/// These are instantaneous counts, not accumulated contention or wait-time
/// metrics. They are intended for diagnostics such as the pprof mutex and
/// block endpoints.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ParkedReasonCounts {
    /// Parks for which the runtime did not supply a more specific reason.
    pub other: usize,
    /// Goroutines waiting on a channel send or receive.
    pub chan: usize,
    /// Goroutines waiting on synchronization primitives.
    pub sync: usize,
    /// Goroutines waiting for socket readiness.
    pub io: usize,
    /// Goroutines waiting for a timer.
    pub timer: usize,
}

/// Accumulated time goroutines spent parked, grouped by wait category.
///
/// Values are monotonic microseconds since the scheduler was created. They
/// are deliberately cumulative, so callers can take two snapshots and
/// compute a delta without coordinating with parked goroutines.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ParkWaitStats {
    /// Time spent in generic runtime waits.
    pub other_micros: u64,
    /// Time spent waiting on channel operations.
    pub chan_micros: u64,
    /// Time spent waiting on synchronization primitives.
    pub sync_micros: u64,
    /// Time spent waiting for I/O readiness.
    pub io_micros: u64,
    /// Time spent waiting for timers.
    pub timer_micros: u64,
}

/// One scheduler event captured by [`MultiScheduler::start_execution_trace`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutionTraceEvent {
    /// Monotonic timestamp in microseconds since scheduler process start.
    pub timestamp_micros: u64,
    /// Event name (`spawn`, `park`, or `unpark`).
    pub name: &'static str,
    /// Goroutine the event concerns.
    pub gid: u32,
    /// Wait category for a park event, otherwise `None`.
    pub reason: Option<ParkReason>,
}

/// Statistics produced by [`MultiScheduler`].
#[derive(Debug, Default, Clone, Copy)]
pub struct MultiStats {
    /// Total tasks spawned.
    pub spawned: u64,
    /// Total tasks completed.
    pub finished: u64,
    /// Total `Task::step` calls issued across all workers.
    pub steps: u64,
    /// Total [`Step::Yield`] observations across all workers.
    pub yields: u64,
    /// Total successful steals from peer workers.
    pub steals: u64,
    /// Total successful pulls from the global injector.
    pub injects: u64,
    /// Total goroutines parked at least once.
    pub parks: u64,
    /// Total `unpark` calls that successfully resurrected a parked
    /// goroutine.
    pub unparks: u64,
}

/// One thread slot's share of the scheduler counters.
#[derive(Default, Debug)]
struct StatShard {
    spawned: AtomicU64,
    finished: AtomicU64,
    steps: AtomicU64,
    yields: AtomicU64,
    steals: AtomicU64,
    injects: AtomicU64,
    parks: AtomicU64,
    unparks: AtomicU64,
}

/// Thread slots the scheduler counters are split across.
const STAT_SHARDS: usize = 64;

/// The scheduler counters, split by thread so the workers that bump them on
/// every step and park each write a cache line of their own; a snapshot sums
/// the shards.
#[derive(Debug)]
struct AtomicStats {
    shards: Box<[crossbeam_utils::CachePadded<StatShard>]>,
}

impl Default for AtomicStats {
    fn default() -> Self {
        Self {
            shards: (0..STAT_SHARDS)
                .map(|_| crossbeam_utils::CachePadded::default())
                .collect(),
        }
    }
}

/// This thread's shard of [`AtomicStats`], chosen the first time it counts.
fn stat_shard_index() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static SHARD: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
    }
    SHARD.with(|shard| {
        if shard.get() == usize::MAX {
            shard.set(NEXT.fetch_add(1, Ordering::Relaxed) % STAT_SHARDS);
        }
        shard.get()
    })
}

#[allow(
    clippy::struct_field_names,
    reason = "unit-bearing atomics mirror the public snapshot"
)]
#[derive(Default, Debug)]
struct ParkWaitShard {
    other_micros: AtomicU64,
    chan_micros: AtomicU64,
    sync_micros: AtomicU64,
    io_micros: AtomicU64,
    timer_micros: AtomicU64,
}

/// Time goroutines spent parked, by reason, split by thread as
/// [`AtomicStats`] is: every unpark adds to it.
#[derive(Debug)]
struct AtomicParkWaitStats {
    shards: Box<[crossbeam_utils::CachePadded<ParkWaitShard>]>,
}

impl Default for AtomicParkWaitStats {
    fn default() -> Self {
        Self {
            shards: (0..STAT_SHARDS)
                .map(|_| crossbeam_utils::CachePadded::default())
                .collect(),
        }
    }
}

impl AtomicParkWaitStats {
    fn add(&self, reason: ParkReason, elapsed: Duration) {
        let micros = elapsed.as_micros().min(u128::from(u64::MAX)) as u64;
        let shard = &self.shards[stat_shard_index()];
        let target = match reason {
            ParkReason::Other => &shard.other_micros,
            ParkReason::Chan => &shard.chan_micros,
            ParkReason::Sync => &shard.sync_micros,
            ParkReason::Io => &shard.io_micros,
            ParkReason::Timer => &shard.timer_micros,
        };
        target.fetch_add(micros, Ordering::Relaxed);
    }

    fn snapshot(&self) -> ParkWaitStats {
        let mut total = ParkWaitStats::default();
        for shard in &*self.shards {
            total.other_micros += shard.other_micros.load(Ordering::Relaxed);
            total.chan_micros += shard.chan_micros.load(Ordering::Relaxed);
            total.sync_micros += shard.sync_micros.load(Ordering::Relaxed);
            total.io_micros += shard.io_micros.load(Ordering::Relaxed);
            total.timer_micros += shard.timer_micros.load(Ordering::Relaxed);
        }
        total
    }
}

impl AtomicStats {
    /// The shard this thread counts in.
    fn shard(&self) -> &StatShard {
        &self.shards[stat_shard_index()]
    }

    fn snapshot(&self) -> MultiStats {
        let mut total = MultiStats::default();
        for shard in &*self.shards {
            total.spawned += shard.spawned.load(Ordering::Relaxed);
            total.finished += shard.finished.load(Ordering::Relaxed);
            total.steps += shard.steps.load(Ordering::Relaxed);
            total.yields += shard.yields.load(Ordering::Relaxed);
            total.steals += shard.steals.load(Ordering::Relaxed);
            total.injects += shard.injects.load(Ordering::Relaxed);
            total.parks += shard.parks.load(Ordering::Relaxed);
            total.unparks += shard.unparks.load(Ordering::Relaxed);
        }
        total
    }
}

/// The goroutines placed on one worker index, on a cache line of its own:
/// every worker writes its own count and reads its peers'.
type HomedCount = crossbeam_utils::CachePadded<AtomicUsize>;

/// Per-worker shared handles published into [`Shared`] so peers can
/// steal from this worker and so the scheduler can wake it.
struct WorkerSlot {
    /// This worker's position in the pool, which names its poller.
    index: usize,
    /// Steal half of this worker's deque. Used by other workers when
    /// their local deque is empty.
    stealer: Stealer<SendTask>,
    /// Per-worker incoming queue. `unpark(gid)` pushes the
    /// resurrected task onto the home worker's `inbox` so the
    /// goroutine resumes on the same OS thread it parked on.
    /// Required because stackful coroutines from `gossamer-coro`
    /// (corosensei) are not safe to migrate across OS threads
    /// while suspended.
    inbox: Injector<SendTask>,
    /// `true` while the OS thread for this worker is parked on the
    /// `cv` waiting for new work.
    parked: AtomicBool,
    /// `true` while the worker waits briefly for work before it parks
    /// ([`work_arrives_soon`]): it runs no goroutine, as a parked one does.
    spinning: AtomicBool,
    /// `true` while the parked worker waits in its poller rather than on
    /// `cv`, so a wake reaches it through the poller's waker.
    polling: AtomicBool,
    /// `true` while a goroutine of this worker waits in the poller in the
    /// worker's place ([`wait_for_worker`]), so the pool is not idle though
    /// every worker is parked.
    hosting: AtomicBool,
    /// How long this worker has waited for something to run.
    waits: WaitClock,
    /// How many goroutines and connections this worker's latest poll found
    /// ready, or zero while it waits.
    backlog: AtomicUsize,
    /// When a crowded peer last chose this worker to take a connection, in
    /// nanoseconds since the process started.
    chosen: AtomicU64,
    /// Goroutines placed on this worker that have not finished. A goroutine
    /// runs on the worker it was placed on for its whole life, so this is the
    /// load a new placement weighs.
    homed: Arc<HomedCount>,
    /// Mutex/condvar pair - workers park here when their deque is
    /// empty; spawn / unpark calls notify this condvar.
    cv: Condvar,
    cv_mu: Mutex<()>,
    /// `true` when this slot has been retired (e.g. because
    /// `set_max_procs` shrank the worker count). Workers consult this
    /// before parking and exit.
    retired: AtomicBool,
    /// Monotonic micros-since-process-start of this worker's most
    /// recent `Yield`/`Done` boundary. The watchdog reads it lock-
    /// free; the worker writes it lock-free at each safepoint.
    /// Replaces the previous `Mutex<Vec<Instant>>` on `Shared`,
    /// which serialised every Yield on a single global lock.
    last_yield_micros: AtomicU64,
    /// The watchdog pass during which this worker entered a blocking system
    /// call, or zero outside one. Written lock-free by the worker, read by
    /// the watchdog; a stamp of the pass, not a clock reading, keeps the
    /// mark to two plain stores.
    syscall_pass: AtomicU64,
    /// The scheduler's watchdog pass counter, which [`syscall_enter`] stamps.
    watchdog_pass: Arc<AtomicU64>,
    /// The watchdog's wake state, which entering a blocking call rings when
    /// work is waiting.
    bell: Arc<WatchdogBell>,
    /// The global queue, read when entering a blocking call.
    injector: Arc<Injector<SendTask>>,
    /// Whether the watchdog started an extra worker for this worker's
    /// current system call, which leaving the call gives back.
    handed_off: AtomicBool,
}

/// How long a worker may sit in a blocking system call while goroutines wait
/// before the watchdog starts another worker to run them: a call still
/// running at a watchdog pass that also saw it running, so it has lasted at
/// least one sleep between passes. A page-cache read finishes well inside it
/// and never pays for a thread.
pub const SYSCALL_HANDOFF_THRESHOLD: Duration = WATCHDOG_INTERVAL;

/// The watchdog's sleep between passes.
const WATCHDOG_INTERVAL: Duration = Duration::from_millis(5);

/// How long the top worker sits idle, with no goroutine placed on it, before
/// its thread exits. A worker's thread, stack, allocator heap, and cached
/// goroutine stacks stay resident while it lives, so a burst would otherwise
/// keep its peak worker count for the life of the process. Load that recurs
/// within the window keeps its workers.
const IDLE_RETIRE_AFTER: Duration = Duration::from_secs(10);

/// Finished goroutine stacks the pool keeps once workers retire. A pooled
/// stack keeps a few pages and its page tables, so an idle program holds a
/// few for a quick restart rather than the full pool.
const PARKED_STACK_CACHE_DEPTH: usize = 4;

thread_local! {
    /// The slot of the scheduler worker running on this thread, if any.
    static CURRENT_SLOT: std::cell::RefCell<Option<Arc<WorkerSlot>>> =
        const { std::cell::RefCell::new(None) };
    /// Whether the worker loop runs on this thread. Without a destructor it
    /// reads without a registration check, so a foreign call made off the
    /// pool skips [`CURRENT_SLOT`] altogether.
    static ON_WORKER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Goroutines one wake may fetch ahead of running them. More would push one
/// another out of the cache again before they run.
const FETCHED_AHEAD: usize = 32;

/// Bytes of a goroutine's innermost frames fetched ahead of its next run: the
/// calls between its wait and the code that goes on after it. The frames
/// further out are often not reached before the next wait.
const FETCHED_FRAME_BYTES: usize = 1024;

/// Asks the processor for the memory a parked goroutine's next run starts
/// with: its task, and the frames it returns through.
///
/// A goroutine that waited behind thousands of others finds its frames in main
/// memory, and each return needs the address the one before it loads, so they
/// would arrive one at a time.
fn fetch_ahead(task: &SendTask) {
    let memory = std::ptr::from_ref(&**task).cast::<u8>().addr();
    crate::platform::prefetch(memory..memory + std::mem::size_of_val(&**task));
    let frames = &task.parked.frames;
    crate::platform::prefetch(frames.start..frames.end.min(frames.start + FETCHED_FRAME_BYTES));
}

/// Goroutines woken on a worker's own thread, for that worker to queue.
struct LocalWoken {
    /// The index of the worker running on this thread, while it is live.
    index: Option<usize>,
    /// The scheduler that worker belongs to: indices repeat across the
    /// schedulers one process may run.
    scheduler: *const Shared,
    tasks: Vec<SendTask>,
}

impl LocalWoken {
    /// Keeps `task` when this thread is the live worker of `scheduler` it is
    /// pinned to, answering it back otherwise.
    fn offer(
        &mut self,
        scheduler: *const Shared,
        home: usize,
        task: SendTask,
    ) -> Result<(), SendTask> {
        if self.index == Some(home) && std::ptr::eq(self.scheduler, scheduler) {
            if self.tasks.len() < FETCHED_AHEAD {
                fetch_ahead(&task);
            }
            self.tasks.push(task);
            Ok(())
        } else {
            Err(task)
        }
    }
}

thread_local! {
    static LOCAL_WOKEN: std::cell::RefCell<LocalWoken> = const {
        std::cell::RefCell::new(LocalWoken {
            index: None,
            scheduler: std::ptr::null(),
            tasks: Vec::new(),
        })
    };
}

/// One of the first `n` worker indices, a different one for most ids.
fn spread(id: u32, n: usize) -> usize {
    // Fibonacci hashing: consecutive ids land far apart.
    let mixed = u64::from(id.wrapping_mul(0x9E37_79B1));
    usize::try_from((mixed * n as u64) >> 32).unwrap_or(0)
}

/// Fewest goroutines one non-blocking poll must find ready for it to count
/// as a sign that a worker has more connections than it can serve.
const CROWDED_READY: usize = 8;

/// Crowded polls in a row before a worker looks for idle peers.
const CROWDED_POLLS: u32 = 4;

/// The longest a crowded worker goes between looks, in polls, while every
/// look finds its peers busy too.
const CROWDED_POLLS_MAX: u32 = 1024;

impl WorkerSlot {
    /// Claims this worker's one connection of the current window for the
    /// caller. Answers `false` when a peer has claimed it.
    fn choose(&self, now: u64) -> bool {
        let last = self.chosen.load(Ordering::Relaxed);
        now.saturating_sub(last) >= SPARE_WINDOW.as_nanos() as u64
            && self
                .chosen
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
    }
}

/// The shortest time over which a crowded worker measures how long its peers
/// waited.
const SPARE_WINDOW: Duration = Duration::from_millis(5);

/// A peer has room for more connections when it waited for at least one part in
/// this many of the time measured. Under an even load that fills every core,
/// workers wait less than that and connections stay where they are.
const SPARE_SHARE: u64 = 4;

/// A worker has no time to spare when it waited for less than one part in this
/// many of the time measured. One that waited longer can serve what it holds,
/// however many connections a poll finds ready at once.
const FULL_SHARE: u64 = 16;

/// A busy peer has room for more connections when its backlog is this much
/// shorter than half the crowded worker's, a gap an even load rarely opens.
const BACKLOG_GAP: usize = 8;

/// Whether this worker is crowded while others are less so, and which of those
/// can take connections from it. A goroutine stays on its worker, so a
/// server's load stays where its connections were placed unless the connections
/// that turn out busy move.
struct Crowding {
    /// Crowded polls in a row.
    polls: u32,
    /// How many of them the next look waits for.
    wanted: u32,
    /// How many the look after one that finds every peer busy waits for.
    pause: u32,
    /// When `waited` was read, in nanoseconds since the process started, or
    /// `None` when nothing is being measured.
    since: Option<u64>,
    /// How long each worker had waited by then, and how much of it since the
    /// reading before, by its index.
    waited: Vec<(u64, u64)>,
    /// The workers that should take one connection each.
    takers: Vec<usize>,
}

thread_local! {
    static CROWDING: std::cell::RefCell<Crowding> = const {
        std::cell::RefCell::new(Crowding {
            polls: 0,
            wanted: CROWDED_POLLS,
            pause: CROWDED_POLLS,
            since: None,
            waited: Vec::new(),
            takers: Vec::new(),
        })
    };
}

impl Crowding {
    /// Records a poll by the worker `slot` that found `ready` goroutines and
    /// connections.
    fn note_poll(&mut self, ready: usize, slot: &WorkerSlot, shared: &Shared) {
        if slot.backlog.load(Ordering::Relaxed) != ready {
            slot.backlog.store(ready, Ordering::Relaxed);
        }
        self.takers.clear();
        if ready < CROWDED_READY {
            self.polls = 0;
            self.since = None;
            return;
        }
        self.polls += 1;
        if self.polls < self.wanted {
            return;
        }
        self.polls = 0;
        let now = nanos_since_start(Instant::now());
        self.look(ready, now, slot, shared, cores());
    }

    /// Finds the peers that waited much of the time since the last look or have
    /// a much shorter backlog than `ready`, or starts measuring. Each takes one
    /// connection a window from all its peers together, so that the next look
    /// at it shows what the connection added.
    fn look(&mut self, ready: usize, now: u64, own: &WorkerSlot, shared: &Shared, cores: u64) {
        self.wanted = CROWDED_POLLS;
        let window = self.since.map(|since| now.saturating_sub(since));
        if window.is_some_and(|window| window < SPARE_WINDOW.as_nanos() as u64) {
            return;
        }
        let workers = shared.workers.lock();
        self.waited.resize(workers.len(), (0, 0));
        for (slot, waited) in workers.iter().zip(&mut self.waited) {
            let total = slot.waits.total(now);
            waited.1 = total.saturating_sub(waited.0);
            waited.0 = total;
        }
        if let Some(window) = window
            && self.waited[own.index].1 < window / FULL_SHARE
            && self.has_free_core(window, cores)
        {
            let oldest = (now - window) / 1000;
            for (slot, (_, waited)) in workers.iter().zip(&self.waited) {
                // A peer in a long step has not looked at its backlog lately.
                let steps = slot.last_yield_micros.load(Ordering::Acquire) >= oldest;
                let shorter = slot.backlog.load(Ordering::Relaxed) * 2 + BACKLOG_GAP <= ready;
                if (*waited >= window / SPARE_SHARE || (steps && shorter))
                    && self.takers.len() < ready / 2
                    && !slot.retired.load(Ordering::Acquire)
                    && slot.choose(now)
                {
                    self.takers.push(slot.index);
                }
            }
        }
        drop(workers);
        self.since = Some(now);
        if !self.takers.is_empty() {
            self.pause = CROWDED_POLLS;
        } else if window.is_some() {
            self.since = None;
            self.pause = (self.pause * 2).min(CROWDED_POLLS_MAX);
            self.wanted = self.pause;
        }
    }

    /// Whether a peer that takes more work has a core to do it on. Every worker
    /// has its own where there are no more workers than cores. Where there are,
    /// the workers must have left a whole core free in `window`: past that, one
    /// is behind for want of a core, and another busy peer only adds to it.
    fn has_free_core(&self, window: u64, cores: u64) -> bool {
        let ran = |(_, waited): &(u64, u64)| window.saturating_sub(*waited);
        self.waited.len() as u64 <= cores
            || self.waited.iter().map(ran).sum::<u64>() <= window.saturating_mul(cores - 1)
    }
}

/// How many cores this process may use.
fn cores() -> u64 {
    static CORES: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *CORES.get_or_init(|| std::thread::available_parallelism().map_or(u64::MAX, |n| n.get() as u64))
}

/// A worker with time to spare that a connection served here should move to,
/// when this one has more than it can serve. Each answer is for one connection.
// Must not be inlined: a goroutine calls it, and the thread-local it reads is
// that of the thread running it now.
#[inline(never)]
pub(crate) fn take_idle_peer() -> Option<usize> {
    CROWDING.with_borrow_mut(|crowding| crowding.takers.pop())
}

/// The worker running on a thread, for a goroutine that waits in its place.
struct Host {
    slot: Arc<WorkerSlot>,
    shared: Arc<Shared>,
    deque: std::rc::Rc<Deque<SendTask>>,
}

thread_local! {
    static HOST: std::cell::RefCell<Option<Host>> = const { std::cell::RefCell::new(None) };
}

/// How a [`wait_for_worker`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostedWait {
    /// The worker has something else to do, so the goroutine must park.
    Busy,
    /// The pass ended, and found no goroutine ready.
    Passed,
    /// The pass ended and goroutines it found ready are queued. The caller
    /// yields, which puts it behind them.
    GiveWay,
}

/// Waits in `poller`, the calling goroutine's worker's own, for as long as the
/// worker would park there. With nothing else for the worker to run, the
/// goroutine then goes on without being suspended and woken in between.
// Must not be inlined: a goroutine calls it, and the thread-locals it reads
// are those of the thread running it now.
#[inline(never)]
pub(crate) fn wait_for_worker(poller: &'static crate::netpoll::Poller) -> HostedWait {
    HOST.with_borrow(|host| {
        let Some(Host {
            slot,
            shared,
            deque,
        }) = host
        else {
            return HostedWait::Busy;
        };
        // A wake from another thread is waited for briefly before the worker
        // sleeps, which only the worker does.
        if !deque.is_empty() || shared.awaits_wake_from_elsewhere(slot.index) {
            return HostedWait::Busy;
        }
        let mut woken = WOKEN.take();
        let now = Instant::now();
        let deferred = crate::mark_thread_idle_at(now);
        slot.hosting.store(true, Ordering::SeqCst);
        let park = pass_while_parked(slot, shared, poller, (now, deferred), true, &mut woken);
        slot.hosting.store(false, Ordering::SeqCst);
        let Park::Waited(ended) = park else {
            // Nothing polled, so nothing woke.
            WOKEN.set(woken);
            return HostedWait::Busy;
        };
        slot.last_yield_micros
            .store(micros_since_start(ended), Ordering::Release);
        shared.note_running_again();
        crate::sched_global::unpark_all(&mut woken);
        WOKEN.set(woken);
        if local_woken_pending() {
            queue_local_woken(deque);
            HostedWait::GiveWay
        } else {
            HostedWait::Passed
        }
    })
}

/// Moves the goroutines woken on this worker's thread onto its queue.
fn queue_local_woken(deque: &Deque<SendTask>) {
    LOCAL_WOKEN.with_borrow_mut(|local| {
        for task in local.tasks.drain(..) {
            deque.push(task);
        }
    });
}

/// [`LocalWoken::offer`] on the calling thread's list.
// Not inlined: a goroutine that wakes another in a loop may change threads
// between two wakes, and each must find the list of the thread it runs on.
#[inline(never)]
fn offer_to_this_thread(
    scheduler: *const Shared,
    home: usize,
    task: SendTask,
) -> Result<(), SendTask> {
    LOCAL_WOKEN.with_borrow_mut(|local| local.offer(scheduler, home, task))
}

/// Whether goroutines woken on this thread wait to be queued.
fn local_woken_pending() -> bool {
    LOCAL_WOKEN.with_borrow(|local| !local.tasks.is_empty())
}

/// The pool index of the scheduler worker running on this thread, if any.
// Not inlined: a goroutine may have changed threads since its last call, and each
// call must read the thread-locals of the thread it runs on.
#[inline(never)]
pub(crate) fn current_worker_index() -> Option<usize> {
    CURRENT_SLOT.with(|current| current.borrow().as_ref().map(|slot| slot.index))
}

/// Marks this worker as inside a blocking system call until the guard drops.
/// Off a worker thread it does nothing.
#[must_use]
pub fn syscall_enter() -> SyscallGuard {
    syscall_mark();
    SyscallGuard { _marked: () }
}

/// Whether a scheduler worker runs on this thread.
#[inline]
pub fn on_worker() -> bool {
    ON_WORKER.with(std::cell::Cell::get)
}

/// Marks the worker on this thread, if any, as inside a blocking system call
/// until the matching [`syscall_unmark`] on the same thread.
// Not inlined: a goroutine may have changed threads since its last call, and each
// call must read the thread-locals of the thread it runs on.
#[inline(never)]
pub fn syscall_mark() {
    // The goroutine blocks its thread without suspending.
    crate::c_abi::http_responses::send_held();
    if !ON_WORKER.with(std::cell::Cell::get) {
        return;
    }
    let _ = CURRENT_SLOT.try_with(|current| {
        if let Some(slot) = current.borrow().as_ref() {
            let pass = slot.watchdog_pass.load(Ordering::Relaxed);
            slot.syscall_pass.store(pass, Ordering::Release);
            slot.bell.in_syscall.fetch_add(1, Ordering::SeqCst);
            // Work queued before the count rose found no call to hand off
            // from, so the watchdog is woken for it here.
            if !slot.inbox.is_empty() || !slot.stealer.is_empty() || !slot.injector.is_empty() {
                slot.bell.ring();
            }
        }
    });
}

/// Leaves the system call [`syscall_mark`] marked, giving back a worker the
/// watchdog started for it.
// Not inlined: a goroutine may have changed threads since its last call, and each
// call must read the thread-locals of the thread it runs on.
#[inline(never)]
pub fn syscall_unmark() {
    if !ON_WORKER.with(std::cell::Cell::get) {
        return;
    }
    let handed_off = CURRENT_SLOT
        .try_with(|current| {
            let current = current.borrow();
            let Some(slot) = current.as_ref() else {
                return false;
            };
            slot.syscall_pass.store(0, Ordering::Release);
            slot.bell.in_syscall.fetch_sub(1, Ordering::SeqCst);
            // Checked before the swap so a call the watchdog left alone
            // takes no locked operation.
            slot.handed_off.load(Ordering::Acquire) && slot.handed_off.swap(false, Ordering::AcqRel)
        })
        .unwrap_or(false);
    if handed_off {
        crate::sched_global::scheduler().end_syscall_handoff();
    }
}

/// Leaves the system call [`syscall_enter`] marked, giving back a worker the
/// watchdog started for it. A blocking call never yields, so the guard drops
/// on the thread, and so the worker slot, that marked it.
pub struct SyscallGuard {
    _marked: (),
}

impl Drop for SyscallGuard {
    fn drop(&mut self) {
        syscall_unmark();
    }
}

impl WorkerSlot {
    fn wake(&self) {
        if self.parked.swap(false, Ordering::SeqCst) {
            // The worker counts as running from here; its idle time is not a
            // goroutine overstaying.
            self.last_yield_micros
                .store(now_micros_since_start(), Ordering::Release);
            if self.polling.load(Ordering::SeqCst)
                && let Some(poller) = crate::netpoll::worker_poller(self.index)
            {
                poller.wake();
                return;
            }
            // Notify; the lock is held briefly only as the condvar
            // contract requires.
            let _g = self.cv_mu.lock();
            self.cv.notify_one();
        }
    }
}

/// Shards of the parked table, chosen by gid as the registry's tables are, so
/// each worker parks and wakes its own goroutines in a shard of its own.
const PARK_SHARDS: usize = crate::sigquit::ID_TABLES;

/// The parked goroutines whose gid falls in one shard, and the gids of that
/// shard whose `unpark(gid)` arrived *before* the suspending worker inserted
/// them. The worker's Yield→park path checks `early` under the same lock and,
/// if its gid is there, runs the task again at once. Closes the
/// wake-before-park race window.
#[derive(Default)]
struct ParkShard {
    entries: GidMap<SendTask>,
    early: GidSet,
}

/// State shared across every worker thread plus user-facing handles.
struct Shared {
    injector: Arc<Injector<SendTask>>,
    workers: Mutex<Vec<Arc<WorkerSlot>>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    /// The threads of retired workers, which the watchdog joins once they have
    /// finished: a thread's stack is given back only when it is joined.
    leaving: Mutex<Vec<JoinHandle<()>>>,
    parked: Box<[crossbeam_utils::CachePadded<Mutex<ParkShard>>]>,
    /// Live (spawned but not yet finished) goroutine count. The
    /// scheduler refuses new spawns above `max_live`.
    live_goroutines: AtomicUsize,
    /// Goroutines parked on a channel or a lock, which only the program can
    /// wake; the deadlock check reads every shard only once it reaches the
    /// live count.
    parked_on_program: AtomicUsize,
    /// Workers waiting for work in [`work_arrives_soon`].
    spinners: AtomicUsize,
    /// Per worker index, its parked goroutines whose wait a thread other
    /// than that worker can end: the only goroutines another thread can
    /// queue on it while it is idle.
    woken_elsewhere: Box<[crossbeam_utils::CachePadded<AtomicUsize>]>,
    /// Per worker index, the goroutines placed on it. A slot shares its
    /// index's count, so a placement can compare workers without taking the
    /// `workers` lock.
    homed: Box<[Arc<HomedCount>]>,
    /// Per worker index, the open connections placed on it, which `homed`
    /// counts as well.
    connections: Box<[HomedCount]>,
    /// Live goroutines of [`Service::Background`], counted in
    /// `live_goroutines` as well.
    background_goroutines: Arc<AtomicUsize>,
    /// Live goroutines of [`Service::Connections`], counted in
    /// `live_goroutines` as well.
    connection_goroutines: Arc<AtomicUsize>,
    /// Maximum live goroutines this scheduler will admit:
    /// `1_000_000` unless [`MultiScheduler::set_max_goroutines`] lowers it.
    max_live: AtomicUsize,
    stats: AtomicStats,
    park_wait: AtomicParkWaitStats,
    trace: Mutex<Option<Vec<ExecutionTraceEvent>>>,
    /// Whether an execution trace is being captured, read before `trace`'s
    /// lock so a park or unpark with no capture takes no lock for it.
    tracing: AtomicBool,
    /// Threads waiting on `idle_cv`; a worker only signals it when one is.
    idle_waiters: AtomicUsize,
    /// Watchdog passes begun, from one, so a pass stamp is never the zero
    /// that means "not in a system call".
    watchdog_pass: Arc<AtomicU64>,
    /// Set to `true` when [`MultiScheduler::shutdown`] is called.
    /// Workers exit once their local deque is drained.
    stopping: AtomicBool,
    /// Number of running worker threads. Used to coordinate dynamic
    /// resize.
    live_workers: AtomicUsize,
    /// The most workers that may run goroutines at once: the core count, or
    /// what `runtime::set_max_procs` asked for, plus a worker for each
    /// system call that outstayed the watchdog.
    target_workers: AtomicUsize,
    /// The workers the program has called for so far. The pool starts one
    /// and grows by one each time a goroutine is placed while every started
    /// worker already has goroutines of its own, so a program runs as many
    /// threads as it has concurrent goroutines, up to `target_workers`.
    demand: AtomicUsize,
    /// How long, in microseconds, the top worker waits idle with no goroutine
    /// of its own before it retires and gives the demand back. Fixed at
    /// [`IDLE_RETIRE_AFTER`] outside tests.
    idle_retire_micros: AtomicU64,
    /// Serialises resizing, so two growths never start a worker at the same
    /// index.
    resize: Mutex<()>,
    /// `true` once the watchdog thread has been spawned.
    #[cfg_attr(miri, allow(dead_code))]
    watchdog_started: AtomicBool,
    /// Set when the scheduler should request that all goroutines
    /// reach a safepoint (used by the GC).
    request_safepoint: AtomicBool,
    // `last_yield` was a `Mutex<Vec<Instant>>` that every worker
    // re-acquired on every Yield/Done. The per-worker
    // `last_yield_micros: AtomicU64` on each `WorkerSlot` is the
    // replacement: lock-free read in the watchdog, lock-free write
    // in the worker.
    /// Idle signal - workers notify when they reach a quiescent
    /// state (deque empty + no peer work + no parked tasks). The
    /// orchestrator's `wait_until_idle` parks on this Condvar
    /// instead of polling, so an empty `gos` does not consume
    /// CPU on the main thread while the workers are idle.
    idle_mu: Mutex<()>,
    idle_cv: Condvar,
    /// The watchdog's wake state, shared with every worker slot.
    bell: Arc<WatchdogBell>,
}

/// The watchdog's wake state. Worker slots hold it too, so a worker marking a
/// blocking call can wake the watchdog without reaching the scheduler.
#[derive(Default)]
struct WatchdogBell {
    /// Set while the watchdog rests with nothing to watch; whoever gives it
    /// something clears it and signals `cv`.
    idle: AtomicBool,
    mu: Mutex<()>,
    cv: Condvar,
    /// Workers inside a blocking system call.
    in_syscall: AtomicUsize,
    /// Set while the watchdog rests with no bound: no purge is pending, and
    /// a worker that starts running again rings it, since memory that worker
    /// frees waits on the allocator purge only the watchdog applies.
    unbounded: AtomicBool,
}

impl WatchdogBell {
    /// Wakes the watchdog if it rests. The caller has published what it is
    /// to watch first.
    fn ring(&self) {
        std::sync::atomic::fence(Ordering::SeqCst);
        if self.idle.load(Ordering::SeqCst) {
            let _g = self.mu.lock();
            self.idle.store(false, Ordering::SeqCst);
            self.cv.notify_one();
        }
    }

    /// Wakes the watchdog when work was queued while a worker sits in a
    /// blocking call, the case its handoff exists for.
    fn work_queued(&self) {
        std::sync::atomic::fence(Ordering::SeqCst);
        if self.in_syscall.load(Ordering::SeqCst) > 0 {
            self.ring();
        }
    }
}

/// How a parked goroutine waits, kept with its task so the parked table holds
/// no more than a pointer for each and stays in the cache however many wait.
struct Parked {
    reason: ParkReason,
    /// Whether a thread other than `home`'s worker can end the wait.
    woken_elsewhere: bool,
    /// The worker the task last ran on, which a wake puts it back on.
    home: usize,
    since: Instant,
    /// The task's [`Task::live_frames`].
    frames: std::ops::Range<usize>,
}

impl fmt::Debug for Shared {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("Shared")
            .field("injector_len", &self.injector.len())
            .field("live_workers", &self.live_workers.load(Ordering::Relaxed))
            .field(
                "target_workers",
                &self.target_workers.load(Ordering::Relaxed),
            )
            .field("parked", &self.parked_len())
            .field("stats", &self.stats.snapshot())
            .finish_non_exhaustive()
    }
}

/// What a goroutine the runtime runs on the program's behalf is for, which
/// says when process exit may leave it running.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Service {
    /// Work with no end of its own. Exit never waits for it. Only the Linux
    /// server's accept helpers are of this kind.
    #[cfg(target_os = "linux")]
    Background,
    /// Serving accepted connections. Exit leaves it running while one is open;
    /// with none left it runs no code of the program's and ends by itself, so
    /// exit waits for that.
    Connections,
}

/// Multi-threaded work-stealing scheduler.
#[derive(Clone)]
pub struct MultiScheduler {
    inner: Arc<Shared>,
}

impl fmt::Debug for MultiScheduler {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("MultiScheduler")
            .field("shared", &self.inner)
            .finish()
    }
}

impl MultiScheduler {
    /// Returns a scheduler sized for `worker_count` workers, at least 1 and
    /// at most [`Self::worker_count_cap`]. The workers are not spawned until [`Self::run`]
    /// or [`Self::start`] is called.
    #[must_use]
    pub fn new(worker_count: usize) -> Self {
        let n = worker_count.clamp(1, Self::worker_count_cap());
        let shared = Arc::new(Shared {
            injector: Arc::new(Injector::new()),
            workers: Mutex::new(Vec::new()),
            threads: Mutex::new(Vec::new()),
            leaving: Mutex::new(Vec::new()),
            parked: (0..PARK_SHARDS)
                .map(|_| crossbeam_utils::CachePadded::new(Mutex::new(ParkShard::default())))
                .collect(),

            live_goroutines: AtomicUsize::new(0),
            parked_on_program: AtomicUsize::new(0),
            spinners: AtomicUsize::new(0),
            woken_elsewhere: (0..Self::worker_count_cap())
                .map(|_| crossbeam_utils::CachePadded::new(AtomicUsize::new(0)))
                .collect(),
            homed: (0..Self::worker_count_cap())
                .map(|_| Arc::new(HomedCount::default()))
                .collect(),
            connections: (0..Self::worker_count_cap())
                .map(|_| HomedCount::default())
                .collect(),
            background_goroutines: Arc::new(AtomicUsize::new(0)),
            connection_goroutines: Arc::new(AtomicUsize::new(0)),
            max_live: AtomicUsize::new(default_max_live()),
            stats: AtomicStats::default(),
            park_wait: AtomicParkWaitStats::default(),
            trace: Mutex::new(None),
            tracing: AtomicBool::new(false),
            idle_waiters: AtomicUsize::new(0),
            watchdog_pass: Arc::new(AtomicU64::new(1)),
            stopping: AtomicBool::new(false),
            live_workers: AtomicUsize::new(0),
            target_workers: AtomicUsize::new(n),
            demand: AtomicUsize::new(1),
            idle_retire_micros: AtomicU64::new(
                u64::try_from(IDLE_RETIRE_AFTER.as_micros()).unwrap_or(u64::MAX),
            ),
            resize: Mutex::new(()),
            watchdog_started: AtomicBool::new(false),
            request_safepoint: AtomicBool::new(false),
            idle_mu: Mutex::new(()),
            idle_cv: Condvar::new(),
            bell: Arc::new(WatchdogBell::default()),
        });
        Self { inner: shared }
    }

    /// Pushes a task onto the global injector. Workers that have an
    /// empty local deque will pick it up.
    ///
    /// Returns `None` when the live-goroutine cap (set via
    /// `runtime::set_max_procs` or `GOSSAMER_MAX_PROCS`) would be
    /// exceeded - surface the refusal to user code instead of
    /// silently overcommitting kernel resources.
    pub fn try_spawn<T: SchedTask + 'static>(&self, task: T) -> Option<Gid> {
        self.try_spawn_as(task, None)
    }

    /// [`Self::try_spawn`] for a goroutine the runtime runs on the program's
    /// behalf.
    pub(crate) fn try_spawn_service<T: SchedTask + 'static>(
        &self,
        service: Service,
        task: T,
    ) -> Option<Gid> {
        self.try_spawn_as(task, Some(service))
    }

    /// [`Self::try_spawn_service`] on worker `index`, or where a goroutine is
    /// usually placed when no such worker runs.
    pub(crate) fn try_spawn_service_on<T: SchedTask + 'static>(
        &self,
        service: Service,
        index: usize,
        task: T,
    ) -> Option<Gid> {
        let admitted = self.admit(task, Some(service), index)?;
        let gid = admitted.gid;
        if let Err(admitted) = self.place_on(index, admitted) {
            self.place(admitted);
        }
        Some(gid)
    }

    /// The worker to serve a new connection: the calling worker, unless
    /// another has clearly fewer connections. A thread that is no worker goes
    /// through the workers in turn instead.
    ///
    /// Only connections are compared. A request whose handler waits holds a
    /// goroutine beside its connection, so counting those too would make the
    /// worker that has yet to start on its requests look the least loaded.
    ///
    /// One other worker is compared, chosen by `turn`, so calls that count it
    /// up keep the counts close without a lock or a read of every worker's.
    /// `None` while the pool can still grow, which the usual placement of a
    /// goroutine sees to.
    pub(crate) fn worker_for_connection(&self, turn: u32) -> Option<usize> {
        let live = self.inner.live_workers.load(Ordering::Relaxed);
        let settled = self.inner.demand.load(Ordering::Relaxed)
            >= self.inner.target_workers.load(Ordering::Relaxed);
        if live == 0 || !settled {
            return None;
        }
        let load = |index: usize| {
            let connections = self.inner.connections.get(index)?;
            Some(connections.load(Ordering::Relaxed))
        };
        let own = current_worker_index().filter(|index| *index < live);
        let first = own.unwrap_or(turn as usize % live);
        let first_load = load(first)?;
        let peer = spread(turn, live);
        let fewer = load(peer).is_some_and(|peer_load| {
            // Leaving the calling worker costs a wake of another one.
            let slack = own.map_or(0, |_| peer_load / 32 + 1);
            first_load > peer_load + slack
        });
        Some(if fewer { peer } else { first })
    }

    /// Counts a connection with no goroutine of its own as placed on worker
    /// `index`, or no longer placed there.
    pub(crate) fn count_placed(&self, index: usize, placed: bool) {
        let homed = self.inner.homed.get(index).map(|count| &**count);
        for count in homed.into_iter().chain(self.inner.connections.get(index)) {
            if placed {
                count.fetch_add(1, Ordering::Relaxed);
            } else {
                count.fetch_sub(1, Ordering::Relaxed);
            }
        }
    }

    /// The number of workers running.
    #[cfg(target_os = "linux")]
    pub(crate) fn live_worker_count(&self) -> usize {
        self.inner.live_workers.load(Ordering::Relaxed)
    }

    /// Whether worker `index` is parked.
    #[cfg(target_os = "linux")]
    pub(crate) fn worker_parked(&self, index: usize) -> bool {
        self.inner
            .workers
            .lock()
            .get(index)
            .is_some_and(|slot| slot.parked.load(Ordering::Acquire))
    }

    fn try_spawn_as<T: SchedTask + 'static>(
        &self,
        task: T,
        service: Option<Service>,
    ) -> Option<Gid> {
        // Without a running worker the goroutine waits in the global queue.
        let index = self.least_loaded().unwrap_or(0);
        let admitted = self.admit(task, service, index)?;
        let gid = admitted.gid;
        if let Err(admitted) = self.place_on(index, admitted) {
            self.place(admitted);
        }
        Some(gid)
    }

    /// The live worker with the fewest goroutines, after starting another when
    /// every one has some.
    ///
    /// A goroutine never leaves the worker it first runs on, so where it
    /// starts is the only balancing it gets: it goes to the live worker with
    /// the fewest goroutines of its own. Left to the shared injector, a busy
    /// worker that polls it between steps would take every new goroutine
    /// before an idle one woke to.
    fn least_loaded(&self) -> Option<usize> {
        let fewest = || {
            self.inner
                .workers
                .lock()
                .iter()
                .filter(|slot| !slot.retired.load(Ordering::Acquire))
                .map(|slot| (slot.homed.load(Ordering::Relaxed), slot.index))
                .min()
        };
        // A pool not started yet has no worker to be occupied; it starts its
        // first one at `start`.
        let (load, index) = fewest()?;
        if load == 0 {
            return Some(index);
        }
        self.grow_pool();
        fewest().map(|(_, index)| index)
    }

    /// Counts and registers a new goroutine that will start on worker `index`,
    /// answering it ready to be placed, or `None` past the live-goroutine cap.
    fn admit<T: SchedTask + 'static>(
        &self,
        task: T,
        service: Option<Service>,
        index: usize,
    ) -> Option<GidStamped<T>> {
        let max = self.inner.max_live.load(Ordering::Relaxed);
        let prev = {
            let _change = crate::sched_global::begin_scheduler_change();
            self.inner.live_goroutines.fetch_add(1, Ordering::AcqRel)
        };
        if prev >= max {
            let _change = crate::sched_global::begin_scheduler_change();
            self.inner.live_goroutines.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        // The registry of live goroutines hands out the id, so no two that
        // run at once share one. An id in the worker's own table also keeps
        // its parks and wakes off the lines other workers write.
        let gid = Gid(crate::sigquit::register_near(
            index,
            std::any::type_name::<T>(),
        ));
        self.trace_event("spawn", gid, None);
        let service = service.map(|service| {
            let count = match service {
                #[cfg(target_os = "linux")]
                Service::Background => &self.inner.background_goroutines,
                Service::Connections => &self.inner.connection_goroutines,
            };
            count.fetch_add(1, Ordering::AcqRel);
            Arc::clone(count)
        });
        self.inner
            .stats
            .shard()
            .spawned
            .fetch_add(1, Ordering::Relaxed);
        // Wrap the task with a `GidStamped` adapter so the worker
        // publishes the goroutine's `gid` into the race-detector
        // thread-local before each `step` and clears it after. This
        // is a no-op when the race detector is disabled (the only
        // cost is one TLS write per step).
        Some(GidStamped::new(gid, service, task))
    }

    /// Queues `admitted` on worker `index`, or answers it back when that
    /// worker is not running.
    fn place_on<T: SchedTask + 'static>(
        &self,
        index: usize,
        mut admitted: GidStamped<T>,
    ) -> Result<(), GidStamped<T>> {
        let workers = self.inner.workers.lock();
        let Some(slot) = workers
            .get(index)
            .filter(|slot| !slot.retired.load(Ordering::Acquire))
            .cloned()
        else {
            return Err(admitted);
        };
        slot.homed.fetch_add(1, Ordering::Relaxed);
        admitted.homed = Some(Arc::clone(&slot.homed));
        // Pushed under the `workers` lock after observing the slot live, as
        // the retired-inbox handoff in `unpark` requires.
        slot.inbox.push(Box::new(admitted));
        drop(workers);
        slot.wake();
        self.inner.bell.work_queued();
        Ok(())
    }

    /// Queues `admitted` on the live worker with the fewest goroutines, or in
    /// the global queue when none runs.
    fn place<T: SchedTask + 'static>(&self, mut admitted: GidStamped<T>) {
        admitted.release_placement();
        let workers = self.inner.workers.lock();
        let target = workers
            .iter()
            .filter(|slot| !slot.retired.load(Ordering::Acquire))
            .min_by_key(|slot| slot.homed.load(Ordering::Relaxed))
            .cloned();
        if let Some(slot) = target {
            slot.homed.fetch_add(1, Ordering::Relaxed);
            admitted.homed = Some(Arc::clone(&slot.homed));
            // Pushed under the `workers` lock after observing the slot live,
            // as the retired-inbox handoff in `unpark` requires.
            slot.inbox.push(Box::new(admitted));
            drop(workers);
            slot.wake();
        } else {
            drop(workers);
            self.inner.injector.push(Box::new(admitted));
            self.wake_any();
        }
        self.inner.bell.work_queued();
    }

    /// Backwards-compatible wrapper: refusal panics. Callers that
    /// need graceful refusal should use `try_spawn`.
    pub fn spawn<T: SchedTask + 'static>(&self, task: T) -> Gid {
        self.try_spawn(task)
            .expect("MultiScheduler::spawn refused: live-goroutine cap reached")
    }

    /// Sets the maximum live-goroutine count. Returns the previous
    /// value. A value of zero disables the cap (interpreted as
    /// `usize::MAX`).
    #[must_use]
    pub fn set_max_goroutines(&self, n: usize) -> usize {
        let new = if n == 0 { usize::MAX } else { n };
        self.inner.max_live.swap(new, Ordering::AcqRel)
    }

    /// Current live-goroutine count.
    #[must_use]
    pub fn live_goroutines(&self) -> usize {
        self.inner.live_goroutines.load(Ordering::Relaxed)
    }

    /// Bounds the worker pool at `n`. Workers start as goroutines call for
    /// them, up to the bound; surplus workers retire after finishing their
    /// current task. A value of `0` is clamped to one.
    /// Values larger than the worker-count cap (see
    /// [`Self::worker_count_cap`]) are clamped down so a runaway
    /// caller cannot exhaust kernel-thread budget by asking for tens
    /// of thousands of OS threads.
    pub fn set_worker_count(&self, n: usize) {
        let cap = Self::worker_count_cap();
        let target = n.clamp(1, cap);
        self.inner.target_workers.store(target, Ordering::Relaxed);
        self.reconcile_pool();
    }

    /// Hard upper bound on the worker pool. The default is
    /// `min(num_cpus * 4, 256)`; the `GOSSAMER_MAX_WORKERS`
    /// environment variable overrides it (clamped to `[1, 4096]`).
    /// Exposed so tests and tooling can read the bound the same way
    /// `set_worker_count` enforces it.
    #[must_use]
    pub fn worker_count_cap() -> usize {
        if let Ok(v) = std::env::var("GOSSAMER_MAX_WORKERS") {
            if let Ok(n) = v.parse::<usize>() {
                return n.clamp(1, 4096);
            }
        }
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        cores.saturating_mul(4).clamp(1, 256)
    }

    /// Returns the configured target worker count.
    #[must_use]
    pub fn worker_count(&self) -> usize {
        self.inner.target_workers.load(Ordering::Relaxed)
    }

    /// Whether a goroutine other than the caller's could run now: one queued
    /// on the caller's worker, or one in the global queue. A goroutine about
    /// to wait parks at once then, so its worker runs that one, instead of
    /// spinning first.
    // Not inlined: a goroutine may have changed threads since its last call, and each
    // call must read the thread-locals of the thread it runs on.
    #[inline(never)]
    #[must_use]
    pub fn others_runnable(&self) -> bool {
        !self.inner.injector.is_empty()
            || (ON_WORKER.with(std::cell::Cell::get)
                && CURRENT_SLOT.with(|current| {
                    current
                        .borrow()
                        .as_ref()
                        .is_some_and(|slot| !slot.inbox.is_empty() || !slot.stealer.is_empty())
                }))
    }

    /// Snapshot of scheduler statistics.
    #[must_use]
    pub fn stats(&self) -> MultiStats {
        self.inner.stats.snapshot()
    }

    /// Drives the scheduler until every spawned task (and every task
    /// any of those spawn) has finished. Returns the final statistics.
    /// Callers may push additional work before the final completion.
    #[must_use]
    pub fn run(&self) -> MultiStats {
        self.inner.stopping.store(false, Ordering::Release);
        crate::stack_guard::install_stack_guard();
        crate::preempt::init();
        crate::sigquit::install_handler();
        self.start_watchdog();
        self.reconcile_pool();
        self.wait_until_idle();
        self.shutdown();
        self.inner.stats.snapshot()
    }

    /// Starts the worker pool without blocking. Tasks pushed via
    /// [`Self::spawn`] run in the background; call [`Self::shutdown`]
    /// to drain workers when done.
    pub fn start(&self) {
        self.inner.stopping.store(false, Ordering::Release);
        crate::stack_guard::install_stack_guard();
        crate::preempt::init();
        crate::sigquit::install_handler();
        self.start_watchdog();
        self.reconcile_pool();
    }

    fn start_watchdog(&self) {
        #[cfg(miri)]
        {
            // Miri has no OS-signal model and no benefit from a background
            // wall-clock watchdog; safepoint behaviour stays testable through
            // explicit cooperative yield requests.
            return;
        }
        #[cfg(not(miri))]
        {
            if self.inner.watchdog_started.swap(true, Ordering::AcqRel) {
                return;
            }
            let inner = Arc::clone(&self.inner);
            let thread = thread::Builder::new()
                .name("gos-preempt-watchdog".to_string())
                .spawn(move || watchdog_loop(inner))
                .expect("spawn watchdog");
            self.inner.threads.lock().push(thread);
        }
    }

    /// Signals every worker to exit once their deques drain. Native program
    /// teardown subsequently joins idle workers before releasing storage.
    pub fn shutdown(&self) {
        self.inner.stopping.store(true, Ordering::SeqCst);
        let workers = self.inner.workers.lock().clone();
        for slot in &workers {
            slot.retired.store(true, Ordering::SeqCst);
            slot.wake();
        }
        self.inner.resume_watchdog();
        self.inner.end_watchdog_pause();
    }

    /// Joins idle native-program workers so their thread-local owners finish
    /// before process storage is released. Never joins from a worker itself.
    pub(crate) fn shutdown_and_join_idle(&self) -> bool {
        if current_worker_index().is_some() || self.live_goroutines() != 0 {
            return false;
        }
        self.shutdown();
        loop {
            // A retiring worker moves its thread from the first list to the
            // second, so reading them in this order misses none.
            let mut threads = std::mem::take(&mut *self.inner.threads.lock());
            threads.append(&mut self.inner.leaving.lock());
            if threads.is_empty() {
                break;
            }
            for thread in threads {
                let _ = thread.join();
            }
        }
        self.inner.workers.lock().clear();
        for shard in &self.inner.parked {
            let mut shard = shard.lock();
            shard.entries.clear();
            self.inner.parked_on_program.store(0, Ordering::Release);
            for count in &self.inner.woken_elsewhere {
                count.store(0, Ordering::Release);
            }
            shard.entries.shrink_to_fit();
            shard.early.clear();
            shard.early.shrink_to_fit();
        }
        self.inner.watchdog_started.store(false, Ordering::Release);
        true
    }

    /// Parks the goroutine identified by `gid`. The supplied `task`
    /// is held until [`Self::unpark`] resurrects it. The `home` hint
    /// indicates which worker should pick the task back up; values
    /// outside the worker count fall through to the injector.
    pub fn park(&self, gid: Gid, reason: ParkReason, home: usize, mut task: SendTask) {
        let mut shard = self.inner.park_shard(gid).lock();
        // The caller names no wake source, so any thread may end the wait.
        self.inner.note_parked(reason, home, true);
        task.parked = Parked {
            reason,
            woken_elsewhere: true,
            home,
            since: crate::platform::coarse_now(),
            frames: task.live_frames(),
        };
        shard.entries.insert(gid, task);
        drop(shard);
        self.inner
            .stats
            .shard()
            .parks
            .fetch_add(1, Ordering::Relaxed);
        self.trace_event("park", gid, Some(reason));
    }

    /// Asks the processor for what [`Self::unpark`] reads of each of these
    /// goroutines' tasks.
    pub(crate) fn fetch_parked(&self, gids: &[u32]) {
        for &gid in gids {
            let gid = Gid(gid);
            let shard = self.inner.park_shard(gid).lock();
            if let Some(task) = shard.entries.get(&gid) {
                let parked = std::ptr::from_ref(&task.parked).addr();
                crate::platform::prefetch(parked..parked + size_of::<Parked>());
            }
        }
    }

    /// Wakes every parked task whose [`Task::waiting_under`] cohort `woken`
    /// answers true for.
    pub fn unpark_parked_where(&self, woken: fn(i64) -> bool) {
        let mut found = Vec::new();
        for shard in &self.inner.parked {
            let shard = shard.lock();
            found.extend(
                shard
                    .entries
                    .iter()
                    .filter(|(_, task)| woken(task.waiting_under()))
                    .map(|(gid, _)| *gid),
            );
        }
        for gid in found {
            self.unpark(gid);
        }
    }

    #[allow(
        clippy::must_use_candidate,
        reason = "called for its side effect; the bool (found-parked vs pre-unpark) is informational and most call sites are fire-and-forget"
    )]
    /// Resurrects a previously parked goroutine. Returns `true` when a
    /// parked entry was found and re-enqueued.
    ///
    /// If the gid is not yet in `parked` - because the goroutine has
    /// armed its wakeup source but hasn't suspended yet - the gid is
    /// recorded in `pre_unpark`. The worker that's about to park the
    /// task checks this set and, if the gid is present, re-ejects
    /// the task to the injector instead of leaving it parked.
    pub fn unpark(&self, gid: Gid) -> bool {
        // Hold the `parked` guard across the `pre_unpark.insert()`
        // below so the worker's symmetric "insert into parked, then
        // check pre_unpark" sequence (in `worker_loop`) cannot
        // complete between our miss and our pre_unpark write. If we
        // released `parked` first, a worker could insert + check +
        // proceed before our pre_unpark.insert landed - leaving the
        // gid parked indefinitely. (Windows surfaces the race more
        // often because of the coarser timer-wake granularity that
        // widens the netpoller's deliver→worker park interleaving.)
        let mut shard = self.inner.park_shard(gid).lock();
        let Some(reason) = shard.entries.get(&gid).map(|task| task.parked.reason) else {
            // An early wake may be the one a deadlock check is waiting to
            // see, so it counts as a change under way while it lands.
            let _change = crate::sched_global::begin_scheduler_change();
            shard.early.insert(gid);
            return false;
        };
        // The wake of a goroutine parked on a channel or a lock is under way
        // from before its entry goes until it is queued to run, so a deadlock
        // check that counted the entry as parked cannot also miss the wake.
        // One parked on anything else never let such a check pass, before
        // the wake or after, so its wake changes nothing the check reads.
        let _change = matches!(reason, ParkReason::Chan | ParkReason::Sync)
            .then(crate::sched_global::begin_scheduler_change);
        let Some(task) = shard.entries.remove(&gid) else {
            return false;
        };
        self.inner.note_unparked(reason);
        drop(shard);
        let Parked {
            woken_elsewhere,
            home,
            since,
            ..
        } = task.parked;
        self.inner.park_wait.add(reason, waited_since(since));
        self.trace_event("unpark", gid, None);
        // Woken on the thread of the worker it is pinned to (a readiness its
        // own poller read, a send from a goroutine beside it), the goroutine
        // joins that worker's queue directly: the worker is running, so it
        // needs no wake, and no other thread touches the list.
        let scheduler = Arc::as_ptr(&self.inner);
        let task = match offer_to_this_thread(scheduler, home, task) {
            Ok(()) => {
                self.inner.note_queued(home, woken_elsewhere);
                self.inner
                    .stats
                    .shard()
                    .unparks
                    .fetch_add(1, Ordering::Relaxed);
                return true;
            }
            Err(task) => task,
        };
        // INVARIANT (retired-inbox handoff): an inbox push for a
        // worker slot is legal only while holding the `workers`
        // lock AND having observed `slot.retired == false` under
        // that lock. A retiring worker drains its inbox to the
        // global injector under the same lock after `retired` was
        // set, so every push either happens before the drain (and
        // is moved by it) or observes `retired == true` and routes
        // to the injector directly. Violating this strands the
        // task in a dead slot's inbox - a permanently lost wake.
        let workers = self.inner.workers.lock();
        match workers.get(home) {
            Some(slot) if !slot.retired.load(Ordering::Acquire) => {
                // Pin the resumed goroutine to the home worker -
                // stackful coroutines are not safe to migrate across
                // OS threads while suspended. Push onto the worker's
                // private inbox; the worker drains it before its main
                // deque on the next iteration.
                slot.inbox.push(task);
                self.inner.note_queued(home, woken_elsewhere);
                let slot = Arc::clone(slot);
                drop(workers);
                slot.wake();
            }
            _ => {
                // Home worker retired or gone (pool shrink, slot
                // replacement, shutdown). Hand the task to the
                // global injector so any live worker picks it up.
                drop(workers);
                self.inner.injector.push(task);
                self.inner.note_queued(home, woken_elsewhere);
                self.wake_any();
            }
        }
        self.inner.bell.work_queued();
        self.inner
            .stats
            .shard()
            .unparks
            .fetch_add(1, Ordering::Relaxed);
        true
    }

    /// When every live goroutine is parked waiting on a channel or a
    /// synchronisation object, with no wake already on its way to any of
    /// them, answers how many of them wait on a channel; `None` otherwise.
    #[must_use]
    pub fn blocked_on_program(&self) -> Option<usize> {
        if !self.all_parked_on_program() {
            return None;
        }
        let mut parked = 0usize;
        let mut on_channels = 0usize;
        for shard in &self.inner.parked {
            let shard = shard.lock();
            if !shard.early.is_empty() {
                return None;
            }
            for task in shard.entries.values() {
                match task.parked.reason {
                    ParkReason::Chan => on_channels += 1,
                    ParkReason::Sync => {}
                    ParkReason::Other | ParkReason::Io | ParkReason::Timer => return None,
                }
                parked += 1;
            }
        }
        (parked == self.live_goroutines()).then_some(on_channels)
    }

    /// Whether every live goroutine is parked on a channel or a lock, read
    /// from counters alone: a goroutine not parked that way can still move
    /// the program.
    #[must_use]
    pub fn all_parked_on_program(&self) -> bool {
        self.inner.parked_on_program.load(Ordering::Acquire) >= self.live_goroutines()
    }

    /// Returns the number of currently parked goroutines. Exposed for
    /// tests and introspection.
    #[must_use]
    pub fn parked_count(&self) -> usize {
        self.inner.parked_len()
    }

    /// Returns a snapshot of currently parked goroutines grouped by reason.
    #[must_use]
    pub fn parked_reason_counts(&self) -> ParkedReasonCounts {
        let mut counts = ParkedReasonCounts::default();
        for shard in &self.inner.parked {
            for task in shard.lock().entries.values() {
                match task.parked.reason {
                    ParkReason::Other => counts.other += 1,
                    ParkReason::Chan => counts.chan += 1,
                    ParkReason::Sync => counts.sync += 1,
                    ParkReason::Io => counts.io += 1,
                    ParkReason::Timer => counts.timer += 1,
                }
            }
        }
        counts
    }

    /// Returns accumulated goroutine park time by wait category.
    #[must_use]
    pub fn park_wait_stats(&self) -> ParkWaitStats {
        self.inner.park_wait.snapshot()
    }

    /// Starts a fresh scheduler execution trace. Starting a new capture drops
    /// any prior unfinished capture.
    pub fn start_execution_trace(&self) {
        *self.inner.trace.lock() = Some(Vec::new());
        self.inner.tracing.store(true, Ordering::Release);
    }

    /// Stops capture and returns scheduler spawn, park, and unpark events.
    #[must_use]
    pub fn finish_execution_trace(&self) -> Vec<ExecutionTraceEvent> {
        self.inner.tracing.store(false, Ordering::Release);
        self.inner.trace.lock().take().unwrap_or_default()
    }

    fn trace_event(&self, name: &'static str, gid: Gid, reason: Option<ParkReason>) {
        self.inner.trace_event(name, gid, reason);
    }

    /// Asks every running goroutine to reach a safepoint at its next
    /// poll. Used by the GC before the concurrent mark phase.
    pub fn request_safepoint(&self) {
        self.inner.request_safepoint.store(true, Ordering::Release);
        crate::preempt::request_yield_all();
        self.inner.bell.ring();
    }

    /// Clears the safepoint request once the caller is done.
    pub fn clear_safepoint(&self) {
        self.inner.request_safepoint.store(false, Ordering::Release);
    }

    /// Spawns or retires workers to match the current target.
    pub(crate) fn reconcile_workers(&self) {
        self.reconcile_pool();
    }

    /// Gives back the worker the watchdog started for a system call that has
    /// now returned; the surplus worker retires on its next park.
    pub(crate) fn end_syscall_handoff(&self) {
        for count in [&self.inner.target_workers, &self.inner.demand] {
            let _ = count.fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                Some(n.saturating_sub(1).max(1))
            });
        }
        self.reconcile_pool();
    }

    /// Calls for one more worker, when the pool is under its bound, and
    /// starts it.
    fn grow_pool(&self) {
        let target = self.inner.target_workers.load(Ordering::Acquire);
        let grew = self
            .inner
            .demand
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < target).then_some(n + 1)
            })
            .is_ok();
        if grew {
            self.reconcile_pool();
        }
    }

    fn reconcile_pool(&self) {
        let _resize = self.inner.resize.lock();
        let target = self
            .inner
            .target_workers
            .load(Ordering::Acquire)
            .min(self.inner.demand.load(Ordering::Acquire));
        // Slots are retired from the end of the table and filled in order, so
        // the ones in use come first. `live_workers` also counts workers that
        // are still leaving, and its value may be the index of a worker in use.
        let current = self
            .inner
            .workers
            .lock()
            .iter()
            .filter(|slot| !slot.retired.load(Ordering::SeqCst))
            .count();
        if current >= target {
            // Mark surplus slots retired; they exit on next park.
            let workers = self.inner.workers.lock();
            for slot in workers.iter().skip(target) {
                slot.retired.store(true, Ordering::SeqCst);
                slot.wake();
            }
            return;
        }
        for index in current..target {
            self.spawn_worker(index);
        }
    }

    fn spawn_worker(&self, index: usize) {
        let deque: Deque<SendTask> = Deque::new_fifo();
        let stealer = deque.stealer();
        let slot = Arc::new(WorkerSlot {
            index,
            stealer,
            inbox: Injector::new(),
            parked: AtomicBool::new(false),
            spinning: AtomicBool::new(false),
            polling: AtomicBool::new(false),
            hosting: AtomicBool::new(false),
            waits: WaitClock::default(),
            backlog: AtomicUsize::new(0),
            chosen: AtomicU64::new(0),
            homed: self.inner.homed.get(index).cloned().unwrap_or_default(),
            cv: Condvar::new(),
            cv_mu: Mutex::new(()),
            retired: AtomicBool::new(false),
            last_yield_micros: AtomicU64::new(now_micros_since_start()),
            syscall_pass: AtomicU64::new(0),
            watchdog_pass: Arc::clone(&self.inner.watchdog_pass),
            bell: Arc::clone(&self.inner.bell),
            injector: Arc::clone(&self.inner.injector),
            handed_off: AtomicBool::new(false),
        });
        {
            let mut workers = self.inner.workers.lock();
            // Slot vector grows monotonically; we may overwrite a
            // retired slot if `index < workers.len()`.
            if index < workers.len() {
                workers[index] = Arc::clone(&slot);
            } else {
                while workers.len() < index {
                    // Pad: if for some reason we're spawning out of
                    // order, fill with retired placeholders.
                    let placeholder = Arc::new(WorkerSlot {
                        index: workers.len(),
                        stealer: Deque::<SendTask>::new_fifo().stealer(),
                        inbox: Injector::new(),
                        parked: AtomicBool::new(false),
                        spinning: AtomicBool::new(false),
                        polling: AtomicBool::new(false),
                        hosting: AtomicBool::new(false),
                        waits: WaitClock::default(),
                        backlog: AtomicUsize::new(0),
                        chosen: AtomicU64::new(0),
                        homed: Arc::new(HomedCount::default()),
                        cv: Condvar::new(),
                        cv_mu: Mutex::new(()),
                        retired: AtomicBool::new(true),
                        last_yield_micros: AtomicU64::new(now_micros_since_start()),
                        syscall_pass: AtomicU64::new(0),
                        watchdog_pass: Arc::clone(&self.inner.watchdog_pass),
                        bell: Arc::clone(&self.inner.bell),
                        injector: Arc::clone(&self.inner.injector),
                        handed_off: AtomicBool::new(false),
                    });
                    workers.push(placeholder);
                }
                workers.push(Arc::clone(&slot));
            }
        }
        self.inner.live_workers.fetch_add(1, Ordering::AcqRel);
        let inner = Arc::clone(&self.inner);
        let thread = thread::Builder::new()
            .name(format!("gos-sched-{index}"))
            .spawn(move || {
                worker_loop(index, deque, slot, inner);
                crate::c_abi::rc::finish_worker_cycles();
            })
            .expect("scheduler worker thread spawn failed");
        let mut threads = self.inner.threads.lock();
        join_finished(&mut threads);
        threads.push(thread);
    }

    fn wake_any(&self) {
        // The work this wakes for is queued before the flags are read, and a
        // parking worker publishes its flag before it looks for work.
        std::sync::atomic::fence(Ordering::SeqCst);
        let workers = self.inner.workers.lock();
        for slot in workers.iter() {
            if slot.parked.load(Ordering::Acquire) {
                slot.wake();
                return;
            }
        }
    }

    /// Blocks until every spawned task has finished other than the service
    /// goroutines that exit leaves running, or `timeout` passes. Returns whether the
    /// pool quiesced. The bound is a liveness guarantee for process
    /// exit: a goroutine blocked forever (say, on a channel nobody
    /// sends to) must not wedge the process. Waits on `idle_cv` - the
    /// workers notify it on every transition that could make the pool
    /// idle, and the 200 ms re-check cap covers the same missed-wake
    /// races `wait_until_idle` documents.
    #[must_use]
    pub fn wait_quiescent(&self, timeout: Duration) -> bool {
        self.wait_quiescent_with(timeout, crate::sched_global::connections_open)
    }

    /// [`Self::wait_quiescent`], told whether a connection is open.
    fn wait_quiescent_with(&self, timeout: Duration, connections_open: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        let mut g = self.inner.idle_mu.lock();
        let _waiting = IdleWaiter::enter(&self.inner);
        loop {
            // Service first: it is released before the goroutine leaves
            // `live`, so a stale read can only undercount what may be ignored.
            let mut service = self.inner.background_goroutines.load(Ordering::Acquire);
            if connections_open() {
                service += self.inner.connection_goroutines.load(Ordering::Acquire);
            }
            let stats = self.inner.stats.snapshot();
            if self.live_goroutines() == service && stats.spawned == stats.finished + service as u64
            {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let wait = (deadline - now).min(Duration::from_millis(200));
            self.inner.idle_cv.wait_for(&mut g, wait);
        }
    }

    fn wait_until_idle(&self) {
        let mut g = self.inner.idle_mu.lock();
        let _waiting = IdleWaiter::enter(&self.inner);
        loop {
            if self.is_idle_snapshot() {
                return;
            }
            // Bounded wait so a missed wake-up never strands the
            // orchestrator. The bound is loose (200 ms) because
            // workers actively notify on every transition that
            // could make us idle - the timeout is only a safety
            // net for races during scheduler resize / shutdown.
            self.inner
                .idle_cv
                .wait_for(&mut g, Duration::from_millis(200));
        }
    }

    fn is_idle_snapshot(&self) -> bool {
        let injector_empty = self.inner.injector.is_empty();
        let parked_empty = self.inner.parked_len() == 0;
        let workers = self.inner.workers.lock();
        let all_parked = !workers.is_empty()
            && workers
                .iter()
                .all(|s| s.parked.load(Ordering::Acquire) || s.retired.load(Ordering::Acquire));
        // A worker publishes `parked` before it looks in its inbox, so a task
        // pushed there just before the park is still queued work.
        let no_local_work = workers.iter().all(|s| {
            s.stealer.is_empty() && s.inbox.is_empty() && !s.hosting.load(Ordering::SeqCst)
        });
        drop(workers);
        injector_empty && parked_empty && all_parked && no_local_work
    }
}

/// Marks the thread as no longer a worker on every way out of the worker
/// loop, return or unwind.
struct WorkerExitGuard;

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        ON_WORKER.with(|on| on.set(false));
        let _ = HOST.try_with(|host| host.borrow_mut().take());
        let _ = LOCAL_WOKEN.try_with(|local| local.borrow_mut().index = None);
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "scheduler worker loop is intentionally linear"
)]
fn worker_loop(index: usize, deque: Deque<SendTask>, slot: Arc<WorkerSlot>, shared: Arc<Shared>) {
    crate::stack_guard::install_stack_guard();
    // Round-robin steal cursor - biases away from always poking the
    // same peer first, which would imbalance work.
    let mut steal_cursor = index.wrapping_add(1);
    CURRENT_SLOT.with(|current| *current.borrow_mut() = Some(Arc::clone(&slot)));
    LOCAL_WOKEN.with_borrow_mut(|local| {
        local.index = Some(index);
        local.scheduler = Arc::as_ptr(&shared);
    });
    let deque = std::rc::Rc::new(deque);
    HOST.with_borrow_mut(|host| {
        *host = Some(Host {
            slot: Arc::clone(&slot),
            shared: Arc::clone(&shared),
            deque: std::rc::Rc::clone(&deque),
        });
    });
    let _exit_guard = WorkerExitGuard;
    ON_WORKER.with(|on| on.set(true));
    slot.last_yield_micros
        .store(now_micros_since_start(), Ordering::Release);
    // Where the platform has one, this thread's slice timer asks its
    // goroutines to yield; elsewhere the watchdog times them. It runs on the
    // thread's CPU clock, so it needs no attention when the worker parks.
    #[cfg(all(target_os = "linux", not(miri)))]
    let _slice_timer = crate::preempt::SliceTimer::for_this_thread();
    // A worker that always has a goroutine to run never parks in its poller,
    // so it reads readiness on a fixed cadence of steps instead.
    let mut steps_since_poll = 0u32;
    let mut polled: Vec<u32> = Vec::new();
    // When this worker last found nothing to run, while it has stayed idle.
    // A new worker starts idle, so its first goroutine starts the timing.
    let mut idle_since: Option<Instant> = Some(Instant::now());
    loop {
        if slot.retired.load(Ordering::Acquire) {
            // Hand off every task still queued for this worker
            // before the thread exits - anything left behind would
            // never run again (a permanently lost wake). The inbox
            // drain holds the `workers` lock to pair with the
            // retired-inbox handoff invariant in
            // [`MultiScheduler::unpark`]: pushes happen under that
            // lock only after observing `retired == false`, so this
            // drain (which runs after `retired` was set, under the
            // same lock) sees every push that did not already
            // divert to the injector. The local deque only ever
            // receives pushes from this thread, so draining it here
            // is race-free by construction.
            // A retiring worker takes no more wakes of its own; those already
            // taken leave with the rest of its queue.
            LOCAL_WOKEN.with_borrow_mut(|local| local.index = None);
            queue_local_woken(&deque);
            let mut handed_off = false;
            {
                let _workers = shared.workers.lock();
                loop {
                    match slot.inbox.steal() {
                        Steal::Success(task) => {
                            shared.injector.push(task);
                            handed_off = true;
                        }
                        Steal::Empty => break,
                        Steal::Retry => {}
                    }
                }
            }
            while let Some(task) = deque.pop() {
                shared.injector.push(task);
                handed_off = true;
            }
            if handed_off {
                std::sync::atomic::fence(Ordering::SeqCst);
                let workers = shared.workers.lock();
                for peer in workers.iter() {
                    if peer.parked.load(Ordering::Acquire) {
                        peer.wake();
                        break;
                    }
                }
            }
            shared.live_workers.fetch_sub(1, Ordering::AcqRel);
            // The worker below is the top one now, and may have parked with
            // no retirement bound while this one was above it. The fence
            // pairs with the one a parking worker takes after publishing
            // `parked`: either it reads the new count, or this reads `parked`.
            std::sync::atomic::fence(Ordering::SeqCst);
            shared.wake_top_worker();
            shared.notify_idle();
            shared.leave_to_watchdog();
            // A poller this worker leaves behind may hold waiters only the
            // watchdog drives now, and the watchdog joins this thread.
            shared.bell.ring();
            return;
        }
        queue_local_woken(&deque);
        let task = next_task(index, &deque, &slot, &shared, &mut steal_cursor);
        let Some(mut task) = task else {
            if shared.stopping.load(Ordering::Acquire) {
                shared.live_workers.fetch_sub(1, Ordering::AcqRel);
                // The exiting worker may have been the last one
                // holding wait_until_idle awake. Notify in case
                // shutdown is in progress.
                shared.notify_idle();
                return;
            }
            // Work tends to follow work: a worker that just ran a goroutine
            // waits briefly for the next one, but one already idle parks.
            let just_ran = idle_since.is_none();
            let since = *idle_since.get_or_insert_with(Instant::now);
            if retire_when_idle(&slot, &deque, &shared, since) {
                continue;
            }
            if just_ran && work_arrives_soon(&slot, &deque, &shared) {
                continue;
            }
            // About to park: tell wait_until_idle to re-snapshot.
            // The Condvar is signalled inside park_worker after the
            // parked flag is set so the snapshot sees a consistent
            // view.
            let park = park_worker(&slot, &shared, retire_wait(&slot, &shared, since));
            // The watchdog measures a goroutine's run from here, not from
            // the step this worker took before it went idle.
            let resumed = match park {
                Park::Waited(ended) => micros_since_start(ended),
                Park::Skipped => now_micros_since_start(),
            };
            slot.last_yield_micros.store(resumed, Ordering::Release);
            continue;
        };
        if idle_since.take().is_some() {
            // A park that timed out for a collect or a retirement check finds
            // nothing to run, so only a worker that has a goroutine again
            // gives the watchdog a run to time.
            shared.note_running_again();
        }
        let step = task.step();
        shared.stats.shard().steps.fetch_add(1, Ordering::Relaxed);
        steps_since_poll += 1 + SERVED.take();
        if steps_since_poll >= POLL_EVERY_STEPS {
            steps_since_poll = 0;
            if let Some(poller) = crate::netpoll::worker_poller(index) {
                poller.turn(Instant::now(), Some(Duration::ZERO), &mut polled);
                let ready = polled.len() + poller.desk().waiting();
                CROWDING.with_borrow_mut(|crowding| crowding.note_poll(ready, &slot, &shared));
                poller.deliver(&mut polled);
            }
        }
        match step {
            Step::Yield => {
                shared.stats.shard().yields.fetch_add(1, Ordering::Relaxed);
                let now = crate::platform::coarse_now();
                slot.last_yield_micros
                    .store(micros_since_start(now), Ordering::Release);
                // The goroutine may have requested a park via
                // `sched_global::park`. The park helper writes
                // `(gid, reason)` into a thread-local slot before
                // suspending; we honour it here so the suspended
                // goroutine sits in the parked map until its
                // wakeup source unparks it, instead of busy-
                // looping back through the run queue.
                if let Some(pending) = crate::sched_global::take_pending_park() {
                    let crate::sched_global::PendingPark {
                        gid,
                        reason,
                        woken_elsewhere,
                    } = pending;
                    let blocked_on_program = matches!(reason, ParkReason::Chan | ParkReason::Sync);
                    let waiting_under = task.waiting_under();
                    let mut parked = shared.park_shard(gid).lock();
                    shared.note_parked(reason, index, woken_elsewhere);
                    task.parked = Parked {
                        reason,
                        woken_elsewhere,
                        home: index,
                        since: now,
                        frames: task.live_frames(),
                    };
                    parked.entries.insert(gid, task);
                    shared.stats.shard().parks.fetch_add(1, Ordering::Relaxed);
                    shared.trace_event("park", gid, Some(reason));
                    // Race-window protection: if `unpark(gid)`
                    // already fired (poller delivery between
                    // `arm()` and the park insertion), the gid is
                    // queued in `pre_unpark`. Drain that and, if
                    // our gid is in it, immediately re-eject the
                    // task. A cohort cancelled since the goroutine
                    // checked it is read here, after the insertion, so
                    // a cancellation that scanned this shard before
                    // the insertion is not missed either.
                    if parked.early.remove(&gid)
                        || crate::c_abi::cohort::waits_under_cancelled(waiting_under)
                    {
                        if let Some(task) = parked.entries.remove(&gid) {
                            shared.note_unparked(reason);
                            drop(parked);
                            shared
                                .park_wait
                                .add(reason, waited_since(task.parked.since));
                            shared.trace_event("unpark", gid, None);
                            // Back onto this worker's own deque, never the
                            // global injector. This goroutine parked on this
                            // OS thread, and a suspended stackful coroutine
                            // stays on the thread it suspended on - the same
                            // reason `unpark` pins to `home` and peer
                            // stealing is off. A thread-local read taken
                            // before the suspend and used after it, such as
                            // the current-goroutine id, resolves against
                            // whichever thread resumed the stack.
                            deque.push(task);
                            shared.note_queued(index, woken_elsewhere);
                            shared.stats.shard().unparks.fetch_add(1, Ordering::Relaxed);
                        }
                    } else if blocked_on_program {
                        drop(parked);
                        // A goroutine that now waits on the program itself
                        // may be the last thing that could have moved it.
                        crate::sched_global::check_program_blocked();
                    }
                } else {
                    deque.push(task);
                }
            }
            Step::Done => {
                shared
                    .stats
                    .shard()
                    .finished
                    .fetch_add(1, Ordering::Relaxed);
                {
                    let _change = crate::sched_global::begin_scheduler_change();
                    shared.live_goroutines.fetch_sub(1, Ordering::AcqRel);
                }
                crate::sched_global::check_program_blocked();
                slot.last_yield_micros
                    .store(now_micros_since_start(), Ordering::Release);
            }
        }
    }
}

impl Shared {
    /// Counts a goroutine entering the parked set for `reason`.
    fn note_parked(&self, reason: ParkReason, home: usize, woken_elsewhere: bool) {
        if matches!(reason, ParkReason::Chan | ParkReason::Sync) {
            self.parked_on_program.fetch_add(1, Ordering::AcqRel);
        }
        if woken_elsewhere && let Some(count) = self.woken_elsewhere.get(home) {
            count.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Counts a goroutine parked for `reason` leaving the parked set. Call
    /// [`Self::note_queued`] once its task is queued to run.
    fn note_unparked(&self, reason: ParkReason) {
        if matches!(reason, ParkReason::Chan | ParkReason::Sync) {
            self.parked_on_program.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Counts a woken goroutine whose task now sits in a queue of `home`'s
    /// worker. Until then it is still work another thread is about to hand
    /// that worker, which a worker deciding whether to wait for it must see.
    fn note_queued(&self, home: usize, woken_elsewhere: bool) {
        if woken_elsewhere && let Some(count) = self.woken_elsewhere.get(home) {
            count.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Whether another thread can queue work on worker `index` while it is
    /// idle. A goroutine stays on the worker it was placed on, so that work is
    /// the resumption of one of its goroutines parked on such a wait; one in
    /// a wait its own poller ends cannot resume until the worker polls. A
    /// worker past the counted range is assumed to have one.
    fn awaits_wake_from_elsewhere(&self, index: usize) -> bool {
        self.woken_elsewhere
            .get(index)
            .is_none_or(|count| count.load(Ordering::Acquire) > 0)
    }

    fn park_shard(&self, gid: Gid) -> &Mutex<ParkShard> {
        &self.parked[gid.as_u32() as usize % PARK_SHARDS]
    }

    fn parked_len(&self) -> usize {
        self.parked
            .iter()
            .map(|shard| shard.lock().entries.len())
            .sum()
    }

    fn trace_event(&self, name: &'static str, gid: Gid, reason: Option<ParkReason>) {
        if !self.tracing.load(Ordering::Acquire) {
            return;
        }
        if let Some(events) = self.trace.lock().as_mut() {
            events.push(ExecutionTraceEvent {
                timestamp_micros: micros_since_start(Instant::now()),
                name,
                gid: gid.as_u32(),
                reason,
            });
        }
    }

    /// Hands the calling worker's thread to the watchdog, which joins it.
    fn leave_to_watchdog(&self) {
        let me = thread::current().id();
        let mut threads = self.threads.lock();
        if let Some(at) = threads.iter().position(|t| t.thread().id() == me) {
            let handle = threads.swap_remove(at);
            self.leaving.lock().push(handle);
        }
    }

    /// Wakes the threads waiting for the pool to go idle, if there are any.
    /// A waiter registers before it reads the state it waits on, and a
    /// worker changes that state before it reads the count, so with both
    /// sequentially consistent one of them always sees the other.
    /// Wakes the top live worker if it is parked, so it can look at whether
    /// it may retire now that it is the top one.
    fn wake_top_worker(&self) {
        let live = self.live_workers.load(Ordering::Acquire);
        let workers = self.workers.lock();
        if let Some(slot) = live.checked_sub(1).and_then(|top| workers.get(top))
            && !slot.retired.load(Ordering::Acquire)
        {
            slot.wake();
        }
    }

    fn notify_idle(&self) {
        if self.idle_waiters.load(Ordering::SeqCst) > 0 {
            let _g = self.idle_mu.lock();
            self.idle_cv.notify_all();
        }
    }

    /// Wakes the watchdog if it sleeps for want of a running worker. The
    /// caller has made its worker count as running first; the watchdog
    /// publishes its sleep before it reads the workers, so with both fenced
    /// one of them always sees the other.
    fn resume_watchdog(&self) {
        self.bell.ring();
    }

    /// Tells the watchdog that a worker runs a goroutine again after a park.
    fn note_running_again(&self) {
        if crate::preempt::cpu_time_slices() {
            // Pairs with the fence the watchdog takes after publishing an
            // unbounded rest and before it reads the workers.
            std::sync::atomic::fence(Ordering::SeqCst);
            if self.bell.unbounded.load(Ordering::SeqCst) {
                self.resume_watchdog();
            }
        } else {
            self.resume_watchdog();
        }
    }

    /// Ends the watchdog's pause between passes once `stopping` is set, so
    /// shutdown joins it without waiting out the interval. Signalled under
    /// the bell's lock, which the pause holds while it reads `stopping`.
    fn end_watchdog_pause(&self) {
        let _g = self.bell.mu.lock();
        self.bell.cv.notify_all();
    }

    /// Whether a live worker is running a goroutine rather than parked.
    #[cfg(not(miri))]
    fn any_worker_running(&self) -> bool {
        self.workers.lock().iter().any(|slot| {
            !slot.retired.load(Ordering::SeqCst)
                && !slot.parked.load(Ordering::SeqCst)
                && !slot.spinning.load(Ordering::SeqCst)
        })
    }

    /// Whether the watchdog has nothing to watch: no worker sits in a system
    /// call or, without a slice timer, runs a goroutine, and no poller a retired worker left behind
    /// still holds a timer or a descriptor for it to drive.
    #[cfg(not(miri))]
    fn nothing_to_watch(&self) -> bool {
        if self.stopping.load(Ordering::SeqCst)
            || self.request_safepoint.load(Ordering::SeqCst)
            || !self.leaving.lock().is_empty()
        {
            return false;
        }
        let workers = self.workers.lock();
        // A worker that times its own CPU leaves the watchdog nothing to time
        // while it runs; only a blocking call is left to watch.
        let all_parked = workers.iter().all(|slot| {
            slot.retired.load(Ordering::SeqCst)
                || ((crate::preempt::cpu_time_slices()
                    || slot.parked.load(Ordering::SeqCst)
                    || slot.spinning.load(Ordering::SeqCst))
                    && slot.syscall_pass.load(Ordering::SeqCst) == 0)
        });
        if !all_parked {
            return false;
        }
        // Only a poller at one of this pool's slots was left by its workers;
        // the list keeps every slot it ever started until shutdown.
        crate::netpoll::worker_poller_indices().all(|(index, poller)| {
            let vacant = workers
                .get(index)
                .is_some_and(|slot| slot.retired.load(Ordering::SeqCst));
            !vacant || !poller.holds_waiters()
        })
    }
}

/// Counts a thread among `idle_cv`'s waiters for as long as it lives.
struct IdleWaiter<'a> {
    shared: &'a Shared,
}

impl<'a> IdleWaiter<'a> {
    fn enter(shared: &'a Shared) -> Self {
        shared.idle_waiters.fetch_add(1, Ordering::SeqCst);
        Self { shared }
    }
}

impl Drop for IdleWaiter<'_> {
    fn drop(&mut self) {
        self.shared.idle_waiters.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Default `MultiScheduler::max_live` - 1M live goroutines, or
/// `GOSSAMER_MAX_GOROUTINES` if set. Surfaces a
/// `for _ in 0.. { go work() }` runaway as a refused spawn rather
/// than a kernel-thread OOM.
///
/// `GOSSAMER_MAX_PROCS` controls the worker (P) count, not the
/// live-goroutine cap; the two were previously conflated, which
/// surprised callers that wanted "use 4 cores" but inadvertently
/// limited themselves to 4 live goroutines. Use
/// `GOSSAMER_MAX_GOROUTINES` to cap the goroutine count.
fn default_max_live() -> usize {
    if let Ok(s) = std::env::var("GOSSAMER_MAX_GOROUTINES") {
        if let Ok(n) = s.parse::<usize>() {
            if n > 0 {
                return n;
            }
        }
    }
    1_000_000
}

#[cfg_attr(miri, allow(dead_code))]
/// Starts one more worker for each worker that has sat in a blocking system
/// call past [`SYSCALL_HANDOFF_THRESHOLD`] while goroutines are waiting to
/// run, so the call holds its own thread and nothing else.
fn start_workers_for_blocked_syscalls(shared: &Arc<Shared>) {
    // A call stamped before this pass began was running at the previous
    // pass too, a whole watchdog sleep ago.
    let pass = shared.watchdog_pass.fetch_add(1, Ordering::AcqRel);
    let workers = shared.workers.lock();
    let waiting = !shared.injector.is_empty()
        || workers
            .iter()
            .any(|slot| !slot.stealer.is_empty() || !slot.inbox.is_empty());
    if !waiting {
        return;
    }
    let mut added = 0usize;
    for slot in workers.iter() {
        let entered = slot.syscall_pass.load(Ordering::Acquire);
        if entered != 0
            && entered < pass
            && !slot.retired.load(Ordering::Acquire)
            && !slot.handed_off.swap(true, Ordering::AcqRel)
        {
            added += 1;
            release_unstarted(slot, shared);
        }
    }
    drop(workers);
    if added > 0 {
        let cap = MultiScheduler::worker_count_cap();
        for count in [&shared.target_workers, &shared.demand] {
            let _ = count.fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                Some(n.saturating_add(added).min(cap))
            });
        }
        crate::sched_global::scheduler().reconcile_workers();
    }
}

/// Moves the goroutines placed on `slot` that have not started yet to the
/// shared injector, where the worker started in its place finds them. A
/// started goroutine stays: its stack may hold state bound to this worker's
/// thread. Runs under the `workers` lock, as pushes to an inbox must.
#[cfg_attr(miri, allow(dead_code))]
fn release_unstarted(slot: &WorkerSlot, shared: &Shared) {
    let mut kept = Vec::new();
    loop {
        match slot.inbox.steal() {
            Steal::Success(mut task) => {
                if task.started() {
                    kept.push(task);
                } else {
                    task.release_placement();
                    shared.injector.push(task);
                }
            }
            Steal::Empty => break,
            Steal::Retry => {}
        }
    }
    for task in kept {
        slot.inbox.push(task);
    }
}

#[cfg(not(miri))]
/// Takes a non-blocking pass over the poller of every worker index no live
/// worker occupies: a worker that retired leaves its sockets and timers
/// registered there, and their goroutines move to other workers when woken.
fn drive_vacant_pollers(shared: &Arc<Shared>) {
    let mut woken = WOKEN.take();
    for (index, poller) in crate::netpoll::worker_poller_indices() {
        let vacant = shared
            .workers
            .lock()
            .get(index)
            .is_none_or(|slot| slot.retired.load(Ordering::Acquire));
        if vacant {
            poller.turn(Instant::now(), Some(Duration::ZERO), &mut woken);
            poller.deliver(&mut woken);
        }
    }
    WOKEN.set(woken);
}

thread_local! {
    /// The goroutines a poller pass on this thread found ready, kept between
    /// passes so a pass that parks the worker allocates nothing.
    static WOKEN: std::cell::Cell<Vec<u32>> = const { std::cell::Cell::new(Vec::new()) };
}

/// How a watchdog rest ended.
#[cfg(not(miri))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rest {
    /// Something needed watching, so the watchdog did not sleep.
    Busy,
    /// A worker left its park, or shutdown began.
    Woken,
    /// The bound passed with nothing for the watchdog to time.
    Elapsed,
}

/// Sleeps the watchdog while no worker runs a goroutine, until a worker
/// leaves its park, shutdown begins, or `bound` passes. An idle program then
/// costs no thread a wakeup.
#[cfg(not(miri))]
fn rest_while_nothing_to_watch(
    shared: &Shared,
    bound: Option<Duration>,
    purge_every: Duration,
) -> Rest {
    let mut g = shared.bell.mu.lock();
    shared.bell.idle.store(true, Ordering::SeqCst);
    // Published before the workers are read, pairing with the fence a
    // resuming worker takes after it stops counting as parked: either this
    // reads it running, or it reads this flag and rings.
    shared
        .bell
        .unbounded
        .store(bound.is_none(), Ordering::SeqCst);
    std::sync::atomic::fence(Ordering::SeqCst);
    if !shared.nothing_to_watch() {
        shared.bell.idle.store(false, Ordering::SeqCst);
        shared.bell.unbounded.store(false, Ordering::SeqCst);
        return Rest::Busy;
    }
    let bound = rest_bound(shared, bound, purge_every);
    shared
        .bell
        .unbounded
        .store(bound.is_none(), Ordering::SeqCst);
    match bound {
        Some(left) => {
            let _ = shared.bell.cv.wait_for(&mut g, left);
        }
        None => shared.bell.cv.wait(&mut g),
    }
    shared.bell.unbounded.store(false, Ordering::SeqCst);
    // A waker clears the flag before it signals, so a flag still set means
    // the bound ran out.
    if shared.bell.idle.swap(false, Ordering::SeqCst) {
        Rest::Elapsed
    } else {
        Rest::Woken
    }
}

/// How long a watchdog with nothing to watch rests: until a pending purge is
/// due, or one purge window while a worker runs a goroutine, which frees
/// memory the purge is for though its slice timer leaves nothing to time.
/// `None` rests until a worker rings.
#[cfg(not(miri))]
fn rest_bound(
    shared: &Shared,
    pending: Option<Duration>,
    purge_every: Duration,
) -> Option<Duration> {
    pending
        .or_else(|| (!purge_every.is_zero() && shared.any_worker_running()).then_some(purge_every))
}

/// Waits out one [`WATCHDOG_INTERVAL`] between passes, or until shutdown
/// begins, and answers whether it began.
#[cfg(not(miri))]
fn pause_between_passes(shared: &Shared) -> bool {
    let deadline = Instant::now() + WATCHDOG_INTERVAL;
    let mut g = shared.bell.mu.lock();
    while !shared.stopping.load(Ordering::Acquire) {
        if shared.bell.cv.wait_until(&mut g, deadline).timed_out() {
            return false;
        }
    }
    true
}

/// Joins the threads in `threads` that have finished. One still running its
/// last cleanups is left for later rather than waited for.
fn join_finished(threads: &mut Vec<JoinHandle<()>>) {
    for thread in threads.extract_if(.., |thread| thread.is_finished()) {
        let _ = thread.join();
    }
}

/// Watchdog loop: every ~5 ms while a worker runs, checks per-worker
/// `last_yield` timestamps and bumps the global preempt phase for any worker
/// that has been running without yielding for more than 10 ms. Compiled and
/// interpreter code call [`crate::preempt::should_yield`] at safepoints and
/// honour the request. It also starts workers for blocked system calls,
/// drives vacant pollers, and applies the allocator purge.
#[cfg(not(miri))]
fn watchdog_loop(shared: Arc<Shared>) {
    let preempt_threshold = Duration::from_millis(10);
    // The allocator's decay window, which this thread applies for workers
    // that have stopped allocating.
    let purge_every = crate::allocator_purge_delay();
    let mut last_purge = Instant::now();
    // The last pass, which runs only while a worker does. Memory freed then
    // waits on the window from there, so a process that went quiet is purged
    // one window after it did, not one window after the previous purge.
    let mut last_pass = Instant::now();
    // Whether workers have run since the last purge, so memory they freed
    // may be waiting on the window. A purge taken while every worker stayed
    // parked leaves nothing for the next one.
    let mut purge_pending = true;
    loop {
        if shared.stopping.load(Ordering::Acquire) {
            // One last bump so any spinning thread observes the
            // shutdown and reaches a safepoint.
            crate::preempt::request_yield_all();
            return;
        }
        let purge_due = (!purge_every.is_zero() && purge_pending)
            .then(|| purge_every.saturating_sub(last_purge.elapsed().min(last_pass.elapsed())));
        let rest = rest_while_nothing_to_watch(&shared, purge_due, purge_every);
        if rest == Rest::Elapsed {
            // Only the purge window ran out, with no run to time, so the
            // purge needs no pass. A worker still running keeps the next
            // rest bounded by the window.
            crate::purge_expired_allocator_memory();
            last_purge = Instant::now();
            purge_pending = false;
            continue;
        }
        purge_pending = true;
        if pause_between_passes(&shared) {
            crate::preempt::request_yield_all();
            return;
        }
        last_pass = Instant::now();
        join_finished(&mut shared.leaving.lock());
        let now_micros = now_micros_since_start();
        let preempt_micros = u64::try_from(preempt_threshold.as_micros()).unwrap_or(u64::MAX);
        // Lock-free read of every worker's last-yield timestamp.
        // Acquire the workers list briefly to walk the slot vector;
        // each slot's `last_yield_micros` is then read with an
        // atomic load, with no mutex held across the comparison.
        // A parked worker runs no goroutine, so the time since its last
        // yield says nothing about one overstaying.
        let snapshot: Vec<Option<u64>> = {
            let workers = shared.workers.lock();
            workers
                .iter()
                .map(|s| {
                    (!s.parked.load(Ordering::Acquire))
                        .then(|| s.last_yield_micros.load(Ordering::Acquire))
                })
                .collect()
        };
        let needs_preempt = !crate::preempt::cpu_time_slices()
            && snapshot
                .iter()
                .flatten()
                .any(|ts| now_micros.saturating_sub(*ts) > preempt_micros);
        start_workers_for_blocked_syscalls(&shared);
        drive_vacant_pollers(&shared);
        if !purge_every.is_zero() && last_purge.elapsed() >= purge_every {
            // Workers ran during this window, so memory they freed since may
            // be waiting on the next one: the purge stays pending.
            crate::purge_expired_allocator_memory();
            last_purge = Instant::now();
        }
        if needs_preempt || shared.request_safepoint.load(Ordering::Acquire) {
            crate::preempt::request_yield_all();
            crate::preempt::bump_pressure();
        }
    }
}

fn next_task(
    _index: usize,
    deque: &Deque<SendTask>,
    self_slot: &Arc<WorkerSlot>,
    shared: &Arc<Shared>,
    steal_cursor: &mut usize,
) -> Option<SendTask> {
    // Goroutines run in the order they became runnable. Everything that
    // arrived since the last step - placed on this worker, pinned to it and
    // woken elsewhere, or waiting in the global queue - joins the back of the
    // worker's own first-in, first-out queue. Taking arrivals ahead of that
    // queue would let a steady stream of new goroutines hold back the ones
    // already woken, and taking the queue ahead of arrivals would let a
    // goroutine that keeps yielding hold back new work.
    while self_slot.inbox.steal_batch(deque).is_retry() {}
    loop {
        match shared.injector.steal_batch(deque) {
            Steal::Success(()) => {
                shared.stats.shard().injects.fetch_add(1, Ordering::Relaxed);
                break;
            }
            Steal::Empty => break,
            Steal::Retry => {}
        }
    }
    if let Some(task) = deque.pop() {
        return Some(task);
    }
    // Peer-stealing is disabled: stackful coroutines from
    // [`gossamer_coro::Goroutine`] (built on `corosensei`) are not
    // safe to migrate across OS worker threads while suspended.
    // Once a goroutine lands on a worker (via the global injector
    // on first spawn, or on its `home` worker after unpark), it
    // stays there for its lifetime. The trade-off: load imbalance
    // under non-uniform per-goroutine work; for the dominant
    // HTTP keep-alive shape (each connection = one goroutine,
    // uniform per-request work), all workers stay busy because
    // the injector hands out new connections one by one.
    let _ = self_slot;
    let _ = steal_cursor;
    let _ = shared;
    None
}

/// Waits a few microseconds for work before the worker sleeps, spinning and
/// then yielding its core: a goroutine woken a moment later, such as a
/// receiver whose sender is about to send again, then runs with no thread
/// put to sleep and woken on either side. Answers whether work arrived.
///
/// A worker none of whose goroutines another thread can wake parks at once:
/// the readiness and timers its own poller holds reach it only through that
/// poller, which it reads when it parks, and work queued anywhere else
/// already wakes a parked worker.
fn work_arrives_soon(slot: &WorkerSlot, deque: &Deque<SendTask>, shared: &Shared) -> bool {
    if !shared.awaits_wake_from_elsewhere(slot.index) {
        return false;
    }
    // At most half the workers wait this way at once, so idle workers never
    // take the cores of the ones running goroutines; one always may.
    let allowed = (shared.live_workers.load(Ordering::Relaxed) / 2).max(1);
    if shared.spinners.fetch_add(1, Ordering::AcqRel) >= allowed {
        shared.spinners.fetch_sub(1, Ordering::AcqRel);
        return false;
    }
    slot.spinning.store(true, Ordering::SeqCst);
    let backoff = crossbeam_utils::Backoff::new();
    let mut arrived = false;
    while !backoff.is_completed() {
        backoff.snooze();
        if !slot.inbox.is_empty()
            || !deque.is_empty()
            || !shared.injector.is_empty()
            || slot.retired.load(Ordering::Acquire)
            || shared.stopping.load(Ordering::Acquire)
        {
            arrived = true;
            break;
        }
    }
    slot.spinning.store(false, Ordering::SeqCst);
    shared.spinners.fetch_sub(1, Ordering::AcqRel);
    arrived
}

fn park_worker(slot: &Arc<WorkerSlot>, shared: &Arc<Shared>, retire_in: Option<Duration>) -> Park {
    // A collect the allocator's window deferred bounds the park, so it runs
    // when the window closes, and so does the moment this worker may retire;
    // with neither the park waits for a wake.
    let now = Instant::now();
    let deferred = match (crate::mark_thread_idle_at(now), retire_in) {
        (Some(collect), Some(retire)) => Some(collect.min(retire)),
        (collect, retire) => collect.or(retire),
    };
    if let Some(poller) = crate::netpoll::worker_poller(slot.index) {
        let mut woken = WOKEN.take();
        let unbounded = retire_in.is_none();
        let park = pass_while_parked(slot, shared, poller, (now, deferred), unbounded, &mut woken);
        poller.deliver(&mut woken);
        WOKEN.set(woken);
        return park;
    }
    slot.parked.store(true, Ordering::SeqCst);
    std::sync::atomic::fence(Ordering::SeqCst);
    // Wake any orchestrator waiting in `wait_until_idle`: now that
    // this worker is parked, the snapshot may show all-idle.
    {
        shared.notify_idle();
    }
    let mut g = slot.cv_mu.lock();
    // `parked` is the condition this wait is for, and a waker clears it
    // before taking `cv_mu` to notify. Read under the lock, a cleared flag
    // means the wake already happened; work queued before the flag was
    // published is picked up here rather than slept past.
    if !slot.parked.load(Ordering::SeqCst) || has_work_or_exit(slot, shared, retire_in.is_none()) {
        slot.parked.store(false, Ordering::SeqCst);
        return Park::Skipped;
    }
    slot.waits.begin(now);
    match deferred {
        Some(left) => {
            let _ = slot.cv.wait_for(&mut g, left);
        }
        None => slot.cv.wait(&mut g),
    }
    slot.parked.store(false, Ordering::SeqCst);
    let ended = Instant::now();
    slot.waits.end(ended);
    Park::Waited(ended)
}

/// Whether `slot` may retire once idle: it is the top live worker, not the
/// last, and no goroutine is placed on it. Live workers always hold the
/// lowest indices, because a growth starts its worker at the live count.
fn may_retire(slot: &WorkerSlot, shared: &Shared) -> bool {
    let live = shared.live_workers.load(Ordering::Acquire);
    live > 1
        && slot.index + 1 == live
        && slot.homed.load(Ordering::Acquire) == 0
        && !slot.retired.load(Ordering::Acquire)
        && !shared.stopping.load(Ordering::Acquire)
}

/// How long the worker idle since `since` waits before it may retire, or
/// `None` when it may not retire.
fn retire_wait(slot: &WorkerSlot, shared: &Shared, since: Instant) -> Option<Duration> {
    may_retire(slot, shared).then(|| {
        Duration::from_micros(shared.idle_retire_micros.load(Ordering::Acquire))
            .saturating_sub(since.elapsed())
    })
}

/// Retires `slot` when it has been idle for the whole window with nothing
/// queued, giving back the demand that started it; answers whether it did.
/// The loop's retired branch then hands off anything queued since and exits.
fn retire_when_idle(
    slot: &WorkerSlot,
    deque: &Deque<SendTask>,
    shared: &Shared,
    since: Instant,
) -> bool {
    if retire_wait(slot, shared, since) != Some(Duration::ZERO) {
        return false;
    }
    let _resize = shared.resize.lock();
    if !may_retire(slot, shared) || !deque.is_empty() || !slot.inbox.is_empty() {
        return false;
    }
    let _ = shared
        .demand
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            Some(n.saturating_sub(1).max(1))
        });
    slot.retired.store(true, Ordering::SeqCst);
    // A worker retires after the program has been idle for the retirement
    // window, which is when pooled goroutine stacks stop paying for the
    // pages they keep.
    gossamer_coro::trim_stack_cache(PARKED_STACK_CACHE_DEPTH);
    true
}

/// Whether a worker about to park has queued work, has been told to retire
/// or stop, or became the top worker after deciding to park without a
/// retirement bound (`unbounded`). Read after the worker publishes `parked`:
/// whoever queues work, sets either flag, or exits from above it reads
/// `parked` afterwards and wakes it.
fn has_work_or_exit(slot: &WorkerSlot, shared: &Shared, unbounded: bool) -> bool {
    local_woken_pending()
        || !slot.inbox.is_empty()
        || !shared.injector.is_empty()
        || slot.retired.load(Ordering::SeqCst)
        || shared.stopping.load(Ordering::SeqCst)
        || (unbounded && may_retire(slot, shared))
}

/// Whether [`park_worker`] waited for a wake or found work and returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Park {
    /// Work was already queued, so the worker did not wait.
    Skipped,
    /// The worker waited for a wake or its timeout, until the moment given.
    Waited(Instant),
}

/// Parks a worker whose goroutines wait on sockets or timers in its own
/// poller, so the readiness that ends the wait makes them runnable on this
/// thread with no other thread in between. The caller delivers `woken`.
///
/// The wait starts at `now` and lasts `limit` at most; `unbounded` is whether
/// no retirement check bounds it.
fn pass_while_parked(
    slot: &WorkerSlot,
    shared: &Shared,
    poller: &crate::netpoll::Poller,
    (now, limit): (Instant, Option<Duration>),
    unbounded: bool,
    woken: &mut Vec<u32>,
) -> Park {
    slot.polling.store(true, Ordering::SeqCst);
    slot.parked.store(true, Ordering::SeqCst);
    std::sync::atomic::fence(Ordering::SeqCst);
    shared.notify_idle();
    // A waker clears `parked` and then signals the poller. Work queued before
    // `parked` was published is found here; work queued after it comes with a
    // signal that ends the pass below.
    let mut park = Park::Skipped;
    if slot.parked.load(Ordering::SeqCst) && !has_work_or_exit(slot, shared, unbounded) {
        // The pass sleeps until its next timer is due, or a deferred collect
        // when one comes first. A pass another thread holds is waited out on
        // the condition variable instead.
        slot.waits.begin(now);
        if slot.backlog.load(Ordering::Relaxed) != 0 {
            slot.backlog.store(0, Ordering::Relaxed);
        }
        let ended = poller.turn(now, limit, woken).unwrap_or_else(|| {
            let mut g = slot.cv_mu.lock();
            slot.polling.store(false, Ordering::SeqCst);
            if slot.parked.load(Ordering::SeqCst) {
                let _ = slot.cv.wait_for(&mut g, Duration::from_millis(1));
            }
            Instant::now()
        });
        slot.waits.end(ended);
        // A worker with fewer connections than it serves between polls takes
        // every poll here, and is as full as one that never does when the
        // connections it just served are ready again.
        let ready = woken.len() + poller.desk().waiting();
        CROWDING.with_borrow_mut(|crowding| crowding.note_poll(ready, slot, shared));
        park = Park::Waited(ended);
    }
    slot.parked.store(false, Ordering::SeqCst);
    slot.polling.store(false, Ordering::SeqCst);
    park
}

thread_local! {
    /// Connections served by the goroutine step running on this thread.
    static SERVED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Counts `connections` the calling goroutine served without giving way, so
/// its worker reads its poller as often as if each had been a step.
// Must not be inlined: a goroutine calls it, and the thread-local it writes is
// that of the thread running it now.
#[inline(never)]
pub(crate) fn count_served(connections: u32) {
    SERVED.set(SERVED.get() + connections);
}

/// Steps a busy worker runs between the non-blocking passes over its poller.
const POLL_EVERY_STEPS: u32 = 61;

/// Task adapter that publishes the goroutine's `gid` into the
/// race-detector thread-local for the duration of each `step`,
/// so `crate::race::current_gid` returns the right
/// value when the task touches a sync primitive. Cleared after
/// the step so the host thread's gid does not pollute work the
/// scheduler queue runs between tasks.
// The fields a step and a wake use come first, ahead of the task itself.
#[repr(C)]
pub struct GidStamped<T: ?Sized> {
    gid: Gid,
    /// How it waits, written each time it parks.
    parked: Parked,
    /// The placement count of the worker this goroutine was placed on,
    /// released when the goroutine is.
    homed: Option<Arc<HomedCount>>,
    /// The scheduler's count of its kind, when this is a service goroutine.
    service: Option<Arc<AtomicUsize>>,
    inner: T,
}

impl<T> GidStamped<T> {
    fn new(gid: Gid, service: Option<Arc<AtomicUsize>>, inner: T) -> Self {
        Self {
            gid,
            parked: Parked {
                reason: ParkReason::Other,
                woken_elsewhere: false,
                home: 0,
                since: crate::platform::coarse_now(),
                frames: 0..0,
            },
            homed: None,
            service,
            inner,
        }
    }
}

impl<T: ?Sized> Drop for GidStamped<T> {
    fn drop(&mut self) {
        if let Some(homed) = &self.homed {
            homed.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl<T: Task + ?Sized> Task for GidStamped<T> {
    fn live_frames(&self) -> std::ops::Range<usize> {
        self.inner.live_frames()
    }

    fn started(&self) -> bool {
        self.inner.started()
    }

    fn waiting_under(&self) -> i64 {
        self.inner.waiting_under()
    }

    fn release_placement(&mut self) {
        if let Some(homed) = self.homed.take() {
            homed.fetch_sub(1, Ordering::Relaxed);
        }
    }

    fn step(&mut self) -> Step {
        crate::race::set_current_gid(self.gid.as_u32());
        crate::sched_global::set_current_gid(self.gid);
        // Bind the active goroutine to this OS thread so the
        // call-stack-push helpers attribute frames to the right
        // entry. Cleared after the step so unrelated work the
        // worker picks up between tasks doesn't reuse the gid.
        crate::sigquit::set_active_gid(self.gid.as_u32());
        let result = self.inner.step();
        crate::sigquit::set_active_gid(u32::MAX);
        crate::sched_global::clear_current_gid();
        crate::race::set_current_gid(0);
        if matches!(result, Step::Done) {
            // The registry entry exists to describe a live goroutine; a
            // finished one is never dumped again, and retaining it would grow
            // the table for the lifetime of the process.
            crate::sigquit::unregister(self.gid.as_u32());
            if let Some(service) = self.service.take() {
                service.fetch_sub(1, Ordering::AcqRel);
            }
            // A finished goroutine leaves its worker before the worker counts
            // it finished, so a quiescent pool shows no placement held.
            self.release_placement();
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// A task as the scheduler holds it.
    fn stamped<T: Task + Send + 'static>(task: T) -> SendTask {
        Box::new(GidStamped::new(Gid(0), None, task))
    }

    struct CountTask {
        counter: Arc<AtomicUsize>,
        budget: usize,
    }

    impl Task for CountTask {
        fn step(&mut self) -> Step {
            if self.budget == 0 {
                return Step::Done;
            }
            self.budget -= 1;
            self.counter.fetch_add(1, Ordering::Relaxed);
            if self.budget == 0 {
                Step::Done
            } else {
                Step::Yield
            }
        }
    }

    struct CoroTask(gossamer_coro::Goroutine);

    impl Task for CoroTask {
        fn step(&mut self) -> Step {
            let yielder = self.0.yielder_ptr();
            if !yielder.is_null() {
                gossamer_coro::set_current_yielder(yielder);
            }
            let done = self.0.resume();
            gossamer_coro::clear_current_yielder();
            if done { Step::Done } else { Step::Yield }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_new_pool_stays_within_the_worker_cap() {
        let cap = MultiScheduler::worker_count_cap();
        assert_eq!(MultiScheduler::new(cap + 1).worker_count(), cap);
    }

    #[test]
    fn spread_answers_an_index_in_range_and_reaches_each() {
        for n in 1..=64 {
            let reached: std::collections::BTreeSet<usize> =
                (0..2_000).map(|id| spread(id, n)).collect();
            assert_eq!(reached, (0..n).collect());
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn watchdog_preempts_tight_loop_on_one_worker() {
        let sched = MultiScheduler::new(1);
        let peer_ran = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&peer_ran);
        sched.spawn(CoroTask(gossamer_coro::Goroutine::new(Box::new(
            move || {
                while !stop.load(Ordering::Acquire) {
                    let _ = crate::preempt::gos_rt_preempt_check_and_yield();
                    std::hint::spin_loop();
                }
            },
        ))));
        let peer = Arc::clone(&peer_ran);
        sched.spawn(CoroTask(gossamer_coro::Goroutine::new(Box::new(
            move || peer.store(true, Ordering::Release),
        ))));

        let stats = sched.run();
        assert!(peer_ran.load(Ordering::Acquire));
        assert!(
            stats.yields > 0,
            "tight loop should reach a preemption yield"
        );
        assert_eq!(stats.finished, 2);
    }

    #[test]
    #[cfg_attr(miri, ignore)] // starts worker threads that sigaltstack; Miri has no signals
    fn drains_all_tasks_across_workers() {
        let sched = MultiScheduler::new(4);
        let counter = Arc::new(AtomicUsize::new(0));
        for _ in 0..256 {
            sched.spawn(CountTask {
                counter: Arc::clone(&counter),
                budget: 8,
            });
        }
        let stats = sched.run();
        assert_eq!(counter.load(Ordering::Relaxed), 256 * 8);
        assert_eq!(stats.finished, 256);
        assert!(stats.steps >= 256 * 8);
    }

    /// A worker whose inbox received a task before it published `parked`
    /// takes that task at once instead of sleeping on the condvar, which no
    /// waker will signal: the waker saw the worker still running.
    #[test]
    #[cfg_attr(miri, ignore)] // condvar timeouts
    fn a_worker_with_queued_work_does_not_sleep() {
        let sched = MultiScheduler::new(1);
        let deque: Deque<SendTask> = Deque::new_fifo();
        let slot = idle_slot(&sched, &deque);
        slot.inbox.push(stamped(CountTask {
            counter: Arc::new(AtomicUsize::new(0)),
            budget: 1,
        }));
        assert_eq!(
            park_worker(&slot, &sched.inner, None),
            Park::Skipped,
            "a worker with a task in its inbox waited before taking it"
        );
        assert!(!slot.parked.load(Ordering::Acquire));
    }

    /// The slot of a worker that runs no goroutine, whose queue is `deque`.
    fn idle_slot(sched: &MultiScheduler, deque: &Deque<SendTask>) -> Arc<WorkerSlot> {
        Arc::new(WorkerSlot {
            index: 0,
            stealer: deque.stealer(),
            inbox: Injector::new(),
            parked: AtomicBool::new(false),
            spinning: AtomicBool::new(false),
            polling: AtomicBool::new(false),
            hosting: AtomicBool::new(false),
            waits: WaitClock::default(),
            backlog: AtomicUsize::new(0),
            chosen: AtomicU64::new(0),
            homed: Arc::new(HomedCount::default()),
            cv: Condvar::new(),
            cv_mu: Mutex::new(()),
            retired: AtomicBool::new(false),
            last_yield_micros: AtomicU64::new(0),
            syscall_pass: AtomicU64::new(0),
            watchdog_pass: Arc::new(AtomicU64::new(1)),
            bell: Arc::clone(&sched.inner.bell),
            injector: Arc::clone(&sched.inner.injector),
            handed_off: AtomicBool::new(false),
        })
    }

    /// A parked worker of `sched` with no thread behind it, so that only the
    /// test changes its state.
    #[cfg(not(miri))] // the watchdog it is for is not built under Miri
    fn parked_slot(sched: &MultiScheduler) -> Arc<WorkerSlot> {
        let slot = idle_slot(sched, &Deque::new_fifo());
        slot.parked.store(true, Ordering::SeqCst);
        sched.inner.workers.lock().push(Arc::clone(&slot));
        slot
    }

    /// The peers the worker at index 0 picks when a poll of it finds `ready`
    /// connections, on a machine of `cores`. Each of `peers` is how much of the
    /// window that worker waited, in percent, and its own backlog; the picking
    /// worker comes first.
    fn picked(peers: &[(u64, usize)], ready: usize, cores: u64) -> Vec<usize> {
        let sched = MultiScheduler::new(1);
        let slots: Vec<Arc<WorkerSlot>> = (0..peers.len())
            .map(|index| {
                let mut slot = idle_slot(&sched, &Deque::new_fifo());
                Arc::get_mut(&mut slot).expect("a new slot").index = index;
                slot
            })
            .collect();
        *sched.inner.workers.lock() = slots.clone();
        let mut crowding = Crowding {
            polls: 0,
            wanted: CROWDED_POLLS,
            pause: CROWDED_POLLS,
            since: None,
            waited: Vec::new(),
            takers: Vec::new(),
        };
        let window = SPARE_WINDOW.as_nanos() as u64;
        let (from, to) = (100 * window, 101 * window);
        crowding.look(ready, from, &slots[0], &sched.inner, cores);
        assert!(crowding.takers.is_empty(), "picked before measuring");
        for (slot, &(waited, backlog)) in slots.iter().zip(peers) {
            slot.waits
                .ended
                .store(window * waited / 100, Ordering::Relaxed);
            slot.backlog.store(backlog, Ordering::Relaxed);
            slot.last_yield_micros.store(to / 1000, Ordering::Release);
        }
        crowding.look(ready, to, &slots[0], &sched.inner, cores);
        let first = crowding.takers.clone();
        crowding.takers.clear();
        crowding.look(ready, to + window / 2, &slots[0], &sched.inner, cores);
        assert!(crowding.takers.is_empty(), "picked twice in one window");
        sched.inner.workers.lock().clear();
        first
    }

    #[test]
    fn a_full_worker_picks_the_peers_that_waited() {
        assert_eq!(picked(&[(0, 40), (50, 0), (2, 40), (90, 1)], 40, 8), [1, 3]);
    }

    #[test]
    fn a_full_worker_picks_a_busy_peer_with_a_much_shorter_backlog() {
        assert_eq!(picked(&[(0, 40), (2, 16), (2, 17)], 40, 8), [1]);
    }

    #[test]
    fn workers_loaded_alike_keep_their_connections() {
        assert!(picked(&[(0, 40), (2, 38), (10, 30)], 40, 8).is_empty());
    }

    #[test]
    fn a_worker_with_time_to_spare_keeps_its_connections() {
        assert!(picked(&[(20, 40), (90, 0)], 40, 8).is_empty());
    }

    #[test]
    fn more_workers_than_cores_move_connections_only_while_a_core_is_free() {
        let busy = [(0, 40), (50, 4), (50, 40), (50, 40)];
        assert!(picked(&busy, 40, 2).is_empty());
        let idle = [(0, 40), (100, 0), (100, 0), (100, 0)];
        assert_eq!(picked(&idle, 40, 2), [1, 2, 3]);
    }

    /// Adds its number to a shared list, then finishes.
    struct Noted {
        number: usize,
        ran: Arc<Mutex<Vec<usize>>>,
    }

    impl Task for Noted {
        fn step(&mut self) -> Step {
            self.ran.lock().push(self.number);
            Step::Done
        }
    }

    #[test]
    fn a_woken_goroutine_runs_before_the_ones_that_arrive_after_it() {
        let sched = MultiScheduler::new(1);
        let deque: Deque<SendTask> = Deque::new_fifo();
        let slot = idle_slot(&sched, &deque);
        let ran = Arc::new(Mutex::new(Vec::new()));
        let noted = |number| {
            stamped(Noted {
                number,
                ran: Arc::clone(&ran),
            })
        };
        // Three goroutines are woken, and another arrives before each step.
        for number in 0..3 {
            deque.push(noted(number));
        }
        for number in 3..6 {
            slot.inbox.push(noted(number));
            let mut task =
                next_task(0, &deque, &slot, &sched.inner, &mut 0).expect("a task is queued");
            let _ = task.step();
        }
        assert_eq!(*ran.lock(), vec![0, 1, 2]);
    }

    /// Yields until `release` is set, so it stays placed while the test looks.
    struct HeldTask {
        release: Arc<AtomicBool>,
    }

    impl Task for HeldTask {
        fn step(&mut self) -> Step {
            if self.release.load(Ordering::Acquire) {
                Step::Done
            } else {
                std::thread::yield_now();
                Step::Yield
            }
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)] // starts worker threads that sigaltstack; Miri has no signals
    fn new_goroutines_are_placed_on_the_least_loaded_worker() {
        let sched = MultiScheduler::new(4);
        sched.start();
        let release = Arc::new(AtomicBool::new(false));
        for _ in 0..8 {
            sched.spawn(HeldTask {
                release: Arc::clone(&release),
            });
        }
        let homed: Vec<usize> = sched
            .inner
            .workers
            .lock()
            .iter()
            .map(|slot| slot.homed.load(Ordering::Relaxed))
            .collect();
        assert_eq!(homed, vec![2, 2, 2, 2]);
        release.store(true, Ordering::Release);
        assert!(sched.wait_quiescent(Duration::from_secs(10)));
        let homed: usize = sched
            .inner
            .workers
            .lock()
            .iter()
            .map(|slot| slot.homed.load(Ordering::Relaxed))
            .sum();
        assert_eq!(homed, 0, "a finished goroutine releases its placement");
        sched.shutdown();
    }

    #[test]
    #[cfg_attr(miri, ignore)] // starts worker threads that sigaltstack; Miri has no signals
    fn a_connection_goes_to_the_worker_with_fewer_connections_whatever_it_runs() {
        let sched = MultiScheduler::new(2);
        sched.start();
        let release = Arc::new(AtomicBool::new(false));
        // Goroutines that wait: enough for both workers to run, then more on
        // worker 1 than worker 0 has connections.
        let held = || HeldTask {
            release: Arc::clone(&release),
        };
        for _ in 0..8 {
            sched.spawn(held());
        }
        while sched.inner.live_workers.load(Ordering::Relaxed) < 2 {
            std::thread::yield_now();
        }
        for _ in 0..40 {
            assert!(
                sched
                    .try_spawn_service_on(Service::Connections, 1, held())
                    .is_some()
            );
        }
        for _ in 0..20 {
            sched.count_placed(0, true);
        }
        let picked: Vec<_> = (0..64)
            .filter_map(|turn| sched.worker_for_connection(turn))
            .collect();
        for _ in 0..20 {
            sched.count_placed(0, false);
        }
        release.store(true, Ordering::Release);
        assert!(sched.wait_quiescent(Duration::from_secs(10)));
        sched.shutdown();
        assert_eq!(picked.len(), 64);
        // An even turn begins at worker 0 and is compared with either one.
        let on_the_busy_one = picked.iter().filter(|worker| **worker == 0).count();
        assert!(on_the_busy_one < 32, "{on_the_busy_one} of 64");
    }

    #[test]
    #[cfg_attr(miri, ignore)] // starts worker threads that sigaltstack; Miri has no signals
    fn exit_waits_for_a_serving_goroutine_only_once_no_connection_is_open() {
        let sched = MultiScheduler::new(1);
        sched.start();
        let release = Arc::new(AtomicBool::new(false));
        let held = HeldTask {
            release: Arc::clone(&release),
        };
        sched
            .try_spawn_service(Service::Connections, held)
            .expect("spawn");
        assert!(sched.wait_quiescent_with(Duration::ZERO, || true));
        assert!(!sched.wait_quiescent_with(Duration::ZERO, || false));
        release.store(true, Ordering::Release);
        assert!(sched.wait_quiescent_with(Duration::from_secs(10), || false));
        assert_eq!(sched.live_goroutines(), 0);
        sched.shutdown();
    }

    #[test]
    #[cfg_attr(miri, ignore)] // starts worker threads that sigaltstack; Miri has no signals
    fn park_unpark_round_trip() {
        let sched = MultiScheduler::new(2);
        sched.start();
        // Push a parked task directly.
        let task: SendTask = stamped(CountTask {
            counter: Arc::new(AtomicUsize::new(0)),
            budget: 1,
        });
        let gid = Gid(99);
        sched.park(gid, ParkReason::Other, 0, task);
        assert_eq!(sched.parked_count(), 1);
        assert_eq!(
            sched.parked_reason_counts(),
            ParkedReasonCounts {
                other: 1,
                ..ParkedReasonCounts::default()
            }
        );
        assert!(sched.unpark(gid));
        assert_eq!(sched.parked_count(), 0);
        assert_eq!(sched.parked_reason_counts(), ParkedReasonCounts::default());
        let _ = sched.run();
    }

    #[test]
    #[cfg_attr(miri, ignore)] // starts worker threads that sigaltstack; Miri has no signals
    fn park_wait_stats_accumulate_by_reason() {
        let sched = MultiScheduler::new(1);
        let task: SendTask = stamped(CountTask {
            counter: Arc::new(AtomicUsize::new(0)),
            budget: 1,
        });
        let gid = Gid(100);
        sched.park(gid, ParkReason::Sync, 0, task);
        // The wait is measured on the coarse clock, whose tick may be longer
        // than any fixed sleep, so the test waits for that clock to advance.
        let parked = crate::platform::coarse_now();
        while waited_since(parked) < Duration::from_millis(1) {
            crate::platform::sleep(Duration::from_micros(200));
        }
        assert!(sched.unpark(gid));
        assert!(
            sched.park_wait_stats().sync_micros >= 1_000,
            "parked synchronization wait was not accumulated"
        );
        sched.shutdown();
    }

    #[test]
    #[cfg_attr(miri, ignore)] // starts worker threads that sigaltstack; Miri has no signals
    fn execution_trace_records_park_and_unpark() {
        let sched = MultiScheduler::new(1);
        let task: SendTask = stamped(CountTask {
            counter: Arc::new(AtomicUsize::new(0)),
            budget: 1,
        });
        let gid = Gid(101);
        sched.start_execution_trace();
        sched.park(gid, ParkReason::Chan, 0, task);
        assert!(sched.unpark(gid));
        let trace = sched.finish_execution_trace();
        assert!(
            trace
                .iter()
                .any(|event| event.name == "park" && event.reason == Some(ParkReason::Chan))
        );
        assert!(
            trace
                .iter()
                .any(|event| event.name == "unpark" && event.gid == gid.as_u32())
        );
        sched.shutdown();
    }

    #[test]
    #[cfg_attr(miri, ignore)] // starts worker threads that sigaltstack; Miri has no signals
    fn unpark_after_home_worker_retired_still_runs_task() {
        let sched = MultiScheduler::new(4);
        sched.start();
        let counter = Arc::new(AtomicUsize::new(0));
        let task: SendTask = stamped(CountTask {
            counter: Arc::clone(&counter),
            budget: 1,
        });
        let gid = Gid(7);
        // Park with home = 3, then retire that worker before the
        // wake arrives - the exact interleaving `set_max_procs`
        // round-trips produce while a goroutine is parked.
        sched.park(gid, ParkReason::Io, 3, task);
        sched.set_worker_count(1);
        assert!(sched.unpark(gid));
        // The resurrected task must still run even though its home
        // worker is retired. Bounded condition-poll, same idiom as
        // the sched_global spawn tests.
        for _ in 0..400 {
            if counter.load(Ordering::Relaxed) == 1 {
                sched.shutdown();
                return;
            }
            crate::platform::sleep(Duration::from_millis(5));
        }
        panic!("unparked task stranded after its home worker retired");
    }

    /// Shutdown signals the bell's condition variable whether or not the watchdog rests for
    /// want of a worker, so a watchdog pausing between passes leaves at once.
    /// The waiter publishes `ready` while it holds the bell's lock, so the lock
    /// taken below is ours only once it waits; a missed signal would leave it
    /// to time out.
    #[test]
    #[cfg(not(miri))] // the watchdog pause is not built under Miri
    fn shutdown_signals_a_pausing_watchdog() {
        let sched = MultiScheduler::new(1);
        let shared = Arc::clone(&sched.inner);
        let ready = Arc::new(AtomicBool::new(false));
        let waiter = {
            let shared = Arc::clone(&shared);
            let ready = Arc::clone(&ready);
            thread::spawn(move || {
                let mut g = shared.bell.mu.lock();
                ready.store(true, Ordering::SeqCst);
                shared
                    .bell
                    .cv
                    .wait_for(&mut g, Duration::from_mins(1))
                    .timed_out()
            })
        };
        while !ready.load(Ordering::SeqCst) {
            thread::yield_now();
        }
        drop(shared.bell.mu.lock());
        sched.shutdown();
        assert!(
            !waiter.join().expect("waiter thread"),
            "shutdown left the watchdog waiting"
        );
    }

    /// A pause that starts after shutdown began returns at once.
    #[test]
    #[cfg(not(miri))] // the watchdog pause is not built under Miri
    fn the_watchdog_pause_ends_once_stopping() {
        let sched = MultiScheduler::new(1);
        sched.shutdown();
        assert!(pause_between_passes(&sched.inner));
    }

    #[test]
    #[cfg_attr(miri, ignore)] // starts worker threads that sigaltstack; Miri has no signals
    fn retiring_worker_does_not_strand_inbox_tasks() {
        let sched = MultiScheduler::new(2);
        sched.start();
        sched.grow_pool();
        let counter = Arc::new(AtomicUsize::new(0));
        let task: SendTask = stamped(CountTask {
            counter: Arc::clone(&counter),
            budget: 1,
        });
        // Push directly into worker 1's inbox, then retire it before
        // it necessarily noticed the push - the task must migrate to
        // a surviving worker instead of dying with the slot.
        {
            let workers = sched.inner.workers.lock();
            workers[1].inbox.push(task);
        }
        sched.set_worker_count(1);
        for _ in 0..400 {
            if counter.load(Ordering::Relaxed) == 1 {
                sched.shutdown();
                return;
            }
            crate::platform::sleep(Duration::from_millis(5));
        }
        panic!("inbox task stranded on retired worker");
    }

    /// Workers start as goroutines call for them: one at start, another for
    /// each goroutine placed while every started worker has one, and never
    /// past the bound.
    #[test]
    #[cfg_attr(miri, ignore)] // starts worker threads that sigaltstack; Miri has no signals
    fn workers_start_as_goroutines_call_for_them() {
        let sched = MultiScheduler::new(3);
        sched.start();
        assert_eq!(sched.inner.live_workers.load(Ordering::Acquire), 1);
        let release = Arc::new(AtomicBool::new(false));
        for _ in 0..5 {
            let release = Arc::clone(&release);
            sched.spawn(CoroTask(gossamer_coro::Goroutine::new(Box::new(
                move || {
                    while !release.load(Ordering::Acquire) {
                        let _ = crate::preempt::gos_rt_preempt_check_and_yield();
                        std::hint::spin_loop();
                    }
                },
            ))));
        }
        assert_eq!(sched.inner.live_workers.load(Ordering::Acquire), 3);
        release.store(true, Ordering::Release);
        sched.wait_until_idle();
        assert!(sched.shutdown_and_join_idle());
    }

    /// The retirement window the pool tests run with.
    const TEST_RETIRE_WINDOW_MICROS: u64 = 100_000;

    /// Blocks until `live_workers` reads `n`. Retirement notifies the idle
    /// waiters, so the bounded wait is only a guard against a missed wake.
    fn wait_for_live_workers(sched: &MultiScheduler, n: usize) {
        let mut g = sched.inner.idle_mu.lock();
        let _waiting = IdleWaiter::enter(&sched.inner);
        while sched.inner.live_workers.load(Ordering::Acquire) != n {
            sched
                .inner
                .idle_cv
                .wait_for(&mut g, Duration::from_millis(200));
        }
    }

    /// A goroutine that yields until its flag is set.
    fn spinner(release: &Arc<AtomicBool>) -> CoroTask {
        let release = Arc::clone(release);
        CoroTask(gossamer_coro::Goroutine::new(Box::new(move || {
            while !release.load(Ordering::Acquire) {
                let _ = crate::preempt::gos_rt_preempt_check_and_yield();
                std::hint::spin_loop();
            }
        })))
    }

    /// Workers that leave out of order free only their slots, so every worker
    /// still running is in the table that shutdown wakes.
    #[test]
    #[cfg_attr(miri, ignore)] // starts worker threads that sigaltstack; Miri has no signals
    fn a_growing_pool_replaces_no_worker_in_use() {
        const WORKERS: usize = 4;
        let sched = MultiScheduler::new(WORKERS);
        sched.start();
        let running: Arc<[AtomicBool; WORKERS]> = Arc::default();
        let release: Arc<[AtomicBool; WORKERS]> = Arc::default();
        for started in 1..=WORKERS {
            let (entered, leave) = (Arc::clone(&running), Arc::clone(&release));
            sched.spawn(CoroTask(gossamer_coro::Goroutine::new(Box::new(
                move || {
                    let index = current_worker_index().expect("on a worker");
                    entered[index].store(true, Ordering::Release);
                    while !leave[index].load(Ordering::Acquire) {
                        thread::yield_now();
                    }
                },
            ))));
            while running.iter().filter(|r| r.load(Ordering::Acquire)).count() < started {
                thread::yield_now();
            }
        }
        sched.set_worker_count(2);
        release[2].store(true, Ordering::Release);
        wait_for_live_workers(&sched, 3);
        sched.set_worker_count(WORKERS);
        let live = sched.inner.live_workers.load(Ordering::Acquire);
        release[3].store(true, Ordering::Release);
        wait_for_live_workers(&sched, live - 1);
        sched.set_worker_count(WORKERS);
        for flag in release.iter() {
            flag.store(true, Ordering::Release);
        }
        sched.wait_until_idle();
        let in_use = sched
            .inner
            .workers
            .lock()
            .iter()
            .filter(|slot| !slot.retired.load(Ordering::Acquire))
            .count();
        assert_eq!(in_use, sched.inner.live_workers.load(Ordering::Acquire));
        assert!(sched.shutdown_and_join_idle());
    }

    #[test]
    #[cfg_attr(miri, ignore)] // starts worker threads that sigaltstack; Miri has no signals
    fn idle_workers_retire_down_to_one() {
        let sched = MultiScheduler::new(3);
        // Long next to the moment a new worker takes the goroutine it was
        // started for, short next to the test.
        sched
            .inner
            .idle_retire_micros
            .store(TEST_RETIRE_WINDOW_MICROS, Ordering::Release);
        sched.start();
        let release = Arc::new(AtomicBool::new(false));
        for _ in 0..5 {
            sched.spawn(spinner(&release));
        }
        assert_eq!(sched.inner.live_workers.load(Ordering::Acquire), 3);
        release.store(true, Ordering::Release);
        // Every goroutine finishes before the pool is read: a worker still
        // running one keeps its place, and the next spawn would grow past it.
        sched.wait_until_idle();
        wait_for_live_workers(&sched, 1);
        assert_eq!(sched.inner.demand.load(Ordering::Acquire), 1);
        // The watchdog joins the retired workers' threads, with no later growth
        // to do it, until only its own and the last worker's are left.
        while sched.inner.threads.lock().len() + sched.inner.leaving.lock().len() > 2 {
            thread::yield_now();
        }
        // The pool grows again for new work.
        let again = Arc::new(AtomicBool::new(false));
        sched.spawn(spinner(&again));
        sched.spawn(spinner(&again));
        assert_eq!(sched.inner.live_workers.load(Ordering::Acquire), 2);
        again.store(true, Ordering::Release);
        sched.wait_until_idle();
        wait_for_live_workers(&sched, 1);
        assert!(sched.shutdown_and_join_idle());
    }

    #[test]
    #[cfg_attr(miri, ignore)] // starts worker threads that sigaltstack; Miri has no signals
    fn a_worker_with_a_homed_goroutine_keeps_the_pool() {
        let sched = MultiScheduler::new(2);
        // Long next to the moment a new worker takes the goroutine it was
        // started for, short next to the test.
        sched
            .inner
            .idle_retire_micros
            .store(TEST_RETIRE_WINDOW_MICROS, Ordering::Release);
        sched.start();
        let first = Arc::new(AtomicBool::new(false));
        let second = Arc::new(AtomicBool::new(false));
        sched.spawn(spinner(&first));
        sched.spawn(spinner(&second));
        assert_eq!(sched.inner.live_workers.load(Ordering::Acquire), 2);
        // Worker 0 goes idle, but the top worker still runs a goroutine of
        // its own, and only the top worker may retire.
        first.store(true, Ordering::Release);
        let low = Arc::clone(&sched.inner.workers.lock()[0]);
        {
            let mut g = sched.inner.idle_mu.lock();
            let _waiting = IdleWaiter::enter(&sched.inner);
            while low.homed.load(Ordering::Acquire) != 0 || !low.parked.load(Ordering::Acquire) {
                sched
                    .inner
                    .idle_cv
                    .wait_for(&mut g, Duration::from_millis(200));
            }
        }
        assert_eq!(sched.inner.live_workers.load(Ordering::Acquire), 2);
        second.store(true, Ordering::Release);
        wait_for_live_workers(&sched, 1);
        assert!(sched.shutdown_and_join_idle());
    }

    #[test]
    #[cfg(not(miri))] // `nothing_to_watch` is not built under Miri
    fn a_parked_pool_leaves_the_watchdog_nothing_to_watch() {
        let sched = MultiScheduler::new(2);
        let slot = parked_slot(&sched);
        let _other = parked_slot(&sched);
        assert!(sched.inner.nothing_to_watch());
        // A worker that runs again is something to watch only where no slice
        // timer times it.
        slot.parked.store(false, Ordering::SeqCst);
        assert_eq!(
            sched.inner.nothing_to_watch(),
            crate::preempt::cpu_time_slices()
        );
        // A worker inside a blocking call is always something to watch.
        slot.syscall_pass.store(1, Ordering::SeqCst);
        assert!(!sched.inner.nothing_to_watch());
    }

    #[test]
    #[cfg(not(miri))] // `rest_bound` is not built under Miri
    fn a_running_worker_keeps_the_allocator_purge_on_a_window() {
        let sched = MultiScheduler::new(1);
        let slot = parked_slot(&sched);
        let window = Duration::from_secs(1);
        assert_eq!(rest_bound(&sched.inner, None, window), None);
        slot.parked.store(false, Ordering::SeqCst);
        assert_eq!(rest_bound(&sched.inner, None, window), Some(window));
        assert_eq!(rest_bound(&sched.inner, None, Duration::ZERO), None);
        let due = Duration::from_millis(5);
        assert_eq!(rest_bound(&sched.inner, Some(due), window), Some(due));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn set_worker_count_grows_pool() {
        let sched = MultiScheduler::new(1);
        sched.start();
        sched.set_worker_count(4);
        assert_eq!(sched.worker_count(), 4);
        let _ = sched.run();
    }
}

#[cfg(test)]
#[test]
#[cfg_attr(miri, ignore)]
fn idle_shutdown_joins_workers() {
    let sched = MultiScheduler::new(2);
    sched.start();
    assert!(!sched.inner.threads.lock().is_empty());
    assert!(sched.shutdown_and_join_idle());
    assert_eq!(sched.inner.live_workers.load(Ordering::Acquire), 0);
    assert!(sched.inner.threads.lock().is_empty());
    assert!(sched.inner.workers.lock().is_empty());
}
