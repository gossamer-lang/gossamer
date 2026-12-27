//! Socket readiness and sleep timers for goroutines, delivered on the worker
//! thread that runs the goroutine waiting for them.
//!
//! A goroutine stays on the worker it first ran on, so each worker index owns
//! a `Poller`: the sockets its goroutines registered, and the timers they
//! sleep on. A worker with nothing to run blocks in its own poller instead of
//! on a condition variable, and readiness it reads there makes its own
//! goroutines runnable with no other thread involved. A busy worker takes a
//! non-blocking pass every few dozen steps, the scheduler's watchdog drives
//! the poller of an index no worker occupies, and code outside the scheduler
//! gets a poller driven by a thread of its own.
//!
//! A socket is registered once, edge-triggered, for both directions, and owns
//! a [`PollDesc`] holding one waiter word per direction. A goroutine whose read
//! or write would block parks with its gid in that word; the pass that sees the
//! readiness swaps the word to `READY` and unparks whoever was there. An HTTP
//! connection between requests rests in its `PollDesc` itself, with no
//! goroutine waiting (`RestingPlace`).
//!
//! I/O deadlines are swept together, once the earliest has passed: a deadline
//! bounds a stalled peer, where seconds matter and a few milliseconds of slack
//! do not.

use std::cell::UnsafeCell;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::io;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use parking_lot::Mutex;

use crate::c_abi::http_conns::{Desk, Open};
use crate::platform::Instant;
use crate::sched::{Gid, ParkReason};

/// No goroutine waits and no readiness is pending.
const EMPTY: u64 = 0;
/// Readiness arrived with nobody waiting; the next wait returns at once.
const READY: u64 = 1;
/// The connection in [`PollDesc::resting`] waits, with no goroutine.
const RESTING: u64 = 2;
/// A waiting goroutine is stored as its gid plus this offset.
const WAITER: u64 = 3;

/// The shortest time between two checks of the I/O deadlines.
const SWEEP: Duration = Duration::from_millis(10);

/// Token reserved for a poller's own waker.
const WAKER_TOKEN: mio::Token = mio::Token(usize::MAX);

/// A direction a goroutine waits on a socket for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// The socket has bytes to read, or its peer closed it.
    Read,
    /// The socket has room to write, or it failed.
    Write,
}

/// Readiness state of one registered socket.
#[derive(Debug, Default)]
pub struct PollDesc {
    read: AtomicU64,
    write: AtomicU64,
    /// Nanoseconds past [`epoch`] at which a parked reader is woken, or 0.
    read_deadline: AtomicU64,
    /// Nanoseconds past [`epoch`] at which a parked writer is woken, or 0.
    write_deadline: AtomicU64,
    /// Interrupts delivered by an [`Interrupter`], counted so a wait that
    /// read the count before checking its condition sees one that landed
    /// before it parked.
    interrupts: AtomicU64,
    /// The connection that waits here for its next request.
    ///
    /// Whoever moves `read` out of `RESTING` owns this place until it stores
    /// `read` again. While `read` is not `RESTING`, the goroutine serving the
    /// connection does.
    resting: UnsafeCell<Option<Open>>,
}

// SAFETY: `read` passes `resting`, whose connection is `Send`, from one thread
// to the next, so no two reach it at once. The other fields are atomics.
unsafe impl Sync for PollDesc {}

impl PollDesc {
    /// Records that the socket can be read from, answering the connection that
    /// rested here until now, if one did.
    fn notify_reader(&self, woken: &mut Vec<u32>) -> Option<Open> {
        let previous = self.read.swap(READY, Ordering::AcqRel);
        if previous == RESTING {
            // SAFETY: the swap took `read` out of `RESTING`.
            return unsafe { self.wake_resting() };
        }
        push_waiter(previous, woken);
        None
    }

    /// Records that the socket can be written to.
    fn notify_writer(&self, woken: &mut Vec<u32>) {
        // Every event of a socket reports its room to write as well. Room a
        // waiter has yet to use needs no second record: one that uses it now
        // writes after this event.
        if self.write.load(Ordering::Acquire) != READY {
            push_waiter(self.write.swap(READY, Ordering::AcqRel), woken);
        }
    }

    /// Takes the connection resting here, for a desk.
    ///
    /// # Safety
    ///
    /// The caller took `read` out of `RESTING`.
    unsafe fn wake_resting(&self) -> Option<Open> {
        // SAFETY: the place is the caller's until `read` is stored below.
        let resting = unsafe { (*self.resting.get()).take() };
        self.read_deadline.store(0, Ordering::Release);
        // The connection reads before it waits again, so it needs no word of
        // the readiness that woke it.
        self.read.store(EMPTY, Ordering::Release);
        resting
    }

    fn slots(&self, direction: Direction) -> (&AtomicU64, &AtomicU64) {
        match direction {
            Direction::Read => (&self.read, &self.read_deadline),
            Direction::Write => (&self.write, &self.write_deadline),
        }
    }
}

/// The kernel poll handle and its event buffer, held by whichever thread is
/// taking a pass.
struct Driver {
    poll: mio::Poll,
    events: mio::Events,
    /// The connections a pass found ready, put on the desk together.
    arrived: Vec<Open>,
}

/// Registered sockets and sleep timers for one worker index, or for the
/// threads outside the scheduler.
pub(crate) struct Poller {
    driver: Mutex<Driver>,
    registry: mio::Registry,
    waker: mio::Waker,
    descs: Mutex<Slab>,
    timers: Mutex<Timers>,
    /// The latest moment, in nanoseconds past [`epoch`], a pass has fired the
    /// due timers of: every timer up to it has left `timers`.
    fired_through: AtomicU64,
    /// Deadline, in nanoseconds past [`epoch`], a blocked pass sleeps until,
    /// or 0 while no pass is blocked.
    sleeping_until: AtomicU64,
    /// Whether a wait may carry an I/O deadline; the sweep is skipped while
    /// clear. A wait sets it and the sweep clears it, never counting, so the
    /// waits of every core never write one line between them.
    deadlines_armed: AtomicBool,
    /// When the next deadline sweep is due, in nanoseconds past [`epoch`]: no
    /// later than the earliest deadline, or `u64::MAX` when none is known.
    next_sweep: AtomicU64,
    /// The worker index this poller belongs to, or `None` for the one the
    /// threads outside the scheduler share.
    index: Option<usize>,
    /// The connections this poller found ready, and who serves them.
    desk: Desk,
}

/// Names one pending timer of a poller: its deadline, and a number that tells
/// apart the timers due at the same moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct TimerKey {
    at: u64,
    seq: u32,
}

/// One sleeping goroutine. A server can have one per request it is answering,
/// so an entry is kept to two words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Timer {
    key: TimerKey,
    gid: u32,
}

/// A poller's pending timers.
#[derive(Default)]
struct Timers {
    heap: BinaryHeap<Reverse<Timer>>,
    next_seq: u32,
    /// Entries in `heap` whose goroutine woke before the deadline, which wake
    /// nothing.
    withdrawn: HashSet<TimerKey>,
    /// For the deadline of a [`Registration::park_until_ready`], the waiter
    /// word the goroutine parked in. The deadline wakes it only by taking
    /// that word, as readiness does, so exactly one of them unparks it.
    claims: HashMap<TimerKey, SlotClaim>,
}

/// A parked waiter word: the descriptor, the direction, and the value the
/// waiter stored.
struct SlotClaim {
    desc: Arc<PollDesc>,
    direction: Direction,
    waiter: u64,
}

impl SlotClaim {
    /// Takes the word back from the waiter, answering whether it was still
    /// there (and so whether the caller owes the unpark).
    fn take(&self) -> bool {
        let (slot, _) = self.desc.slots(self.direction);
        slot.compare_exchange(self.waiter, EMPTY, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

#[derive(Default)]
struct Slab {
    entries: Vec<Option<Arc<PollDesc>>>,
    free: Vec<usize>,
}

impl Slab {
    fn insert(&mut self, desc: Arc<PollDesc>) -> usize {
        if let Some(index) = self.free.pop() {
            self.entries[index] = Some(desc);
            index
        } else {
            self.entries.push(Some(desc));
            self.entries.len() - 1
        }
    }

    fn remove(&mut self, index: usize) {
        if let Some(entry) = self.entries.get_mut(index)
            && entry.take().is_some()
        {
            self.free.push(index);
        }
    }
}

fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

fn nanos_at(at: Instant) -> u64 {
    // Zero means "no deadline", so a deadline at the epoch itself reads as 1.
    u64::try_from(at.saturating_duration_since(epoch()).as_nanos())
        .unwrap_or(u64::MAX)
        .max(1)
}

impl Poller {
    fn new(index: Option<usize>) -> io::Result<Self> {
        let poll = mio::Poll::new()?;
        let registry = poll.registry().try_clone()?;
        let waker = mio::Waker::new(poll.registry(), WAKER_TOKEN)?;
        let _ = epoch();
        Ok(Self {
            driver: Mutex::new(Driver {
                poll,
                events: mio::Events::with_capacity(256),
                arrived: Vec::new(),
            }),
            registry,
            waker,
            descs: Mutex::new(Slab::default()),
            timers: Mutex::new(Timers::default()),
            fired_through: AtomicU64::new(0),
            sleeping_until: AtomicU64::new(0),
            deadlines_armed: AtomicBool::new(false),
            next_sweep: AtomicU64::new(u64::MAX),
            index,
            desk: Desk::new(index),
        })
    }

    /// The connections this poller found ready.
    pub(crate) fn desk(&self) -> &Desk {
        &self.desk
    }

    /// Makes what a pass found ready runnable: the goroutines in `woken`,
    /// which is left empty, and one to serve the connections on the desk.
    pub(crate) fn deliver(&'static self, woken: &mut Vec<u32>) {
        crate::sched_global::unpark_all(woken);
        self.desk.call_server();
    }

    /// Ends a blocked pass early, or makes the next one return at once.
    pub(crate) fn wake(&self) {
        let _ = self.waker.wake();
    }

    /// Whether a live timer or a registered descriptor still waits here.
    #[cfg(not(miri))]
    pub(crate) fn holds_waiters(&self) -> bool {
        let timers = self.timers.lock();
        timers.heap.len() > timers.withdrawn.len()
            || self.descs.lock().entries.iter().any(Option::is_some)
    }

    /// Takes one pass: fires the timers and deadlines due at `now`, the
    /// current time, then waits for socket readiness up to `max_wait` (`None`
    /// for as long as nothing is due), pushing the gids that became runnable
    /// onto `woken`. The caller passes them to [`Poller::deliver`].
    ///
    /// Answers when the pass ended, or `None`, having done nothing, while
    /// another thread holds the pass.
    pub(crate) fn turn(
        &self,
        now: Instant,
        max_wait: Option<Duration>,
        woken: &mut Vec<u32>,
    ) -> Option<Instant> {
        let mut driver = self.driver.try_lock()?;
        let now = nanos_at(now);
        self.fire_due(now, woken);
        let nothing_due = woken.is_empty() && self.desk.waiting() == 0;
        let timeout = if nothing_due && max_wait != Some(Duration::ZERO) {
            let wake_at = self.next_due();
            self.sleeping_until.store(wake_at, Ordering::Release);
            // A timer or a deadline added between reading them and publishing
            // the store above saw no sleeping pass and did not wake this one;
            // look once more now that it is published. The fence pairs with
            // the one in `sweep_by`.
            std::sync::atomic::fence(Ordering::SeqCst);
            let wake_at = wake_at.min(self.next_due());
            let until_due =
                (wake_at != u64::MAX).then(|| Duration::from_nanos(wake_at.saturating_sub(now)));
            match (max_wait, until_due) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            }
        } else {
            Some(Duration::ZERO)
        };
        let Driver {
            poll,
            events,
            arrived,
        } = &mut *driver;
        // An interrupted or refused poll delivers nothing; the next pass
        // polls again.
        let polled = poll.poll(events, timeout).is_ok();
        self.sleeping_until.store(0, Ordering::Release);
        if polled {
            let descs = self.descs.lock();
            for event in events.iter() {
                if event.token() == WAKER_TOKEN {
                    continue;
                }
                let Some(Some(desc)) = descs.entries.get(event.token().0) else {
                    continue;
                };
                let failed = event.is_error();
                if failed || event.is_readable() || event.is_read_closed() {
                    arrived.extend(desc.notify_reader(woken));
                }
                if failed || event.is_writable() || event.is_write_closed() {
                    desc.notify_writer(woken);
                }
            }
            drop(descs);
            self.desk.arrive_all(arrived);
        }
        drop(driver);
        let ended = Instant::now();
        self.fire_due(nanos_at(ended), woken);
        Some(ended)
    }

    /// The earliest moment a timer or a deadline sweep is due.
    fn next_due(&self) -> u64 {
        let next_timer = self
            .timers
            .lock()
            .heap
            .peek()
            .map_or(u64::MAX, |Reverse(t)| t.key.at);
        if self.deadlines_armed.load(Ordering::Acquire) {
            next_timer.min(self.next_sweep.load(Ordering::Acquire))
        } else {
            next_timer
        }
    }

    fn fire_due(&self, now: u64, woken: &mut Vec<u32>) {
        {
            let mut timers = self.timers.lock();
            while timers.heap.peek().is_some_and(|Reverse(t)| t.key.at <= now) {
                let Some(Reverse(Timer { key, gid })) = timers.heap.pop() else {
                    break;
                };
                if !timers.withdrawn.is_empty() && timers.withdrawn.remove(&key) {
                    continue;
                }
                let claim = if timers.claims.is_empty() {
                    None
                } else {
                    timers.claims.remove(&key)
                };
                if claim.is_none_or(|claim| claim.take()) {
                    woken.push(gid);
                }
            }
            // Written under the lock, once every timer it covers is gone.
            if now > self.fired_through.load(Ordering::Relaxed) {
                self.fired_through.store(now, Ordering::Release);
            }
        }
        if !self.deadlines_armed.load(Ordering::Acquire)
            || now < self.next_sweep.load(Ordering::Acquire)
        {
            return;
        }
        self.next_sweep.store(u64::MAX, Ordering::Release);
        // Cleared before the scan, with a fence that pairs with the one in
        // `arm_deadline`: a deadline set after this scan reads it finds the
        // flag clear and sets it again.
        self.deadlines_armed.store(false, Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::SeqCst);
        let mut earliest = u64::MAX;
        let descs = self.descs.lock();
        for desc in descs.entries.iter().flatten() {
            for (slot, deadline) in [
                (&desc.read, &desc.read_deadline),
                (&desc.write, &desc.write_deadline),
            ] {
                // Read first, and before the deadline: a connection rests
                // with its deadline already stored.
                let waiter = slot.load(Ordering::SeqCst);
                let at = deadline.load(Ordering::Acquire);
                if at == 0 {
                    continue;
                }
                if at <= now
                    && waiter >= RESTING
                    && slot
                        .compare_exchange(waiter, EMPTY, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    if waiter == RESTING {
                        // SAFETY: the exchange took the word out of `RESTING`.
                        if let Some(open) = unsafe { desc.wake_resting() } {
                            self.desk.arrive(open);
                        }
                    } else {
                        push_waiter(waiter, woken);
                    }
                } else {
                    earliest = earliest.min(at);
                }
            }
        }
        if earliest != u64::MAX {
            let next = earliest.max(now + SWEEP.as_nanos() as u64);
            self.next_sweep.fetch_min(next, Ordering::AcqRel);
            self.deadlines_armed.store(true, Ordering::Release);
        }
    }

    /// Adds a timer that wakes `gid` at `at`, ending a blocked pass that would
    /// sleep past it; a pass not blocked reads the heap before it next blocks.
    fn push_timer(&self, at: u64, gid: Gid, claim: Option<SlotClaim>) -> TimerKey {
        let key = {
            let mut timers = self.timers.lock();
            // A pass that reached `at` first has fired what was due by then,
            // so the timer is due just after it: `withdraw_timer` reads a
            // deadline that is not later as fired.
            let at = at.max(self.fired_through.load(Ordering::Relaxed) + 1);
            let key = TimerKey {
                at,
                seq: timers.next_seq,
            };
            timers.next_seq = timers.next_seq.wrapping_add(1);
            timers.heap.push(Reverse(Timer {
                key,
                gid: gid.as_u32(),
            }));
            if let Some(claim) = claim {
                timers.claims.insert(key, claim);
            }
            key
        };
        let sleeping_until = self.sleeping_until.load(Ordering::Acquire);
        if sleeping_until != 0 && key.at < sleeping_until {
            self.wake();
        }
        key
    }

    /// Withdraws a timer when it has not fired, for a goroutine that may have
    /// woken before its deadline.
    ///
    /// The entry stays in the heap, inert; once withdrawn entries are half the
    /// heap they are dropped together, so a wait that often ends early holds
    /// no more memory than the waits still pending.
    // The check is inlined and the rest is not: a goroutine woken by its timer
    // then opens no further stack frame on a stack long out of the caches.
    #[inline]
    fn withdraw_timer(&self, key: TimerKey) {
        if key.at > self.fired_through.load(Ordering::Acquire) {
            self.withdraw_pending(key);
        }
    }

    /// The part of [`Self::withdraw_timer`] for a timer that had not fired.
    #[cold]
    #[inline(never)]
    fn withdraw_pending(&self, key: TimerKey) {
        let mut timers = self.timers.lock();
        if key.at <= self.fired_through.load(Ordering::Relaxed) {
            return;
        }
        let Timers {
            heap,
            withdrawn,
            claims,
            ..
        } = &mut *timers;
        claims.remove(&key);
        withdrawn.insert(key);
        if withdrawn.len() * 2 > heap.len() {
            heap.retain(|Reverse(t)| !withdrawn.contains(&t.key));
            withdrawn.clear();
        }
    }

    /// Makes sure a sweep runs once the deadline `at`, which the caller just
    /// stored, has passed.
    fn arm_deadline(&self, at: u64) {
        // Pairs with the fence in `fire_due`: either the sweep clearing the
        // flag reads the deadline just stored, or this reads the flag clear.
        std::sync::atomic::fence(Ordering::SeqCst);
        self.arm_published(at);
    }

    /// [`Self::arm_deadline`] for a deadline published by a `SeqCst` exchange
    /// of its waiter word, which orders it before this as a fence would.
    #[inline]
    fn arm_published(&self, at: u64) {
        // Most deadlines are a fixed time away, so they come after the
        // earliest and nothing is written.
        if !self.deadlines_armed.load(Ordering::SeqCst)
            || at < self.next_sweep.load(Ordering::Relaxed)
        {
            self.sweep_by(at);
        }
    }

    /// Moves the next sweep up to `at`, ending a blocked pass that would sleep
    /// past it.
    #[cold]
    fn sweep_by(&self, at: u64) {
        self.next_sweep.fetch_min(at, Ordering::AcqRel);
        self.deadlines_armed.store(true, Ordering::Release);
        // Pairs with the fence in `turn`: either the pass about to block reads
        // the sweep just set, or this reads that it blocks.
        std::sync::atomic::fence(Ordering::SeqCst);
        let sleeping_until = self.sleeping_until.load(Ordering::Acquire);
        if sleeping_until != 0 && at < sleeping_until {
            self.wake();
        }
    }
}

/// Adds the goroutine a waiter word named, if it named one, to `woken`.
fn push_waiter(previous: u64, woken: &mut Vec<u32>) {
    if previous >= WAITER {
        woken.push(u32::try_from(previous - WAITER).unwrap_or(u32::MAX));
    }
}

/// A worker index's poller, created the first time it is needed, or why it
/// could not be.
type PollerSlot = OnceLock<Result<Poller, String>>;

/// One slot per worker index the scheduler can reach, each filled the first
/// time a goroutine on that worker registers a socket or sleeps.
fn worker_pollers() -> &'static [PollerSlot] {
    static POLLERS: OnceLock<Box<[PollerSlot]>> = OnceLock::new();
    POLLERS.get_or_init(|| {
        (0..crate::sched::MultiScheduler::worker_count_cap())
            .map(|_| OnceLock::new())
            .collect()
    })
}

/// The poller of worker `index`, if one of its goroutines has needed it.
pub(crate) fn worker_poller(index: usize) -> Option<&'static Poller> {
    worker_pollers().get(index)?.get()?.as_ref().ok()
}

/// Every worker index that has a poller, for the watchdog's pass over the
/// ones no worker occupies.
// Miri runs without the watchdog, so only the tests need this there.
#[cfg(any(test, not(miri)))]
pub(crate) fn worker_poller_indices() -> impl Iterator<Item = (usize, &'static Poller)> {
    worker_pollers()
        .iter()
        .enumerate()
        .filter_map(|(index, cell)| Some((index, cell.get()?.as_ref().ok()?)))
}

/// The poller shared by threads outside the scheduler, driven by a thread of
/// its own that it starts the first time it is needed.
fn thread_poller() -> io::Result<&'static Poller> {
    static POLLER: OnceLock<Result<&'static Poller, String>> = OnceLock::new();
    let state = POLLER.get_or_init(|| {
        let poller: &'static Poller =
            Box::leak(Box::new(Poller::new(None).map_err(|e| e.to_string())?));
        std::thread::Builder::new()
            .name("gos-netpoll".to_string())
            .spawn(move || {
                let mut woken = Vec::with_capacity(64);
                loop {
                    poller.turn(Instant::now(), None, &mut woken);
                    poller.deliver(&mut woken);
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(poller)
    });
    state
        .as_ref()
        .copied()
        .map_err(|e| io::Error::other(e.clone()))
}

/// The poller for the calling thread: its worker's, or the shared one.
fn current_poller() -> io::Result<&'static Poller> {
    let Some(index) = crate::sched::multi::current_worker_index() else {
        return thread_poller();
    };
    let Some(cell) = worker_pollers().get(index) else {
        return thread_poller();
    };
    cell.get_or_init(|| Poller::new(Some(index)).map_err(|e| e.to_string()))
        .as_ref()
        .map_err(|e| io::Error::other(e.clone()))
}

/// A socket registered for readiness for as long as this lives.
pub struct Registration {
    desc: Arc<PollDesc>,
    /// The slot this holds in its poller's table, `None` when no poller reads
    /// the socket. A slot given back can be another socket's at once.
    token: Option<usize>,
    poller: &'static Poller,
}

/// The size of a registered socket's entry with its poller.
pub(crate) const POLL_ENTRY_BYTES: usize = size_of::<PollDesc>() + 2 * size_of::<usize>();

impl Registration {
    /// The memory of the socket's entry with its poller.
    pub(crate) fn entry_memory(&self) -> std::ops::Range<usize> {
        crate::c_abi::http_server::shared_memory(&self.desc)
    }

    /// Registers `source` for readiness in both directions with the calling
    /// worker's poller.
    pub fn new(source: &mut impl mio::event::Source) -> io::Result<Self> {
        let poller = current_poller()?;
        let desc = Arc::new(PollDesc::default());
        let token = Self::register(poller, source, &desc)?;
        Ok(Self {
            desc,
            token: Some(token),
            poller,
        })
    }

    fn register(
        poller: &Poller,
        source: &mut impl mio::event::Source,
        desc: &Arc<PollDesc>,
    ) -> io::Result<usize> {
        let token = poller.descs.lock().insert(Arc::clone(desc));
        if let Err(e) = poller.registry.register(
            source,
            mio::Token(token),
            mio::Interest::READABLE | mio::Interest::WRITABLE,
        ) {
            poller.descs.lock().remove(token);
            return Err(e);
        }
        Ok(token)
    }

    /// Moves `source` to the calling worker's poller when its goroutine now
    /// runs on another worker than the one that registered it, so its
    /// readiness is read where the goroutine waits for it. After an error no
    /// poller reports readiness of `source`, so it must not be waited for.
    pub fn follow(&mut self, source: &mut impl mio::event::Source) -> io::Result<()> {
        let Some(index) = crate::sched::multi::current_worker_index() else {
            return Ok(());
        };
        if self.token.is_some() && self.poller.index == Some(index) {
            return Ok(());
        }
        let poller = current_poller()?;
        self.leave(source);
        // The descriptor moves whole, so a readiness recorded before the move
        // is still there for the next wait; registering reports a socket that
        // is already ready again.
        self.token = Some(Self::register(poller, source, &self.desc)?);
        self.poller = poller;
        Ok(())
    }

    /// Where the HTTP connection that holds this can wait with no goroutine.
    pub(crate) fn resting_place(&self) -> RestingPlace {
        RestingPlace {
            desc: NonNull::from(&*self.desc),
            poller: self.poller,
        }
    }

    /// Stops readiness of `source` being read, until [`Self::resume`]. The
    /// goroutine can still park here for a deadline or an [`Interrupter`].
    #[cfg(target_os = "linux")]
    pub(crate) fn suspend(&self, source: &mut impl mio::event::Source) -> io::Result<()> {
        self.poller.registry.deregister(source)
    }

    /// Reads readiness of `source` again. One that is ready is reported.
    #[cfg(target_os = "linux")]
    pub(crate) fn resume(&self, source: &mut impl mio::event::Source) -> io::Result<()> {
        let token = self.token.ok_or(io::ErrorKind::NotConnected)?;
        self.poller.registry.register(
            source,
            mio::Token(token),
            mio::Interest::READABLE | mio::Interest::WRITABLE,
        )
    }

    /// Removes `source`, which must be the one this was made for.
    pub fn deregister(mut self, source: &mut impl mio::event::Source) {
        self.leave(source);
    }

    /// Ends the poller's reading of `source` and gives the slot back.
    fn leave(&mut self, source: &mut impl mio::event::Source) {
        if let Some(token) = self.token.take() {
            let _ = self.poller.registry.deregister(source);
            self.poller.descs.lock().remove(token);
        }
    }

    /// Parks the calling goroutine until the socket is ready in `direction`
    /// or `deadline` passes. Answers `false` only when the deadline passed.
    ///
    /// A readiness that arrived since the last wait is taken at once. The
    /// caller retries its transfer after every return: an edge that lands
    /// between that retry and the next wait is kept in the waiter word, so
    /// none is lost.
    #[must_use]
    pub fn wait(&self, direction: Direction, deadline: Option<Instant>) -> bool {
        let (slot, deadline_slot) = self.desc.slots(direction);
        if slot
            .compare_exchange(READY, EMPTY, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return true;
        }
        if let Some(at) = deadline {
            if crate::platform::is_past(at) {
                return false;
            }
            let at = nanos_at(at);
            deadline_slot.store(at, Ordering::Release);
            self.poller.arm_deadline(at);
        }
        park_waiter(self.poller, ParkReason::Io, |parker| {
            let me = u64::from(parker.gid.as_u32()) + WAITER;
            if slot
                .compare_exchange(EMPTY, me, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                // Readiness arrived since the check above: stay runnable.
                slot.store(EMPTY, Ordering::Release);
                crate::sched_global::unpark(parker.gid);
            }
        });
        slot.store(EMPTY, Ordering::Release);
        if deadline.is_some() {
            deadline_slot.store(0, Ordering::Release);
        }
        deadline.is_none_or(|at| !crate::platform::is_past(at))
    }
}

/// Where a connection waits for its next request with no goroutine: its
/// socket's entry with the poller that reads the socket's readiness.
pub(crate) struct RestingPlace {
    /// Held by the connection it was made for.
    desc: NonNull<PollDesc>,
    poller: &'static Poller,
}

/// Why a connection did not stay in its [`RestingPlace`].
pub(crate) enum Awake {
    /// Something arrived since it last read.
    Ready(Open),
    /// The time it may wait had already passed, and the connection is closed.
    TimedOut,
}

impl RestingPlace {
    /// The desk the connection is put on once it can be read from.
    pub(crate) fn desk(&self) -> &'static Desk {
        &self.poller.desk
    }

    /// Leaves `open` here until its socket can be read from or `deadline`
    /// passes, which both put it on the desk.
    ///
    /// # Safety
    ///
    /// `open` is the connection this place was made for, open since.
    pub(crate) unsafe fn rest(self, open: Open, deadline: Option<Instant>) -> Result<(), Awake> {
        // SAFETY: `open` holds the entry. Its connection is this call's until
        // the exchange below leaves it to the poller, and nothing reads the
        // entry after that.
        let desc = unsafe { self.desc.as_ref() };
        if desc.read.load(Ordering::Acquire) == READY {
            desc.read.store(EMPTY, Ordering::Release);
            return Err(Awake::Ready(open));
        }
        if deadline.is_some_and(crate::platform::is_past) {
            drop(open);
            return Err(Awake::TimedOut);
        }
        // In place before the word says so: the pass that reads the word
        // takes the connection.
        // SAFETY: `read` is not `RESTING`, so the place is this goroutine's.
        unsafe { *desc.resting.get() = Some(open) };
        let at = deadline.map(nanos_at);
        if let Some(at) = at {
            desc.read_deadline.store(at, Ordering::Release);
        }
        if desc
            .read
            .compare_exchange(EMPTY, RESTING, Ordering::SeqCst, Ordering::Acquire)
            .is_ok()
        {
            if let Some(at) = at {
                self.poller.arm_published(at);
            }
            return Ok(());
        }
        // SAFETY: `read` never became `RESTING`, so the place is still this
        // goroutine's.
        let kept = unsafe { (*desc.resting.get()).take() };
        desc.read_deadline.store(0, Ordering::Release);
        desc.read.store(EMPTY, Ordering::Release);
        kept.map_or(Ok(()), |open| Err(Awake::Ready(open)))
    }
}

/// How a [`Registration::park_until_ready`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wake {
    /// Readiness arrived in the direction waited for. Edges can be shared
    /// across registrations, so a caller that must not act on a false one
    /// confirms it.
    Ready,
    /// The deadline passed first.
    TimedOut,
    /// An [`Interrupter`] woke the wait, or nothing did: re-check and wait
    /// again.
    Interrupted,
}

/// Wakes the goroutine parked in one direction of a registration, from any
/// thread.
#[derive(Clone)]
pub struct Interrupter {
    desc: Arc<PollDesc>,
    direction: Direction,
}

impl Interrupter {
    /// Counts an interrupt and unparks the waiter, if one is parked.
    pub fn interrupt(&self) {
        self.desc.interrupts.fetch_add(1, Ordering::SeqCst);
        let (slot, _) = self.desc.slots(self.direction);
        let waiter = slot.load(Ordering::Acquire);
        if waiter >= WAITER
            && slot
                .compare_exchange(waiter, EMPTY, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            let gid = u32::try_from(waiter - WAITER).unwrap_or(u32::MAX);
            crate::sched_global::unpark(Gid(gid));
        }
    }
}

impl Registration {
    /// An [`Interrupter`] for waits in `direction`.
    #[must_use]
    pub fn interrupter(&self, direction: Direction) -> Interrupter {
        Interrupter {
            desc: Arc::clone(&self.desc),
            direction,
        }
    }

    /// The interrupts delivered so far, read before the caller checks the
    /// condition an interrupt reports and passed to
    /// [`Self::park_until_ready`].
    #[must_use]
    pub fn interrupts(&self) -> u64 {
        self.desc.interrupts.load(Ordering::SeqCst)
    }

    /// Parks the calling goroutine until the descriptor is ready in
    /// `direction`, `deadline` passes, or an interrupt arrives after `seen`
    /// was read. The deadline is kept to the poller's timer precision, not
    /// the deadline sweep's.
    #[must_use]
    pub fn park_until_ready(
        &self,
        direction: Direction,
        deadline: Option<Instant>,
        seen: u64,
    ) -> Wake {
        let (slot, _) = self.desc.slots(direction);
        if slot
            .compare_exchange(READY, EMPTY, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return Wake::Ready;
        }
        if deadline.is_some_and(|at| Instant::now() >= at) {
            return Wake::TimedOut;
        }
        let mut timer = None;
        park_waiter(self.poller, ParkReason::Io, |parker| {
            let me = u64::from(parker.gid.as_u32()) + WAITER;
            if slot
                .compare_exchange(EMPTY, me, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                // Readiness arrived since the check above: stay runnable.
                crate::sched_global::unpark(parker.gid);
                return;
            }
            let claim = SlotClaim {
                desc: Arc::clone(&self.desc),
                direction,
                waiter: me,
            };
            // An interrupt that read no waiter in the word was counted
            // first, so it is seen here.
            if self.desc.interrupts.load(Ordering::SeqCst) != seen {
                if claim.take() {
                    crate::sched_global::unpark(parker.gid);
                }
                return;
            }
            if let Some(at) = deadline {
                timer = Some(
                    self.poller
                        .push_timer(nanos_at(at), parker.gid, Some(claim)),
                );
            }
        });
        if let Some(timer) = timer {
            self.poller.withdraw_timer(timer);
        }
        if slot.swap(EMPTY, Ordering::AcqRel) == READY {
            Wake::Ready
        } else if deadline.is_some_and(|at| Instant::now() >= at) {
            Wake::TimedOut
        } else {
            Wake::Interrupted
        }
    }
}

/// How many connections wait for a request with no goroutine.
#[cfg(test)]
pub(crate) fn resting_connections() -> usize {
    worker_poller_indices()
        .map(|(_, poller)| {
            let descs = poller.descs.lock();
            let resting = |desc: &&Arc<PollDesc>| desc.read.load(Ordering::Acquire) == RESTING;
            descs.entries.iter().flatten().filter(resting).count()
        })
        .sum()
}

// The descriptor-wait tests that read it run on Unix only.
#[cfg(all(test, unix))]
impl Registration {
    /// The timer entries the registration's poller holds, fired or not.
    pub(crate) fn pending_timers(&self) -> usize {
        self.poller.timers.lock().heap.len()
    }
}

/// Parks the calling goroutine on a wait `poller` ends. A goroutine runs on
/// the worker it was placed on, so when that worker's poller is the one, no
/// other thread can end the wait.
fn park_waiter(
    poller: &Poller,
    reason: ParkReason,
    arm: impl FnOnce(&crate::sched_global::Parker),
) {
    if poller.index.is_some() && poller.index == crate::sched::multi::current_worker_index() {
        crate::sched_global::park_on_own_poller(reason, arm);
    } else {
        crate::sched_global::park(reason, arm);
    }
}

/// Parks the calling goroutine until `deadline`, or until something else
/// unparks it first (a cancellation).
///
/// Answers `false`, having done nothing, when no poller can run.
#[must_use]
pub fn sleep_until(deadline: Instant) -> bool {
    let Ok(poller) = current_poller() else {
        return false;
    };
    let at = nanos_at(deadline);
    let mut timer = None;
    park_waiter(poller, ParkReason::Timer, |parker| {
        timer = Some(poller.push_timer(at, parker.gid, None));
    });
    // Woken early, the entry still in the heap must not wake this goroutine
    // later, in the middle of some other wait.
    if let Some(timer) = timer {
        poller.withdraw_timer(timer);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A source whose registrations succeed only while `accepted`.
    struct Source {
        accepted: bool,
    }

    impl mio::event::Source for Source {
        fn register(
            &mut self,
            _registry: &mio::Registry,
            _token: mio::Token,
            _interests: mio::Interest,
        ) -> io::Result<()> {
            if self.accepted {
                Ok(())
            } else {
                Err(io::Error::from(io::ErrorKind::AlreadyExists))
            }
        }

        fn reregister(
            &mut self,
            registry: &mio::Registry,
            token: mio::Token,
            interests: mio::Interest,
        ) -> io::Result<()> {
            self.register(registry, token, interests)
        }

        fn deregister(&mut self, _registry: &mio::Registry) -> io::Result<()> {
            Ok(())
        }
    }

    fn fired(poller: &Poller, now: u64) -> Vec<u32> {
        let mut woken = Vec::new();
        poller.fire_due(now, &mut woken);
        woken
    }

    #[test]
    #[cfg_attr(miri, ignore)] // opens a kernel poll handle, which Miri cannot
    fn timers_fire_in_order_and_a_withdrawn_one_wakes_nothing() {
        let poller = Poller::new(None).expect("a poller");
        let _late = poller.push_timer(300, Gid(3), None);
        let early = poller.push_timer(100, Gid(1), None);
        let dropped = poller.push_timer(200, Gid(2), None);
        let _also_late = poller.push_timer(300, Gid(4), None);
        assert_eq!(fired(&poller, 99), Vec::<u32>::new());
        assert_eq!(fired(&poller, 150), [1]);
        // One that fired is not in the heap, so withdrawing it leaves nothing.
        poller.withdraw_timer(early);
        assert!(poller.timers.lock().withdrawn.is_empty());
        poller.withdraw_timer(dropped);
        assert_eq!(poller.timers.lock().withdrawn.len(), 1);
        assert_eq!(fired(&poller, 300), [3, 4]);
        assert!(poller.timers.lock().withdrawn.is_empty());
        assert_eq!(poller.next_due(), u64::MAX);
    }

    #[test]
    #[cfg_attr(miri, ignore)] // opens a kernel poll handle, which Miri cannot
    fn a_timer_set_behind_the_last_pass_can_still_be_withdrawn() {
        let poller = Poller::new(None).expect("a poller");
        assert_eq!(fired(&poller, 1_000), Vec::<u32>::new());
        let overdue = poller.push_timer(400, Gid(7), None);
        let second = poller.push_timer(400, Gid(8), None);
        poller.withdraw_timer(overdue);
        assert_eq!(fired(&poller, 1_001), [8]);
        poller.withdraw_timer(second);
        assert!(poller.timers.lock().withdrawn.is_empty());
    }

    #[test]
    #[cfg_attr(miri, ignore)] // opens a kernel poll handle, which Miri cannot
    fn withdrawn_timers_do_not_pile_up() {
        let poller = Poller::new(None).expect("a poller");
        let kept = poller.push_timer(5_000, Gid(1), None);
        for gid in 2..1_000 {
            let timer = poller.push_timer(9_000, Gid(gid), None);
            poller.withdraw_timer(timer);
        }
        assert!(poller.timers.lock().heap.len() <= 3);
        assert_eq!(fired(&poller, 5_000), [1]);
        assert!(kept.at <= poller.fired_through.load(Ordering::Relaxed));
    }

    #[test]
    #[cfg_attr(miri, ignore)] // runs a goroutine, which Miri cannot
    fn a_registration_that_could_not_move_leaves_other_sockets_registered() {
        let poller = Box::leak(Box::new(Poller::new(None).expect("a poller")));
        let place = |source: &mut Source| {
            let desc = Arc::new(PollDesc::default());
            let token = Registration::register(poller, source, &desc).expect("registered");
            (desc, token)
        };
        let mut moving_source = Source { accepted: true };
        let (desc, token) = place(&mut moving_source);
        let mut moving = Registration {
            desc,
            token: Some(token),
            poller,
        };
        moving_source.accepted = false;
        let (tx, rx) = std::sync::mpsc::channel();
        let _ = crate::sched_global::spawn(Box::new(move || {
            let moved = moving.follow(&mut moving_source).is_ok();
            let _ = tx.send((moved, moving, moving_source));
        }));
        let (moved, moving, mut moving_source) = rx.recv().expect("the goroutine answers");
        assert!(!moved);

        let (other, other_token) = place(&mut Source { accepted: true });
        assert_eq!(other_token, token, "the freed slot is used again");
        moving.deregister(&mut moving_source);
        let descs = poller.descs.lock();
        let listed = descs.entries[other_token].as_ref();
        assert!(listed.is_some_and(|desc| Arc::ptr_eq(desc, &other)));
    }
}
