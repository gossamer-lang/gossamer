//! Channels: buffered and rendezvous queues between goroutines, and the waiter registry.

use super::{RuntimeError, Value};

use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;

use parking_lot::Mutex;

/// What a send did.
///
/// A send into a closed channel is a program error, matching Go: the
/// receiver has been told no more values are coming. A deadlocked send is
/// one no runnable goroutine can ever complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendOutcome {
    /// The value is on the channel.
    Sent,
    /// Nothing left running can take the value.
    Deadlocked,
    /// The channel was closed.
    Closed,
}

/// Shared channel backing a `(Sender<T>, Receiver<T>)` pair.
///
/// Capacity semantics mirror modern Go where `0` is an unbuffered
/// rendezvous channel, positive values are bounded buffers, and
/// `Channel::unbounded()` is the explicit queue form retained for
/// Gossamer code that wants non-blocking producer growth.
#[derive(Clone)]
pub struct Channel {
    inner: Arc<ChannelEnd>,
}

/// One half of a channel: every copy of a sender shares one, and every copy
/// of a `Receiver` `channel()` built shares another, so the receiver's is
/// dropped with its last copy, the moment no send on the channel can be
/// taken again.
struct ChannelEnd {
    chan: Arc<ChannelInner>,
    kind: EndKind,
}

/// Which half of a `channel()` pair an end is, or neither for a channel
/// reached some other way (a join handle, a timer).
#[derive(Clone, Copy, PartialEq, Eq)]
enum EndKind {
    Plain,
    Sender,
    Receiver,
}

impl std::ops::Deref for ChannelEnd {
    type Target = ChannelInner;

    fn deref(&self) -> &ChannelInner {
        &self.chan
    }
}

impl Drop for ChannelEnd {
    /// The last copy of a `Receiver` going means no send can be taken again;
    /// the last copy of a `Sender` going means nothing can send again, which
    /// closes the channel.
    fn drop(&mut self) {
        let mut guard = self.chan.state.lock();
        match self.kind {
            EndKind::Plain => return,
            EndKind::Receiver => guard.receivers_gone = true,
            EndKind::Sender => {
                if guard.closed {
                    return;
                }
                guard.closed = true;
            }
        }
        guard.wake_senders();
        Channel::sync_ready_count(&mut guard);
        let selects = guard.select_waiters.clone();
        drop(guard);
        self.chan.cv.notify_all();
        for waiter in selects {
            waiter.wake();
        }
    }
}

impl Channel {
    /// Stable identity of this channel, shared by every clone of it.
    /// A join handle is a channel, so this is what keys a cohort child
    /// to the handle its joiner holds.
    #[must_use]
    pub fn identity(&self) -> usize {
        Arc::as_ptr(&self.inner.chan) as usize
    }
}

struct ChannelInner {
    state: Mutex<ChannelState>,
    cv: parking_lot::Condvar,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChannelCapacity {
    Unbuffered,
    Unbounded,
    Bounded(usize),
}

struct ChannelMessage {
    id: u64,
    value: Value,
    /// Woken when a receiver takes this value: the unbuffered sender waiting
    /// for its handoff, which waits on this alone so a receive wakes only the
    /// sender whose value it took.
    handed: Option<Arc<parking_lot::Condvar>>,
}

struct ChannelState {
    buf: VecDeque<ChannelMessage>,
    capacity: ChannelCapacity,
    closed: bool,
    next_send_id: u64,
    waiting_receivers: usize,
    waiting_senders: usize,
    /// Unbuffered values a receiver has taken whose senders have not yet
    /// woken to see it. Each such sender is still counted as waiting, yet its
    /// send has completed, so it is never stuck.
    handed_unobserved: usize,
    select_waiters: Vec<Arc<SelectWaiter>>,
    /// Set once every `Receiver` of the channel is gone: no send can be taken
    /// again, so a send completes at once and drops its value.
    receivers_gone: bool,
    /// Whether this channel currently contributes to the pending-handoff count
    /// maintained through [`crate::vm::goroutine::adjust_pending_handoffs`],
    /// kept in step with [`ChannelState::has_ready_waiter`] so the global count
    /// is a plain sum.
    counted_ready: bool,
}

impl ChannelState {
    /// Takes the oldest value, waking the sender waiting for its handoff.
    fn pop_message(&mut self) -> Option<Value> {
        let msg = self.buf.pop_front()?;
        if let Some(handed) = &msg.handed {
            self.handed_unobserved += 1;
            handed.notify_one();
        }
        Some(msg.value)
    }

    /// Wakes every sender still waiting for a handoff, so each re-reads the
    /// channel: it closed, a cancellation landed, or progress needs checking.
    fn wake_senders(&self) {
        for msg in &self.buf {
            if let Some(handed) = &msg.handed {
                handed.notify_one();
            }
        }
    }

    /// True when a thread already waiting on this channel would complete if
    /// it woke right now: a queued value with a receiver to take it, or room
    /// (or a receiver) for a blocked sender's value.
    ///
    /// A closed channel releases every waiter, so it is always ready.
    fn has_ready_waiter(&self) -> bool {
        if self.closed && (self.waiting_receivers > 0 || self.waiting_senders > 0) {
            return true;
        }
        if self.waiting_receivers > 0 && !self.buf.is_empty() {
            return true;
        }
        if self.waiting_senders == 0 {
            return false;
        }
        if self.receivers_gone {
            return true;
        }
        match self.capacity {
            // An unbuffered sender's value is queued until a receiver takes
            // it. A receiver present means the handoff is imminent; a value
            // already taken means a sender has completed and has simply not
            // observed it yet. Either way that sender is not stuck.
            ChannelCapacity::Unbuffered => self.waiting_receivers > 0 || self.handed_unobserved > 0,
            ChannelCapacity::Unbounded => true,
            ChannelCapacity::Bounded(capacity) => self.buf.len() < capacity,
        }
    }
}

/// Wait handle used by the bytecode VM to park one `select` expression
/// across several channels and wake when any arm may be ready.
pub struct SelectWaiter {
    ready: Mutex<bool>,
    cv: parking_lot::Condvar,
}

impl SelectWaiter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            ready: Mutex::new(false),
            cv: parking_lot::Condvar::new(),
        })
    }

    fn wake(&self) {
        let mut ready = self.ready.lock();
        *ready = true;
        self.cv.notify_all();
    }

    fn wait(&self) {
        let mut ready = self.ready.lock();
        while !*ready {
            self.cv.wait(&mut ready);
        }
    }
}

/// Wakes a channel's waiters; see [`Channel::waker`].
struct ChannelWake(Arc<ChannelInner>);

impl std::task::Wake for ChannelWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.state.lock().wake_senders();
        self.0.cv.notify_all();
    }
}

/// Every channel still reachable, so a deadlock report can recompute
/// readiness from the channels themselves rather than trust a counter that
/// any interleaving could have left behind.
static LIVE_CHANNELS: Mutex<Vec<std::sync::Weak<ChannelInner>>> = Mutex::new(Vec::new());

fn register_live_channel(inner: &Arc<ChannelInner>) {
    let mut live = LIVE_CHANNELS.lock();
    live.retain(|weak| weak.strong_count() > 0);
    live.push(Arc::downgrade(inner));
}

/// Wakes every goroutine parked on a channel so each re-evaluates whether
/// the program can still make progress. Called once when `main` returns:
/// the set of participants shrinks at that moment, and a waiter parked
/// before it can only learn so by being given a chance to look again.
pub fn wake_all_channel_waiters() {
    // The registry is released before any channel lock is taken, so a
    // channel being created never waits behind a walk of the others.
    let channels: Vec<Arc<ChannelInner>> = {
        let live = LIVE_CHANNELS.lock();
        live.iter().filter_map(std::sync::Weak::upgrade).collect()
    };
    for inner in channels {
        // Taken and released around the notify: a waiter decides
        // whether to sleep while holding this lock, so notifying
        // without it can land in the gap between that decision and
        // the wait, waking nobody and leaving the waiter asleep on a
        // condition that has already changed.
        inner.state.lock().wake_senders();
        inner.cv.notify_all();
    }
}

/// The deadlock report: every participant is waiting on a channel, so the
/// value the operation waits for can never arrive.
#[must_use]
pub fn deadlock_error(op: &'static str) -> RuntimeError {
    if gossamer_runtime::platform::CAN_BLOCK {
        RuntimeError::Panic(format!(
            "all goroutines are asleep - deadlock! ({op} can never complete)"
        ))
    } else {
        RuntimeError::WouldNeverWake(op)
    }
}

/// Result of a blocking receive.
#[derive(Debug)]
pub enum RecvOutcome {
    /// A value was taken from the channel.
    Value(Value),
    /// Every sender is gone and the channel is drained.
    Closed,
    /// Nothing in the program can send: every participant is waiting on a
    /// channel, so no value will ever arrive.
    Deadlocked,
}

impl Channel {
    /// Constructs a new unbuffered channel.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(0)
    }

    /// Constructs an explicit unbounded queue channel.
    #[must_use]
    pub fn unbounded() -> Self {
        Self::with_mode(ChannelCapacity::Unbounded)
    }

    /// Constructs a channel with the given buffered capacity. A
    /// `capacity` of `0` is unbuffered; a positive value bounds the
    /// buffer so a send parks once the buffer reaches capacity.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        if capacity == 0 {
            Self::with_mode(ChannelCapacity::Unbuffered)
        } else {
            Self::with_mode(ChannelCapacity::Bounded(capacity))
        }
    }

    fn with_mode(capacity: ChannelCapacity) -> Self {
        let channel = Self {
            inner: Arc::new(ChannelEnd {
                kind: EndKind::Plain,
                chan: Arc::new(ChannelInner {
                    state: Mutex::new(ChannelState {
                        buf: VecDeque::new(),
                        capacity,
                        closed: false,
                        next_send_id: 1,
                        waiting_receivers: 0,
                        waiting_senders: 0,
                        handed_unobserved: 0,
                        select_waiters: Vec::new(),
                        receivers_gone: false,
                        counted_ready: false,
                    }),
                    cv: parking_lot::Condvar::new(),
                }),
            }),
        };
        register_live_channel(&channel.inner.chan);
        channel
    }

    /// The `Receiver` half of a new channel's pair: a copy of this channel
    /// carrying the end whose last release ends every send on it.
    #[must_use]
    pub fn receiver(&self) -> Self {
        self.end(EndKind::Receiver)
    }

    /// The `Sender` half of a new channel's pair: a copy of this channel
    /// carrying the end whose last release closes it.
    #[must_use]
    pub fn sender(&self) -> Self {
        self.end(EndKind::Sender)
    }

    fn end(&self, kind: EndKind) -> Self {
        Self {
            inner: Arc::new(ChannelEnd {
                chan: Arc::clone(&self.inner.chan),
                kind,
            }),
        }
    }

    /// Pushes `value` onto the channel and notifies any parked
    /// receiver so it can re-check. On a bounded channel (positive
    /// capacity) the caller parks on the condvar while the buffer is at
    /// capacity, so a producer outrunning its consumer applies
    /// backpressure exactly as the compiled tier's `gos_rt_chan_send`.
    #[must_use]
    pub fn send(&self, value: Value) -> SendOutcome {
        let mut guard = self.inner.state.lock();
        // A receiver has been told no more values are coming, so a value
        // handed over after the close would be dropped where the program
        // expects it delivered. Go panics here and so does this.
        if guard.closed {
            return SendOutcome::Closed;
        }
        // No receiver can ever take the value: the send completes and the
        // value is dropped rather than waiting forever.
        if guard.receivers_gone {
            return SendOutcome::Sent;
        }
        match guard.capacity {
            ChannelCapacity::Unbuffered => {
                let id = guard.next_send_id;
                guard.next_send_id = guard.next_send_id.wrapping_add(1).max(1);
                let handed = Arc::new(parking_lot::Condvar::new());
                guard.buf.push_back(ChannelMessage {
                    id,
                    value,
                    handed: Some(Arc::clone(&handed)),
                });
                // Register before announcing: a receiver that wakes on the
                // notify must find this sender already on record, or the
                // channel reads as holding a value nobody is waiting to hand
                // over. The registration is released only once the value has
                // been taken, for the same reason.
                guard.waiting_senders += 1;
                self.notify_channel_changed(&mut guard);
                let mut deadlocked = false;
                while guard.buf.iter().any(|msg| msg.id == id)
                    && !guard.closed
                    && !guard.receivers_gone
                    // A cancelled cohort has no reader left to take this
                    // value, so the send stops waiting for a handoff that
                    // is not coming.
                    && !crate::stdlib_builtins::cohort::current_is_cancelled()
                {
                    let Some(_waiting) = crate::vm::goroutine::ChannelWait::enter("send", || {
                        guard.has_ready_waiter()
                            || crate::stdlib_builtins::cohort::deadline_pending()
                    }) else {
                        deadlocked = true;
                        break;
                    };
                    handed.wait(&mut guard);
                }
                let taken = !guard.buf.iter().any(|msg| msg.id == id);
                if taken {
                    guard.handed_unobserved -= 1;
                } else if let Some(msg) = guard.buf.iter_mut().find(|msg| msg.id == id) {
                    // No sender waits on this value any longer, so a receive
                    // that takes it later completes no pending handoff.
                    msg.handed = None;
                }
                guard.waiting_senders = guard.waiting_senders.saturating_sub(1);
                Self::sync_ready_count(&mut guard);
                if deadlocked {
                    return SendOutcome::Deadlocked;
                }
                // A value a receiver took completes the send, whatever the
                // channel did after the handoff; one still queued when the
                // channel closed is withdrawn, so no later receive hands it
                // over.
                if taken {
                    return SendOutcome::Sent;
                }
                if guard.closed {
                    guard.buf.retain(|msg| msg.id != id);
                    return SendOutcome::Closed;
                }
                // Every receiver went while this send waited: the value is
                // withdrawn and dropped.
                if guard.receivers_gone {
                    guard.buf.retain(|msg| msg.id != id);
                    Self::sync_ready_count(&mut guard);
                    return SendOutcome::Sent;
                }
            }
            ChannelCapacity::Unbounded => {
                guard.buf.push_back(ChannelMessage {
                    id: 0,
                    value,
                    handed: None,
                });
                self.notify_channel_changed(&mut guard);
            }
            ChannelCapacity::Bounded(capacity) => {
                if let Some(outcome) = self.wait_for_room(&mut guard, capacity) {
                    return outcome;
                }
                guard.buf.push_back(ChannelMessage {
                    id: 0,
                    value,
                    handed: None,
                });
                self.notify_channel_changed(&mut guard);
            }
        }
        // A close that landed while this send was parked leaves no reader
        // expecting the value, which is the same program error.
        if guard.closed {
            return SendOutcome::Closed;
        }
        SendOutcome::Sent
    }

    /// Waits until a bounded channel has room for one more value. Answers
    /// the send's outcome when it ends without queuing: nothing left can
    /// make room, or no receiver is left to take the value, which completes
    /// the send.
    fn wait_for_room(
        &self,
        guard: &mut parking_lot::MutexGuard<'_, ChannelState>,
        capacity: usize,
    ) -> Option<SendOutcome> {
        if guard.buf.len() < capacity {
            return None;
        }
        guard.waiting_senders += 1;
        Self::sync_ready_count(guard);
        let mut deadlocked = false;
        while guard.buf.len() >= capacity && !guard.receivers_gone {
            let Some(_waiting) =
                crate::vm::goroutine::ChannelWait::enter("send", || guard.has_ready_waiter())
            else {
                deadlocked = true;
                break;
            };
            self.inner.cv.wait(guard);
        }
        guard.waiting_senders = guard.waiting_senders.saturating_sub(1);
        Self::sync_ready_count(guard);
        if deadlocked {
            return Some(SendOutcome::Deadlocked);
        }
        guard.receivers_gone.then_some(SendOutcome::Sent)
    }

    /// Non-blocking send. Enqueues `value` and returns `true` when the
    /// operation can complete immediately; returns
    /// `false` without enqueueing when a bounded buffer is at capacity.
    /// Used by `select` so a full send arm reads as not-ready instead
    /// of blocking inside the readiness probe.
    #[must_use]
    pub fn try_send(&self, value: Value) -> SendOutcome {
        let mut guard = self.inner.state.lock();
        if guard.closed {
            return SendOutcome::Closed;
        }
        if guard.receivers_gone {
            return SendOutcome::Deadlocked;
        }
        match guard.capacity {
            ChannelCapacity::Unbuffered => {
                if guard.waiting_receivers == 0 {
                    return SendOutcome::Deadlocked;
                }
                guard.buf.push_back(ChannelMessage {
                    id: 0,
                    value,
                    handed: None,
                });
                self.notify_channel_changed(&mut guard);
                SendOutcome::Sent
            }
            ChannelCapacity::Unbounded => {
                guard.buf.push_back(ChannelMessage {
                    id: 0,
                    value,
                    handed: None,
                });
                self.notify_channel_changed(&mut guard);
                SendOutcome::Sent
            }
            ChannelCapacity::Bounded(capacity) => {
                if guard.buf.len() >= capacity {
                    return SendOutcome::Deadlocked;
                }
                guard.buf.push_back(ChannelMessage {
                    id: 0,
                    value,
                    handed: None,
                });
                self.notify_channel_changed(&mut guard);
                SendOutcome::Sent
            }
        }
    }

    /// Marks the channel as closed and wakes every parked receiver
    /// so they observe the closed state and exit their wait. Returns
    /// `true` when this call performed the close and `false` when the
    /// channel was already closed - the caller turns the latter into
    /// a `close of closed channel` panic, matching Go. That panic is
    /// goroutine-scoped, so it ends only the offending goroutine
    /// (fatal on `main`) and never aborts the whole process.
    #[must_use]
    pub fn close(&self) -> bool {
        let mut guard = self.inner.state.lock();
        if guard.closed {
            return false;
        }
        guard.closed = true;
        guard.wake_senders();
        self.notify_channel_changed(&mut guard);
        true
    }

    /// Non-blocking receive. Returns `None` when the channel is
    /// empty (regardless of close state - callers that need
    /// drain-aware semantics should use [`Channel::recv`]).
    #[must_use]
    pub fn try_recv(&self) -> Option<Value> {
        let mut guard = self.inner.state.lock();
        let value = guard.pop_message();
        if value.is_some() {
            self.notify_channel_changed(&mut guard);
        }
        value
    }

    /// Blocking receive. Parks until a value is available or the
    /// channel is closed AND drained. Returns `None` only after
    /// observing `closed = true && buf.is_empty()`. Mirrors Go's
    /// `v, ok := <-ch` shape so `while let Some(v) = rx.recv()`
    /// drains and exits cleanly when the producer closes.
    #[must_use]
    pub fn recv(&self) -> RecvOutcome {
        self.recv_observing(true)
    }

    /// [`Self::recv`], with `observe_cancel` saying whether a cancelled
    /// cohort ends the wait. A join waits for its child's outcome whatever
    /// the cohort's state, since a cancelled child still leaves through its
    /// own exit path and delivers it.
    #[must_use]
    pub fn recv_observing(&self, observe_cancel: bool) -> RecvOutcome {
        let mut guard = self.inner.state.lock();
        // The registration is held across the wait *and* the take that ends
        // it. Dropping it the moment the wait returns would leave a queued
        // value with no receiver on record, and a sender checking in that
        // window would read a channel that is about to hand off as stuck.
        let mut registered = false;
        let outcome = loop {
            // A cancelled cohort answers its children the way a closed
            // channel does: nothing more is coming. What already arrived is
            // still handed over, because a closed channel drains before it
            // answers `None` and cancellation says no more will be sent, not
            // that a delivered value is dropped.
            if observe_cancel && crate::stdlib_builtins::cohort::current_is_cancelled() {
                if let Some(value) = guard.pop_message() {
                    break RecvOutcome::Value(value);
                }
                break RecvOutcome::Closed;
            }
            if let Some(value) = guard.pop_message() {
                break RecvOutcome::Value(value);
            }
            if guard.closed {
                break RecvOutcome::Closed;
            }
            if !registered {
                registered = true;
                guard.waiting_receivers += 1;
                Self::sync_ready_count(&mut guard);
                self.wake_select_waiters(&guard);
            }
            let Some(_waiting) = crate::vm::goroutine::ChannelWait::enter("receive", || {
                guard.has_ready_waiter()
                    || crate::stdlib_builtins::context::deadline_pending()
                    || crate::stdlib_builtins::cohort::deadline_pending()
            }) else {
                break RecvOutcome::Deadlocked;
            };
            self.inner.cv.wait(&mut guard);
        };
        if registered {
            guard.waiting_receivers = guard.waiting_receivers.saturating_sub(1);
        }
        self.notify_channel_changed(&mut guard);
        outcome
    }

    /// Blocking receive which also observes a caller-provided cancellation
    /// predicate. A context that has already fired short-circuits without
    /// consuming a queued value, matching the native runtime's receive
    /// ordering, so the answer does not depend on whether a sender reached
    /// the channel first. The caller registers [`Channel::waker`] with the
    /// cancellation source before calling, so a cancel raised during the
    /// wait wakes it.
    #[must_use]
    pub fn recv_with_cancel(&self, is_cancelled: impl Fn() -> bool) -> Option<Value> {
        if is_cancelled() {
            return None;
        }
        let mut guard = self.inner.state.lock();
        loop {
            if let Some(value) = guard.pop_message() {
                self.notify_channel_changed(&mut guard);
                return Some(value);
            }
            if guard.closed || is_cancelled() {
                return None;
            }
            // Nothing can send, and no cancellation can be raised, while this
            // waits on the browser build, so waiting cannot change the answer
            // a drained open channel gives.
            if !gossamer_runtime::platform::CAN_BLOCK {
                return None;
            }
            guard.waiting_receivers += 1;
            Self::sync_ready_count(&mut guard);
            self.wake_select_waiters(&guard);
            self.inner.cv.wait(&mut guard);
            guard.waiting_receivers = guard.waiting_receivers.saturating_sub(1);
            Self::sync_ready_count(&mut guard);
        }
    }

    /// A waker that wakes this channel's waiters, so each re-reads the
    /// condition it waits on. It takes the channel's lock before notifying:
    /// a waiter reads its condition under that lock, so the wake cannot land
    /// between the read and the wait.
    #[must_use]
    pub fn waker(&self) -> std::task::Waker {
        std::task::Waker::from(Arc::new(ChannelWake(Arc::clone(&self.inner.chan))))
    }

    /// Returns `true` when the channel currently has at least one
    /// pending value. Used by `select` to pick a ready arm.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        !self.inner.state.lock().buf.is_empty()
    }

    /// `true` when both buffer drained and channel closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        let guard = self.inner.state.lock();
        guard.closed && guard.buf.is_empty()
    }

    /// Registers a `select` waiter that will be woken when this
    /// channel's readiness may have changed.
    pub fn register_select_waiter(&self, waiter: &Arc<SelectWaiter>) {
        let mut guard = self.inner.state.lock();
        if !guard.select_waiters.iter().any(|w| Arc::ptr_eq(w, waiter)) {
            guard.select_waiters.push(Arc::clone(waiter));
        }
    }

    /// Removes a previously registered `select` waiter.
    pub fn unregister_select_waiter(&self, waiter: &Arc<SelectWaiter>) {
        let mut guard = self.inner.state.lock();
        guard.select_waiters.retain(|w| !Arc::ptr_eq(w, waiter));
    }

    /// Constructs a waiter for a blocking `select`.
    #[must_use]
    pub fn select_waiter() -> Arc<SelectWaiter> {
        SelectWaiter::new()
    }

    /// Blocks until any registered channel wakes the waiter.
    pub fn wait_select(waiter: &SelectWaiter) {
        waiter.wait();
    }

    fn notify_channel_changed(&self, guard: &mut ChannelState) {
        Self::sync_ready_count(guard);
        self.inner.cv.notify_all();
        self.wake_select_waiters(guard);
    }

    /// Re-reads this channel's readiness and applies the difference to the
    /// process-wide count. Called under the channel lock on every state
    /// change and on every waiter arrival or departure, so the count is
    /// always the number of channels with a waiter that could proceed.
    fn sync_ready_count(guard: &mut ChannelState) {
        let ready = guard.has_ready_waiter();
        if ready == guard.counted_ready {
            return;
        }
        guard.counted_ready = ready;
        crate::vm::goroutine::adjust_pending_handoffs(ready);
    }

    fn wake_select_waiters(&self, guard: &ChannelState) {
        let waiters = guard.select_waiters.clone();
        for waiter in waiters {
            waiter.wake();
        }
    }
}

impl Default for Channel {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Channel {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "<channel len={}>", self.inner.state.lock().buf.len())
    }
}
