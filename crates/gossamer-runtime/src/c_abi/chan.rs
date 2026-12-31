#![allow(clippy::missing_safety_doc)]
#![allow(missing_docs)]
#![allow(clippy::too_many_lines)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::similar_names)]
#![allow(clippy::many_single_char_names)]
#![allow(clippy::items_after_statements)]
#![allow(clippy::same_length_and_capacity)]
#![allow(clippy::cast_lossless)]
#![allow(clippy::doc_markdown)]
#![allow(clippy::cast_ptr_alignment)]
#![allow(clippy::ptr_as_ptr)]
#![allow(static_mut_refs)]
#![allow(clippy::wildcard_imports)]

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};

// ---------------------------------------------------------------
// Channel runtime - bounded MPMC via parking_lot Mutex<VecDeque>
// ---------------------------------------------------------------

use std::collections::VecDeque;

use parking_lot::{Condvar as PlCondvar, Mutex as PlMutex};

/// Channel payload storage. The 8-byte specialisation matches the
/// most common shape (every i64-class scalar plus pointer-sized
/// values fit) and avoids the per-message `Vec<u8>` allocation that
/// the byte-erased path needs. The codegen always knows
/// `elem_bytes` at the `gos_rt_chan_new` site, so the dispatch is
/// a one-time check at construction.
enum ChanStorage {
    /// 8-byte inline payloads. A 1M-message run with cap=100
    /// holds at most 100 * 8 = 800 B of payload here, vs ~3.2 MB
    /// of `Vec<u8>` headers + 8 B allocations under `Bytes`.
    I64(VecDeque<(u64, i64)>),
    /// Erased byte storage for any other element size.
    Bytes(VecDeque<(u64, Vec<u8>)>),
}

pub struct GosChan {
    pub elem_bytes: u32,
    pub cap: i64, // 0 = unbuffered, >0 = bounded, <0 = unbounded
    pub closed: AtomicBool,
    /// The buffer and its lock, on a cache line of their own: a receiver
    /// waiting briefly reads [`Self::queued`] instead, so its reads never
    /// move the line the sender locks.
    buf: Isolated<PlMutex<ChanStorage>>,
    /// How many values `buf` holds, published as each lock on it is released
    /// ([`BufGuard`]), so a receiver waiting briefly can watch for a value
    /// without taking the lock.
    queued: Isolated<AtomicUsize>,
    pub not_empty: PlCondvar,
    pub not_full: PlCondvar,
    /// Gids of goroutines parked on a recv (channel was empty). The
    /// next sender pops one and unparks it. Empty when no
    /// goroutines are waiting, in which case the OS-thread
    /// `not_empty` Condvar is the only waker path.
    parked_recv: WaiterQueue<crate::sched::Gid>,
    /// Goroutines parked on a send, each tagged with the value it is
    /// waiting to hand off. See [`SendWaiter`] for why the tag is
    /// needed to route a wake.
    parked_send: WaiterQueue<SendWaiter>,
    /// Goroutine id of the most recent sender. Read by recv to
    /// record a happens-before edge into the race detector. `-1`
    /// means "no sender yet observed".
    pub last_sender: AtomicI64,
    next_send_id: AtomicU64,
    recv_waiters: AtomicUsize,
    /// Threads and goroutines blocked in a send on this channel.
    send_waiters: AtomicUsize,
    /// Whether this channel is currently counted among those holding a
    /// waiter that could proceed. Kept in step by [`GosChan::sync_ready`].
    counted_ready: std::sync::atomic::AtomicBool,
    /// What the element word owns, so a value the channel still holds at
    /// teardown can be given back: 0 nothing, 1 a `String`, 2 a `Vec`, 3 a
    /// reference-counted node, 4 a `json::Value`, 5 the outcome of a goroutine. Recorded by the send site, which is where the
    /// element's type is known.
    elem_kind: AtomicI64,
    /// One character per 8-byte slot of an aggregate element, saying what that
    /// slot owns: `s` nothing, `S` a `String`, `V` a `Vec`, `R` a counted node,
    /// `J` a `json::Value`.
    /// This is the ownership descriptor a value nobody received is given back
    /// through. Empty until a send records it.
    elem_desc: std::sync::OnceLock<Box<[u8]>>,
    /// The copy layout of the value a goroutine returns, on the channel its
    /// join handle reads. Null for a value that is one word.
    result_meta: std::sync::atomic::AtomicPtr<i64>,
    /// OS threads waiting on this channel among other sources, raised on
    /// every change a waiter could be waiting for.
    wakers: crate::wake::WakerSet,
    /// Set once every `Receiver` of the channel is gone: no send can ever be
    /// taken again, so a send completes at once and gives its value back.
    receivers_gone: std::sync::atomic::AtomicBool,
}

/// The `Receiver` end of a channel `channel()` built: a counted node of its
/// own holding a share of the channel, so the moment its last copy is
/// released is the moment nothing can receive from the channel again.
pub struct GosRecvEnd {
    chan: *mut GosChan,
}

// SAFETY: the end only names its channel, which is itself shared between
// goroutines and synchronises every access.
unsafe impl Send for GosRecvEnd {}
// SAFETY: as above; the end holds no state of its own.
unsafe impl Sync for GosRecvEnd {}

super::rc::managed_handle!(GosRecvEnd);

impl Drop for GosRecvEnd {
    fn drop(&mut self) {
        if self.chan.is_null() {
            return;
        }
        // SAFETY: the end holds a share of its channel, given back here.
        unsafe {
            (*self.chan).receivers_left();
            chan_release(self.chan);
        }
    }
}

/// The `Sender` end of a channel `channel()` built: a counted node of its own
/// holding the channel's first share, so the release of its last copy is the
/// moment nothing can send on the channel again, which closes it.
pub struct GosSendEnd {
    chan: *mut GosChan,
}

// SAFETY: the end only names its channel, which is itself shared between
// goroutines and synchronises every access.
unsafe impl Send for GosSendEnd {}
// SAFETY: as above; the end holds no state of its own.
unsafe impl Sync for GosSendEnd {}

super::rc::managed_handle!(GosSendEnd);

impl Drop for GosSendEnd {
    fn drop(&mut self) {
        if self.chan.is_null() {
            return;
        }
        // SAFETY: the end holds a share of its channel, given back here.
        unsafe {
            chan_close_idempotent(&*self.chan);
            chan_release(self.chan);
        }
    }
}

/// The channel a channel argument names: itself, or the channel a `Sender`
/// or `Receiver` end reaches.
///
/// # Safety
///
/// `c` is null or a live channel or end.
pub(crate) unsafe fn chan_of(c: *mut GosChan) -> *mut GosChan {
    if c.is_null() {
        return c;
    }
    // SAFETY: a non-null `c` is a live counted node (this function's contract).
    if unsafe { super::rc::is_managed::<GosRecvEnd>(c.cast()) } {
        // SAFETY: the node is a `GosRecvEnd`, checked above.
        return unsafe { (*c.cast::<GosRecvEnd>()).chan };
    }
    // SAFETY: as above.
    if unsafe { super::rc::is_managed::<GosSendEnd>(c.cast()) } {
        // SAFETY: the node is a `GosSendEnd`, checked above.
        return unsafe { (*c.cast::<GosSendEnd>()).chan };
    }
    c
}

/// The `Sender` end of channel `c`, taking over the caller's share of it;
/// `channel()` answers it as the pair's first half.
///
/// # Safety
///
/// `c` is null or a live channel whose share the caller hands over.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_chan_sender(c: *mut GosChan) -> *mut GosChan {
    ffi_entry!({
        if c.is_null() {
            return std::ptr::null_mut();
        }
        let end = super::rc::alloc_managed(GosSendEnd { chan: c });
        // SAFETY: `end` is the counted node just allocated, or null, which
        // `gos_rt_rc_mark_shared` accepts.
        unsafe { super::rc::gos_rt_rc_mark_shared(end.cast()) };
        end.cast()
    })
}

/// The `Receiver` end of channel `c`, holding a share of it; `channel()`
/// answers it as the pair's second half.
///
/// # Safety
///
/// `c` is null or a live channel.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_chan_receiver(c: *mut GosChan) -> *mut GosChan {
    ffi_entry!({
        if c.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: `c` is a live channel (this function's contract).
        chan_retain(unsafe { &*c });
        let end = super::rc::alloc_managed(GosRecvEnd { chan: c });
        // SAFETY: `end` is the counted node just allocated, or null, which
        // `gos_rt_rc_mark_shared` accepts.
        unsafe { super::rc::gos_rt_rc_mark_shared(end.cast()) };
        end.cast()
    })
}

/// A goroutine suspended inside a send, and the value it is waiting to
/// hand off.
///
/// An unbuffered sender queues its value and then waits for *that*
/// value to be taken, so its wake condition is per-waiter and a wake
/// delivered to any other sender does not satisfy it. `send_id` carries
/// the queued value's id so a consuming receiver can route the wake to
/// the one sender it released. Waiters with no value of their own - a
/// sender blocked on a full buffer, a `select` send arm - use
/// [`ANY_SEND`], because any consumption is what they are waiting for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SendWaiter {
    gid: crate::sched::Gid,
    send_id: u64,
}

/// A field kept off the cache lines of its neighbours by a line of padding
/// on each side. A channel lives in a counted node, which cannot ask for the
/// alignment `CachePadded` would, so the separation comes from size.
struct Isolated<T> {
    _before: [u8; 64],
    value: T,
    _after: [u8; 64],
}

impl<T> Isolated<T> {
    const fn new(value: T) -> Self {
        Self {
            _before: [0; 64],
            value,
            _after: [0; 64],
        }
    }
}

impl<T> std::ops::Deref for Isolated<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T> std::ops::DerefMut for Isolated<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.value
    }
}

/// The lock on a channel's buffer, which publishes how many values the
/// buffer holds as it is released.
struct BufGuard<'a> {
    guard: parking_lot::MutexGuard<'a, ChanStorage>,
    queued: &'a AtomicUsize,
}

impl std::ops::Deref for BufGuard<'_> {
    type Target = ChanStorage;
    fn deref(&self) -> &ChanStorage {
        &self.guard
    }
}

impl std::ops::DerefMut for BufGuard<'_> {
    fn deref_mut(&mut self) -> &mut ChanStorage {
        &mut self.guard
    }
}

impl Drop for BufGuard<'_> {
    fn drop(&mut self) {
        // The fields drop after this body, so the store happens under the lock.
        self.queued
            .store(storage_len(&self.guard), Ordering::Release);
    }
}

/// A goroutine's short wait on a channel before it parks. Parking and being
/// woken costs both goroutines more than a short wait, so a goroutine waits
/// about that long first ([`Backoff::BUDGET`]), spinning in rounds that double
/// up to 64 pauses. It waits only while nothing else could run on its worker.
#[derive(Default)]
struct Backoff {
    step: u32,
    started: Option<crate::platform::Instant>,
}

impl Backoff {
    /// About what a park and the wake that ends it cost together: a goroutine
    /// handing a value to another on the same worker and back takes about
    /// 2.2 us, two parks and two wakes. Waiting longer than a park costs is
    /// never cheaper than parking, and waiting as long bounds the loss at
    /// twice the better choice.
    const BUDGET: std::time::Duration = std::time::Duration::from_micros(2);

    /// Whether to keep waiting rather than park.
    fn keep_spinning(&mut self) -> bool {
        if crate::sched_global::others_runnable() {
            return false;
        }
        let now = crate::platform::Instant::now();
        let started = *self.started.get_or_insert(now);
        now.saturating_duration_since(started) < Self::BUDGET
    }

    fn snooze(&mut self) {
        for _ in 0..1u32 << self.step.min(6) {
            std::hint::spin_loop();
        }
        self.step += 1;
    }
}

/// Goroutines parked on one side of a channel. The length is published
/// whenever the queue changes, under its lock, so a waker can skip the lock
/// when nothing waits: a waiter publishes its entry before its readiness
/// recheck takes the channel's `buf` lock, so a waker whose `buf` section
/// came later sees the entry, and one whose section came earlier left the
/// value or room that the recheck finds.
struct WaiterQueue<T> {
    queue: PlMutex<VecDeque<T>>,
    len: AtomicUsize,
}

impl<T> WaiterQueue<T> {
    fn new() -> Self {
        Self {
            queue: PlMutex::new(VecDeque::new()),
            len: AtomicUsize::new(0),
        }
    }

    fn lock(&self) -> WaiterQueueGuard<'_, T> {
        WaiterQueueGuard {
            queue: self.queue.lock(),
            len: &self.len,
        }
    }

    fn is_empty(&self) -> bool {
        self.len.load(Ordering::Acquire) == 0
    }
}

/// The lock on a [`WaiterQueue`], which publishes the queue's length as it is
/// released.
struct WaiterQueueGuard<'a, T> {
    queue: parking_lot::MutexGuard<'a, VecDeque<T>>,
    len: &'a AtomicUsize,
}

impl<T> std::ops::Deref for WaiterQueueGuard<'_, T> {
    type Target = VecDeque<T>;
    fn deref(&self) -> &VecDeque<T> {
        &self.queue
    }
}

impl<T> std::ops::DerefMut for WaiterQueueGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut VecDeque<T> {
        &mut self.queue
    }
}

impl<T> Drop for WaiterQueueGuard<'_, T> {
    fn drop(&mut self) {
        // The fields drop after this body, so the store happens under the lock.
        self.len.store(self.queue.len(), Ordering::Release);
    }
}

/// `send_id` of a waiter that is released by any consumption rather
/// than by one specific value. Never collides with a real send id:
/// [`GosChan::next_send_id`] starts at 1.
const ANY_SEND: u64 = 0;

impl GosChan {
    fn lock_buf(&self) -> BufGuard<'_> {
        BufGuard {
            guard: self.buf.lock(),
            queued: &self.queued,
        }
    }

    /// True when a waiter already on this channel would complete if it woke
    /// now: a queued value with a receiver to take it, or room (or a
    /// receiver) for a blocked sender's value. A closed channel releases
    /// every waiter, so it is always ready.
    fn has_ready_waiter(&self, queued: usize) -> bool {
        let recvs = self.recv_waiters.load(Ordering::Acquire);
        let sends = self.send_waiters.load(Ordering::Acquire);
        if self.closed.load(Ordering::Acquire) && (recvs > 0 || sends > 0) {
            return true;
        }
        if sends > 0 && self.receivers_gone.load(Ordering::Acquire) {
            return true;
        }
        if recvs > 0 && queued > 0 {
            return true;
        }
        if sends == 0 {
            return false;
        }
        if self.cap == 0 {
            // An unbuffered sender's value is queued until a receiver takes
            // it. A receiver present means the handoff is imminent; an empty
            // buffer means it already happened and the sender has simply not
            // observed it yet. Either way the sender is not stuck.
            return recvs > 0 || queued == 0;
        }
        self.cap < 0 || (queued as i64) < self.cap
    }

    /// Records that no `Receiver` is left and releases every sender parked
    /// on the channel, each of which gives its value back.
    fn receivers_left(&self) {
        self.receivers_gone.store(true, Ordering::Release);
        {
            let queued = storage_len(&self.lock_buf());
            self.sync_ready(queued);
        }
        wake_all(self);
    }

    /// Gives back the share a send minted for `word`, a value no receiver
    /// will ever take.
    fn give_back(&self, word: i64) {
        let kind = self.elem_kind.load(Ordering::Acquire);
        if kind == 0 || word == 0 {
            return;
        }
        let desc = self.elem_desc.get().map_or(&[][..], |d| &d[..]);
        // SAFETY: the kind and descriptor the send recorded name the shape of
        // the share `word` holds.
        unsafe { release_sent_word(kind, desc, self.result_meta.load(Ordering::Acquire), word) };
    }

    /// [`Self::give_back`] for the element `val` addresses, which a send was
    /// handed and never queued.
    ///
    /// # Safety
    ///
    /// `val` addresses one element of the channel's width.
    unsafe fn give_back_element(&self, val: *const u8) {
        // An element narrower than a word is a scalar, which owns nothing.
        if self.elem_bytes < 8 {
            return;
        }
        // SAFETY: the element is at least a word wide (checked above) and `val`
        // addresses it (this function's contract).
        self.give_back(unsafe { element_word(val) });
    }

    /// Re-reads this channel's readiness and applies the difference to the
    /// process-wide count. Call under the `buf` lock after any change to the
    /// buffer, the waiter counts, or the closed flag.
    fn sync_ready(&self, queued: usize) {
        let ready = self.has_ready_waiter(queued);
        // Every call holds the `buf` lock, so the flag only changes here and a
        // read that finds it current needs no write to the shared line.
        if ready == self.counted_ready.load(Ordering::Acquire)
            || ready == self.counted_ready.swap(ready, Ordering::AcqRel)
        {
            return;
        }
        crate::sched_global::adjust_pending_handoffs(ready);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_chan_new(elem_bytes: u32, cap: i64) -> *mut GosChan {
    ffi_entry!({
        let buf = if elem_bytes == 8 {
            ChanStorage::I64(VecDeque::new())
        } else {
            ChanStorage::Bytes(VecDeque::new())
        };
        // A counted node: every sender, receiver, and join handle holding the
        // channel owns a share, and the last share out runs the teardown in
        // `Drop`. A channel exists to be reached from more than one
        // goroutine, so its shares are counted atomically from birth.
        let chan = super::rc::alloc_managed(GosChan {
            elem_bytes,
            cap,
            closed: AtomicBool::new(false),
            buf: Isolated::new(PlMutex::new(buf)),
            queued: Isolated::new(AtomicUsize::new(0)),
            not_empty: PlCondvar::new(),
            not_full: PlCondvar::new(),
            parked_recv: WaiterQueue::new(),
            parked_send: WaiterQueue::new(),
            last_sender: AtomicI64::new(-1),
            next_send_id: AtomicU64::new(1),
            recv_waiters: AtomicUsize::new(0),
            send_waiters: AtomicUsize::new(0),
            counted_ready: std::sync::atomic::AtomicBool::new(false),
            elem_kind: AtomicI64::new(0),
            elem_desc: std::sync::OnceLock::new(),
            result_meta: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
            wakers: crate::wake::WakerSet::new(),
            receivers_gone: std::sync::atomic::AtomicBool::new(false),
        });
        // SAFETY: `chan` is the counted node just allocated, or null, which
        // `gos_rt_rc_mark_shared` accepts.
        unsafe { super::rc::gos_rt_rc_mark_shared(chan.cast()) };
        chan
    })
}

/// [`gos_rt_chan_send`] for an aggregate element the sender no longer uses.
/// The compiled send copies such an element with the allocator that takes
/// over its fields' shares, so the channel's copy owns them and the sender
/// releases nothing afterwards; the channel takes it as any other send.
///
/// # Safety
///
/// As [`gos_rt_chan_send`].
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_chan_send_take(c: *mut GosChan, val: *const u8) {
    // SAFETY: as this function's contract states.
    unsafe { gos_rt_chan_send(c, val) }
}

/// Sends a value, blocking until the channel can take it.
///
/// Sending into a closed channel panics with `send on closed channel`,
/// matching Go and the double-close panic below: a receiver has been told
/// no more values are coming, so a value handed over after that would be
/// dropped where the program expects it delivered. The panic is
/// goroutine-scoped and is raised outside the FFI catch-guard so the unwind
/// reaches the coroutine boundary rather than being converted to a sentinel.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_chan_send(c: *mut GosChan, val: *const u8) {
    // SAFETY: a channel argument is null or a live channel or `Receiver` end.
    let c = unsafe { chan_of(c) };
    let sent_on_closed = ffi_entry!({
        if c.is_null() || val.is_null() {
            return false;
        }
        // SAFETY: `c` is this shim's channel argument, non-null (checked above), live for the
        // call (C-ABI contract).
        let chan = unsafe { &*c };
        if chan.closed.load(Ordering::Acquire) {
            return true;
        }
        // No receiver can ever take the value, so the send completes and
        // gives it back rather than waiting forever.
        if chan.receivers_gone.load(Ordering::Acquire) {
            // SAFETY: `val` addresses one element of the channel's width (C-ABI contract).
            unsafe { chan.give_back_element(val) };
            return false;
        }
        let bytes_len = chan.elem_bytes as usize;
        let mut queued_unbuffered = false;
        let mut backoff = Backoff::default();
        let send_id = if chan.cap == 0 {
            chan.next_send_id.fetch_add(1, Ordering::Relaxed).max(1)
        } else {
            0
        };
        loop {
            let mut guard = chan.lock_buf();
            // A queued value that is no longer in the queue was taken by a
            // receiver, which completes this send. The check comes before the
            // closed check because a close that lands after the handoff says
            // nothing about a send that is already done.
            if queued_unbuffered && !storage_contains_id(&guard, send_id) {
                // This sender left the waiter count when its wait ended, after
                // the receiver last synced the channel's readiness, so it is
                // synced again here or the channel stays counted as holding a
                // handoff that already happened.
                chan.sync_ready(storage_len(&guard));
                return false;
            }
            // A channel closed while this send was parked has no reader
            // left expecting the value, which is the same program error as
            // sending into one already closed.
            if chan.closed.load(Ordering::Acquire) {
                return true;
            }
            // Every receiver went while this send waited: its value is taken
            // back out of the channel, if it was queued, and given back.
            if chan.receivers_gone.load(Ordering::Acquire) {
                let queued = if queued_unbuffered {
                    take_by_id(&mut guard, send_id)
                } else {
                    None
                };
                chan.sync_ready(storage_len(&guard));
                drop(guard);
                match queued {
                    Some(word) => chan.give_back(word),
                    // SAFETY: `val` addresses one element of the channel's width (C-ABI
                    // contract).
                    None if !queued_unbuffered => unsafe { chan.give_back_element(val) },
                    None => {}
                }
                return false;
            }
            chan.sync_ready(storage_len(&guard));
            if chan.cap == 0 && !queued_unbuffered {
                // SAFETY: `val` is this shim's element argument, addressing one element of the
                // channel's width (C-ABI contract).
                unsafe { push_back(&mut guard, send_id, val, bytes_len) };
                queued_unbuffered = true;
                chan.sync_ready(storage_len(&guard));
                drop(guard);
                record_sender(chan);
                wake_one_recv(chan);
                continue;
            } else if chan.cap != 0 && (chan.cap < 0 || (storage_len(&guard) as i64) < chan.cap) {
                // SAFETY: `val` is this shim's element argument, addressing one element of the
                // channel's width (C-ABI contract).
                unsafe { push_back(&mut guard, 0, val, bytes_len) };
                chan.sync_ready(storage_len(&guard));
                drop(guard);
                record_sender(chan);
                wake_one_recv(chan);
                return false;
            }
            // A cancelled cohort has no reader left to wait for, so the send
            // stops here rather than pinning its child in a block the cohort
            // is winding down. The check sits after the paths that complete
            // without waiting: cancellation ends the wait, not a delivery the
            // channel could already take.
            if super::cohort::current_is_cancelled() {
                return false;
            }
            // A receiver running on another thread usually makes room sooner
            // than a park and its unpark take, so a goroutine waits briefly
            // first. An unbuffered send waits for its own value to be taken,
            // which only a park observes.
            if chan.cap > 0 && gossamer_coro::in_goroutine() && backoff.keep_spinning() {
                drop(guard);
                loop {
                    backoff.snooze();
                    if (chan.queued.load(Ordering::Acquire) as i64) < chan.cap
                        || chan.closed.load(Ordering::Acquire)
                        || chan.receivers_gone.load(Ordering::Acquire)
                        || !backoff.keep_spinning()
                    {
                        break;
                    }
                }
                continue;
            }
            // Buffer full. Goroutines park; OS threads block. Either way,
            // a runtime with nothing left able to run cannot deliver the
            // value this send is waiting to hand off.
            chan.send_waiters.fetch_add(1, Ordering::AcqRel);
            crate::sched_global::adjust_channel_waiters(true);
            let _sending = SendWaiterGuard { chan };
            chan.sync_ready(storage_len(&guard));
            crate::sched_global::report_deadlock_if_stuck("send");
            if gossamer_coro::in_goroutine() {
                // Publish our waiter entry before releasing `buf`. A receiver
                // can otherwise consume the last queued value between the
                // full-buffer check above and registration below, observe no
                // parked sender, and leave this goroutine asleep forever.
                // `park` records a pre-unpark wake that arrives after the
                // queue registration but before suspension.
                let mut parked_as = None;
                let mut guard = Some(guard);
                let mut cohort_wait = 0i64;
                crate::sched_global::park(crate::sched::ParkReason::Chan, |parker| {
                    parked_as = Some(parker.gid);
                    chan.parked_send.lock().push_back(SendWaiter {
                        gid: parker.gid,
                        send_id,
                    });
                    cohort_wait = super::cohort::register_waiter(parker.gid);
                    drop(guard.take());
                });
                // Cleanup: remove our gid from parked_send if still
                // present (e.g. a parallel close fired with pre_unpark
                // before any matching receive). The gid comes from the
                // parker rather than from the thread-local, which names
                // whichever goroutine the resuming thread is running.
                if let Some(gid) = parked_as {
                    chan.parked_send.lock().retain(|w| w.gid != gid);
                    super::cohort::deregister_waiter(cohort_wait, gid);
                }
            } else {
                // Non-goroutine fallback: condvar-block the OS thread.
                // parking_lot's `wait` takes &mut guard and re-acquires
                // on wakeup; drop the guard explicitly after so clippy
                // doesn't flag a let-underscore-lock pattern.
                chan.not_full.wait(&mut guard.guard);
                drop(guard);
            }
        }
    });
    if sent_on_closed {
        super::panic::panic_text("send on closed channel");
    }
}

/// Releases a send registration when the wait ends, by any path. The
/// channel's readiness is re-synced by whichever thread next holds its lock;
/// taking the lock here would re-enter one the wait sites already hold.
struct SendWaiterGuard<'a> {
    chan: &'a GosChan,
}

impl Drop for SendWaiterGuard<'_> {
    fn drop(&mut self) {
        crate::sched_global::adjust_channel_waiters(false);
        self.chan.send_waiters.fetch_sub(1, Ordering::AcqRel);
        crate::sched_global::end_main_wait();
    }
}

/// Releases a receive registration. As with the send guard, the lock stays
/// untouched here.
struct RecvWaiterGuard<'a> {
    chan: &'a GosChan,
}

impl Drop for RecvWaiterGuard<'_> {
    fn drop(&mut self) {
        crate::sched_global::adjust_channel_waiters(false);
        self.chan.recv_waiters.fetch_sub(1, Ordering::AcqRel);
        crate::sched_global::end_main_wait();
    }
}

fn wake_one_recv(chan: &GosChan) {
    if !chan.parked_recv.is_empty()
        && let Some(gid) = chan.parked_recv.lock().pop_front()
    {
        crate::sched_global::unpark(gid);
    }
    chan.not_empty.notify_one();
    chan.wakers.wake_all();
}

/// Removes the send waiters released by consuming the value tagged
/// `consumed_id`, longest-waiting first.
///
/// The waiter holding `consumed_id` is released because its own value
/// was taken. One [`ANY_SEND`] waiter is released too, because room -
/// or a receiver - is what it is waiting for and this consumption
/// provided it.
fn take_released_senders(
    queue: &mut std::collections::VecDeque<SendWaiter>,
    consumed_id: u64,
) -> Vec<crate::sched::Gid> {
    let mut released = Vec::new();
    if consumed_id != ANY_SEND
        && let Some(i) = queue.iter().position(|w| w.send_id == consumed_id)
        && let Some(w) = queue.remove(i)
    {
        released.push(w.gid);
    }
    if let Some(i) = queue.iter().position(|w| w.send_id == ANY_SEND)
        && let Some(w) = queue.remove(i)
    {
        released.push(w.gid);
    }
    released
}

/// Wakes the senders released by a receiver taking the value tagged
/// `consumed_id` (`ANY_SEND` when the value carries no tag, which is
/// every buffered send).
fn wake_send_after_consume(chan: &GosChan, consumed_id: u64) {
    if !chan.parked_send.is_empty() {
        let released = take_released_senders(&mut chan.parked_send.lock(), consumed_id);
        if !released.is_empty() {
            let sched = crate::sched_global::scheduler();
            for gid in released {
                sched.unpark(gid);
            }
        }
    }
    if chan.cap == 0 {
        // An OS-thread sender on an unbuffered channel waits on the same
        // per-sender condition as a goroutine one, and a Condvar cannot
        // name the waiter to release, so every waiter re-tests instead.
        chan.not_full.notify_all();
    } else {
        chan.not_full.notify_one();
    }
    chan.wakers.wake_all();
}

fn wake_all(chan: &GosChan) {
    let recvs: Vec<_> = chan.parked_recv.lock().drain(..).collect();
    let sends: Vec<_> = chan.parked_send.lock().drain(..).collect();
    let sched = crate::sched_global::scheduler();
    for gid in recvs.into_iter().chain(sends.into_iter().map(|w| w.gid)) {
        sched.unpark(gid);
    }
    chan.not_empty.notify_all();
    chan.not_full.notify_all();
    chan.wakers.wake_all();
}

/// Sends without blocking, answering `1` when the value was taken and `0`
/// when it was not. Sending into a closed channel panics exactly as the
/// blocking [`gos_rt_chan_send`] does.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_chan_try_send(c: *mut GosChan, val: *const u8) -> i32 {
    // SAFETY: a channel argument is null or a live channel or `Receiver` end.
    let c = unsafe { chan_of(c) };
    let outcome = ffi_entry!({
        if c.is_null() || val.is_null() {
            return 0;
        }
        // SAFETY: `c` is this shim's channel argument, non-null (checked above), live for the
        // call (C-ABI contract).
        let chan = unsafe { &*c };
        if chan.closed.load(Ordering::Acquire) {
            return CLOSED_SEND;
        }
        if chan.receivers_gone.load(Ordering::Acquire) {
            return 0;
        }
        let bytes_len = chan.elem_bytes as usize;
        let mut guard = chan.lock_buf();
        if chan.cap == 0 {
            let has_receiver = chan.recv_waiters.load(Ordering::Acquire) > 0
                || !chan.parked_recv.lock().is_empty();
            if !has_receiver {
                return 0;
            }
            // SAFETY: `val` is this shim's element argument, addressing one element of the
            // channel's width (C-ABI contract).
            unsafe { push_back(&mut guard, 0, val, bytes_len) };
        } else {
            if chan.cap > 0 && storage_len(&guard) as i64 >= chan.cap {
                return 0;
            }
            // SAFETY: `val` is this shim's element argument, addressing one element of the
            // channel's width (C-ABI contract).
            unsafe { push_back(&mut guard, 0, val, bytes_len) };
        }
        drop(guard);
        record_sender(chan);
        wake_one_recv(chan);
        1
    });
    if outcome == CLOSED_SEND {
        super::panic::panic_text("send on closed channel");
    }
    outcome
}

/// [`gos_rt_chan_try_send`]'s internal answer for a send into a closed
/// channel, distinguished from a refused send (`0`) and a null channel
/// (`-1`) so the panic is raised outside the FFI catch-guard.
const CLOSED_SEND: i32 = -2;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_chan_recv(c: *mut GosChan, out: *mut u8) -> i32 {
    // SAFETY: as `chan_recv` requires (C-ABI contract).
    ffi_entry!({ unsafe { chan_recv(c, out, true) } })
}

/// A blocking receive into `out`: 1 with a value, 0 once the channel is
/// closed and drained. With `observe_cancel`, a cancelled cohort answers 0 as
/// a closed channel does once what already arrived is handed over; without it
/// the receive waits for the value whatever the cohort's state, as a join
/// does, since a child's outcome always arrives.
///
/// # Safety
///
/// `c` is null or a live channel or `Receiver` end, and `out` null or a slot
/// one element of the channel's width.
pub(crate) unsafe fn chan_recv(c: *mut GosChan, out: *mut u8, observe_cancel: bool) -> i32 {
    // SAFETY: a channel argument is null or a live channel or `Receiver` end.
    let c = unsafe { chan_of(c) };
    {
        if c.is_null() || out.is_null() {
            return 0;
        }
        // SAFETY: `c` is a handle from compiled code, checked non-null above and live for the whole call.
        let chan = unsafe { &*c };
        let bytes_len = chan.elem_bytes as usize;
        let mut backoff = Backoff::default();
        loop {
            // A cancelled cohort answers its children the way a closed
            // channel does: nothing more is coming. What already arrived is
            // still handed over, because a closed channel drains before it
            // answers, and cancellation says no more will be sent rather
            // than that a delivered value is dropped.
            if observe_cancel && super::cohort::current_is_cancelled() {
                let mut guard = chan.lock_buf();
                chan.sync_ready(storage_len(&guard));
                // SAFETY: `out` is this shim's receive slot, one element of the channel's width
                // (C-ABI contract).
                if let Some(consumed_id) = unsafe { pop_front(&mut guard, out, bytes_len) } {
                    chan.sync_ready(storage_len(&guard));
                    drop(guard);
                    record_chan_handoff(chan);
                    wake_send_after_consume(chan, consumed_id);
                    return 1;
                }
                return 0;
            }
            let mut guard = chan.lock_buf();
            chan.sync_ready(storage_len(&guard));
            // SAFETY: `out` is this shim's receive slot, one element of the channel's width
            // (C-ABI contract).
            if let Some(consumed_id) = unsafe { pop_front(&mut guard, out, bytes_len) } {
                chan.sync_ready(storage_len(&guard));
                drop(guard);
                record_chan_handoff(chan);
                wake_send_after_consume(chan, consumed_id);
                return 1;
            }
            if chan.closed.load(Ordering::Acquire) {
                return 0;
            }
            // A sender running on another thread usually fills the channel
            // sooner than a park and its unpark take, so a goroutine waits
            // briefly first.
            if gossamer_coro::in_goroutine() && backoff.keep_spinning() {
                drop(guard);
                loop {
                    backoff.snooze();
                    if chan.queued.load(Ordering::Acquire) > 0
                        || chan.closed.load(Ordering::Acquire)
                        || !backoff.keep_spinning()
                    {
                        break;
                    }
                }
                continue;
            }
            // Empty channel. Goroutines park; OS threads block. An empty
            // channel that no runnable goroutine can fill stays empty.
            chan.recv_waiters.fetch_add(1, Ordering::AcqRel);
            crate::sched_global::adjust_channel_waiters(true);
            let _receiving = RecvWaiterGuard { chan };
            chan.sync_ready(storage_len(&guard));
            crate::sched_global::report_deadlock_if_stuck("receive");
            if gossamer_coro::in_goroutine() {
                // Register while still holding `buf`, pairing this empty
                // check with waiter publication. Without that pairing a
                // sender can queue a value in the gap, find no waiter to
                // wake, and strand both goroutines indefinitely.
                let mut parked_as = None;
                let mut guard = Some(guard);
                let mut cohort_wait = 0i64;
                crate::sched_global::park(crate::sched::ParkReason::Chan, |parker| {
                    parked_as = Some(parker.gid);
                    chan.recv_waiters.fetch_add(1, Ordering::AcqRel);
                    chan.parked_recv.lock().push_back(parker.gid);
                    // Cancelling the cohort unparks this goroutine, which
                    // then re-reads the check at the top of the loop.
                    cohort_wait = super::cohort::register_waiter(parker.gid);
                    drop(guard.take());
                });
                chan.recv_waiters.fetch_sub(1, Ordering::AcqRel);
                if let Some(gid) = parked_as {
                    chan.parked_recv.lock().retain(|g| *g != gid);
                    super::cohort::deregister_waiter(cohort_wait, gid);
                }
            } else {
                chan.recv_waiters.fetch_add(1, Ordering::AcqRel);
                chan.not_empty.wait(&mut guard.guard);
                chan.recv_waiters.fetch_sub(1, Ordering::AcqRel);
                drop(guard);
            }
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_chan_try_recv(c: *mut GosChan, out: *mut u8) -> i32 {
    // SAFETY: a channel argument is null or a live channel or `Receiver` end.
    let c = unsafe { chan_of(c) };
    ffi_entry!({
        if c.is_null() || out.is_null() {
            return 0;
        }
        // SAFETY: `c` is a handle from compiled code, checked non-null above and live for the whole call.
        let chan = unsafe { &*c };
        let bytes_len = chan.elem_bytes as usize;
        let mut guard = chan.lock_buf();
        // SAFETY: `out` is this shim's receive slot, one element of the channel's width (C-ABI
        // contract).
        if let Some(consumed_id) = unsafe { pop_front(&mut guard, out, bytes_len) } {
            drop(guard);
            record_chan_handoff(chan);
            wake_send_after_consume(chan, consumed_id);
            return 1;
        }
        0
    })
}

/// Single-argument wrapper for LLVM: calls `gos_rt_chan_recv` and
/// boxes the status + value into a `*mut GosResult` (disc=0 → Some,
/// disc=1 → None) so callers don't need to manage an out-pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_chan_recv_option(c: *mut GosChan) -> i128 {
    // SAFETY: a channel argument is null or a live channel or `Receiver` end.
    let c = unsafe { chan_of(c) };
    ffi_entry!({
        let mut out = 0i64;
        // SAFETY: `c` is this shim's argument, null or live for the call (C-ABI contract), which
        // `gos_rt_chan_recv` accepts, and `out` is a local word that holds a one-word element.
        let status = unsafe { gos_rt_chan_recv(c, std::ptr::addr_of_mut!(out).cast::<u8>()) };
        let disc = 1 - i64::from(status);
        let payload = if status == 1 { out } else { 0 };
        crate::c_abi::result::pack_result(disc, payload)
    })
}

/// Single-argument wrapper for LLVM: like `gos_rt_chan_recv_option`
/// but non-blocking (returns None immediately when the buffer is empty).
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_chan_try_recv_option(c: *mut GosChan) -> i128 {
    // SAFETY: a channel argument is null or a live channel or `Receiver` end.
    let c = unsafe { chan_of(c) };
    ffi_entry_passthrough!({
        let mut out = 0i64;
        // SAFETY: `c` is this shim's argument, null or live for the call (C-ABI contract), which
        // `gos_rt_chan_try_recv` accepts, and `out` is a local word that holds a one-word
        // element.
        let status = unsafe { gos_rt_chan_try_recv(c, std::ptr::addr_of_mut!(out).cast::<u8>()) };
        let disc = 1 - i64::from(status);
        let payload = if status == 1 { out } else { 0 };
        crate::c_abi::result::pack_result(disc, payload)
    })
}

/// A cancellation source a cancellable receive watches: it answers whether
/// it has fired and wakes the goroutines registered on it when it does.
pub trait CancelSource {
    /// Whether the source has fired.
    fn is_cancelled(&self) -> bool;
    /// Records `gid` as parked on this source, so firing it unparks `gid`.
    fn register(&self, gid: crate::sched::Gid);
    /// Withdraws a registration made by [`CancelSource::register`].
    fn deregister(&self, gid: crate::sched::Gid);
    /// Runs `waker` when the source fires, for a waiter that is an OS
    /// thread rather than a goroutine.
    fn watch(&self, waker: &std::task::Waker);
    /// Withdraws a registration made by [`CancelSource::watch`].
    fn unwatch(&self, waker: &std::task::Waker);
    /// A check that answers whether the source has yet to fire. It holds the
    /// source itself, so it stays sound when called after the wait ends.
    fn not_fired(&self) -> std::sync::Arc<dyn Fn() -> bool + Send + Sync>;
}

/// A context a compiled program minted, named by its runtime registry id.
struct RuntimeContext(super::context::CtxHandle);

impl CancelSource for RuntimeContext {
    fn is_cancelled(&self) -> bool {
        super::context::handle_is_cancelled(self.0)
    }

    fn register(&self, gid: crate::sched::Gid) {
        super::context::register_waiter(self.0, gid);
    }

    fn deregister(&self, gid: crate::sched::Gid) {
        super::context::deregister_waiter(self.0, gid);
    }

    fn watch(&self, waker: &std::task::Waker) {
        super::context::watch(self.0, waker);
    }

    fn unwatch(&self, waker: &std::task::Waker) {
        super::context::unwatch(self.0, waker);
    }

    fn not_fired(&self) -> std::sync::Arc<dyn Fn() -> bool + Send + Sync> {
        super::context::not_cancelled(self.0)
    }
}

/// Cancellation-aware variant of [`gos_rt_chan_recv_option`].
///
/// Behaves identically to `chan_recv_option` when the context
/// is uncancelled. If the context fires while the goroutine is
/// parked on the channel's `parked_recv` queue, the cancellation is
/// observed on the next unpark cycle and the function returns `None`
/// (disc=1).
///
/// `ctx_handle` is a context handle a compiled program minted, or null
/// for an unconditional [`gos_rt_chan_recv_option`].
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_chan_recv_ctx_option(
    c: *mut GosChan,
    ctx_handle: *const super::context::GosCtx,
) -> i128 {
    // SAFETY: a channel argument is null or a live channel or `Receiver` end.
    let c = unsafe { chan_of(c) };
    ffi_entry_passthrough!({
        // SAFETY: `c` is this shim's argument, null or live for the call (C-ABI contract).
        let (disc, payload) = unsafe { chan_recv_ctx_handle(c, ctx_handle) };
        crate::c_abi::result::pack_result(disc, payload)
    })
}

/// The same cancellation-aware receive as [`gos_rt_chan_recv_ctx_option`],
/// reporting through the status-plus-out-pointer convention of
/// [`gos_rt_chan_recv`]: `1` with the value stored through `out`, or `0`
/// for a closed channel or a cancelled context. A backend whose calling
/// convention for a two-word return is not under its own control reaches
/// the same receive through this shape.
///
/// # Safety
/// `out` must be writable for 8 bytes when non-null; `c` and `ctx_handle`
/// carry the same requirements as [`gos_rt_chan_recv_ctx_option`].
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_chan_recv_ctx(
    c: *mut GosChan,
    ctx_handle: *const super::context::GosCtx,
    out: *mut i64,
) -> i32 {
    // SAFETY: a channel argument is null or a live channel or `Receiver` end.
    let c = unsafe { chan_of(c) };
    ffi_entry_passthrough!({
        // SAFETY: `c` is this shim's argument, null or live for the call (C-ABI contract).
        let (disc, payload) = unsafe { chan_recv_ctx_handle(c, ctx_handle) };
        if disc == 0 {
            if !out.is_null() {
                // SAFETY: `out` is non-null (checked above) and addresses the caller's result
                // word (C-ABI contract).
                unsafe { out.write(payload) };
            }
            1
        } else {
            0
        }
    })
}

/// The element width of a channel whose receive lands in one `i64`. Every
/// channel compiled code builds carries one-word elements; a wider one reaching
/// a one-word receive is refused rather than written past its slot.
fn one_word_width(chan: &GosChan) -> usize {
    let width = chan.elem_bytes as usize;
    if width > std::mem::size_of::<i64>() {
        crate::c_abi::panic::panic_text(
            "channel element is wider than the word this receive holds",
        );
    }
    width
}

/// [`chan_recv_cancellable`] for a compiled program's context handle, where
/// `0` names no context.
///
/// # Safety
/// `c` is null or a live channel.
unsafe fn chan_recv_ctx_handle(
    c: *mut GosChan,
    ctx_handle: *const super::context::GosCtx,
) -> (i64, i64) {
    if ctx_handle.is_null() {
        // SAFETY: this `unsafe fn`'s caller passes `c` null or live, which
        // `gos_rt_chan_recv_option` accepts.
        let packed = unsafe { gos_rt_chan_recv_option(c) };
        return (
            (packed & 0xFFFF_FFFF_FFFF_FFFF) as u64 as i64,
            ((packed >> 64) as u64) as i64,
        );
    }
    // SAFETY: forwarded from this function's own contract.
    unsafe { chan_recv_cancellable(c, &RuntimeContext(ctx_handle.expose_provenance())) }
}

/// Receives a one-word value from `c` unless `source` fires first, answering
/// `(disc, payload)` where `disc` is `0` for a value and `1` for a closed
/// channel or a fired source.
///
/// # Safety
/// `c` is null or a live channel from `gos_rt_chan_new`.
pub unsafe fn chan_recv_cancellable(c: *mut GosChan, source: &impl CancelSource) -> (i64, i64) {
    // SAFETY: a channel argument is null or a live channel or `Receiver` end.
    let c = unsafe { chan_of(c) };
    {
        // Check before parking: an already-cancelled context
        // short-circuits without touching the channel.
        if source.is_cancelled() {
            return (1, 0);
        }
        if c.is_null() {
            return (1, 0);
        }
        // SAFETY: `c` is non-null (checked above), and this `unsafe fn`'s caller passes a live
        // channel.
        let chan = unsafe { &*c };
        let bytes_len = one_word_width(chan);
        let gid = crate::sched_global::current_gid();
        if let Some(g) = gid {
            source.register(g);
        }
        // The recv loop, re-checking the source after every wake: a
        // goroutine is unparked by a send or by the source firing, and an
        // OS thread is raised by either.
        let mut out_val = 0i64;
        let out_ptr = std::ptr::addr_of_mut!(out_val).cast::<u8>();
        let (result_disc, result_payload) = loop {
            let mut guard = chan.lock_buf();
            chan.sync_ready(storage_len(&guard));
            // SAFETY: `out_ptr` addresses the live local `out_val`, `bytes_len`
            // bytes wide.
            if let Some(consumed_id) = unsafe { pop_front(&mut guard, out_ptr, bytes_len) } {
                chan.sync_ready(storage_len(&guard));
                drop(guard);
                record_chan_handoff(chan);
                wake_send_after_consume(chan, consumed_id);
                break (0i64, out_val);
            }
            if chan.closed.load(Ordering::Acquire) {
                break (1i64, 0i64);
            }
            chan.recv_waiters.fetch_add(1, Ordering::AcqRel);
            crate::sched_global::adjust_channel_waiters(true);
            let _receiving = RecvWaiterGuard { chan };
            chan.sync_ready(storage_len(&guard));
            crate::sched_global::report_cancellable_wait_if_stuck("receive", source.not_fired());
            if gossamer_coro::in_goroutine() {
                // Keep the empty-buffer check and receiver registration in
                // one critical section, just like the unconditional recv
                // path. Cancellation does not change the channel wakeup
                // contract.
                let mut parked_as = None;
                let mut guard = Some(guard);
                crate::sched_global::park(crate::sched::ParkReason::Chan, |parker| {
                    parked_as = Some(parker.gid);
                    chan.recv_waiters.fetch_add(1, Ordering::AcqRel);
                    chan.parked_recv.lock().push_back(parker.gid);
                    drop(guard.take());
                });
                chan.recv_waiters.fetch_sub(1, Ordering::AcqRel);
                if let Some(g) = parked_as {
                    chan.parked_recv.lock().retain(|x| *x != g);
                }
                if source.is_cancelled() {
                    break (1i64, 0i64);
                }
            } else {
                // An OS thread sleeps on one signal that a value arriving,
                // the channel closing, and the source firing all raise.
                // Registered while `buf` is held, so a send after the empty
                // check above finds the waker.
                let signal = crate::wake::ThreadSignal::new();
                let waker = signal.waker();
                chan.wakers.register(&waker);
                source.watch(&waker);
                chan.recv_waiters.fetch_add(1, Ordering::AcqRel);
                drop(guard);
                if !source.is_cancelled() {
                    signal.wait();
                }
                chan.recv_waiters.fetch_sub(1, Ordering::AcqRel);
                chan.wakers.deregister(&waker);
                source.unwatch(&waker);
                if source.is_cancelled() {
                    break (1i64, 0i64);
                }
            }
        };
        if let Some(g) = gid {
            source.deregister(g);
        }
        (result_disc, result_payload)
    }
}

fn storage_len(storage: &ChanStorage) -> usize {
    match storage {
        ChanStorage::I64(d) => d.len(),
        ChanStorage::Bytes(d) => d.len(),
    }
}

fn storage_contains_id(storage: &ChanStorage, id: u64) -> bool {
    match storage {
        ChanStorage::I64(d) => d.iter().any(|(msg_id, _)| *msg_id == id),
        ChanStorage::Bytes(d) => d.iter().any(|(msg_id, _)| *msg_id == id),
    }
}

/// Removes the value queued under `id`, answering its element word.
fn take_by_id(storage: &mut ChanStorage, id: u64) -> Option<i64> {
    match storage {
        ChanStorage::I64(d) => {
            let at = d.iter().position(|(msg_id, _)| *msg_id == id)?;
            d.remove(at).map(|(_, word)| word)
        }
        ChanStorage::Bytes(d) => {
            let at = d.iter().position(|(msg_id, _)| *msg_id == id)?;
            d.remove(at).map(|(_, bytes)| {
                let mut tmp = [0u8; 8];
                let n = bytes.len().min(8);
                tmp[..n].copy_from_slice(&bytes[..n]);
                i64::from_ne_bytes(tmp)
            })
        }
    }
}

/// The element word an element's first eight bytes hold: the word whose share
/// a send minted.
///
/// # Safety
///
/// `val` addresses at least eight readable bytes.
unsafe fn element_word(val: *const u8) -> i64 {
    let mut tmp = [0u8; 8];
    // SAFETY: `val` addresses eight readable bytes (this function's contract).
    unsafe { std::ptr::copy_nonoverlapping(val, tmp.as_mut_ptr(), 8) };
    i64::from_ne_bytes(tmp)
}

/// # Safety
///
/// `val` addresses `bytes_len` readable bytes.
unsafe fn push_back(storage: &mut ChanStorage, id: u64, val: *const u8, bytes_len: usize) {
    match storage {
        ChanStorage::I64(deque) => {
            // Read 8 bytes from `val` into an i64 in a way that
            // doesn't assume natural alignment of the source.
            let mut tmp = [0u8; 8];
            // SAFETY: a word-wide channel's elements are 8 bytes, so `val` addresses 8 readable
            // bytes (this `unsafe fn`'s contract).
            unsafe {
                std::ptr::copy_nonoverlapping(val, tmp.as_mut_ptr(), 8);
            }
            deque.push_back((id, i64::from_ne_bytes(tmp)));
        }
        ChanStorage::Bytes(deque) => {
            let mut data = vec![0u8; bytes_len];
            // SAFETY: `val` addresses `bytes_len` readable bytes (this `unsafe fn`'s contract),
            // and `data` holds as many.
            unsafe {
                std::ptr::copy_nonoverlapping(val, data.as_mut_ptr(), bytes_len);
            }
            deque.push_back((id, data));
        }
    }
}

/// Moves the front value into `out`, returning its send id so the
/// caller can wake the sender that queued it. `None` when empty.
///
/// # Safety
///
/// `out` addresses `bytes_len` writable bytes.
unsafe fn pop_front(storage: &mut ChanStorage, out: *mut u8, bytes_len: usize) -> Option<u64> {
    match storage {
        ChanStorage::I64(deque) => deque.pop_front().map(|(id, n)| {
            let bytes = n.to_ne_bytes();
            // SAFETY: a word-wide channel's elements are 8 bytes, so `out` addresses 8 writable
            // bytes (this `unsafe fn`'s contract).
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, 8);
            }
            id
        }),
        ChanStorage::Bytes(deque) => deque.pop_front().map(|(id, item)| {
            // SAFETY: `out` addresses `bytes_len` writable bytes (this `unsafe fn`'s contract),
            // and the queued item holds as many.
            unsafe {
                std::ptr::copy_nonoverlapping(item.as_ptr(), out, bytes_len);
            }
            id
        }),
    }
}

/// Records the sender->receiver synchronisation edge into the race
/// detector. Called immediately after a successful recv. No-op
/// when the race detector is disabled.
/// Records the sending goroutine for the race detector, which reads it at
/// the handoff. Without the detector the shared word is left alone.
fn record_sender(chan: &GosChan) {
    if crate::race::is_enabled() {
        chan.last_sender
            .store(i64::from(crate::race::current_gid()), Ordering::Release);
    }
}

fn record_chan_handoff(chan: &GosChan) {
    if !crate::race::is_enabled() {
        return;
    }
    let from = chan.last_sender.load(Ordering::Acquire);
    if from < 0 {
        return;
    }
    let to = crate::race::current_gid();
    crate::race::record_sync(u32::try_from(from).unwrap_or(0), to);
}

/// Closes `chan` if it is not already closed, returning `true` when
/// this call performed the close and `false` when it was already
/// closed. Never panics: the reclamation path (`gos_rt_chan_drop`)
/// closes through here so a channel the user already closed
/// explicitly is reclaimed without a spurious double-close panic.
pub(crate) fn chan_close_idempotent(chan: &GosChan) -> bool {
    if chan.closed.swap(true, Ordering::AcqRel) {
        return false;
    }
    // A close releases every waiter, so the channel becomes one that can
    // make progress. Recording that before the wake keeps a waiter elsewhere
    // from reading the program as stuck while these waiters are on their way
    // to being resumed.
    {
        let queued = storage_len(&chan.lock_buf());
        chan.sync_ready(queued);
    }
    wake_all(chan);
    true
}

/// Closes a channel. Returns `0` on success and `-1` if `c` is null.
/// Closing an already-closed channel panics with
/// `close of closed channel`, matching Go. The panic is
/// goroutine-scoped (via `gos_rt_panic`): it unwinds to the
/// coroutine boundary inside a spawned goroutine (isolating only
/// that goroutine) and exits 101 on the main goroutine - it never
/// aborts the whole process. Callers may ignore the return value.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_chan_close(c: *mut GosChan) -> i32 {
    // SAFETY: a channel argument is null or a live channel or `Receiver` end.
    let c = unsafe { chan_of(c) };
    // `None` = null channel, `Some(false)` = already closed. The close
    // itself runs under the FFI catch-guard; the double-close panic is
    // raised below, *outside* the guard, so a goroutine-scoped unwind
    // reaches the coroutine boundary instead of being swallowed and
    // converted to an FFI-entry sentinel.
    let outcome = ffi_entry!({
        if c.is_null() {
            None
        } else {
            // SAFETY: `c` is non-null (checked above) and live for the call (C-ABI contract).
            Some(chan_close_idempotent(unsafe { &*c }))
        }
    });
    match outcome {
        None => -1,
        Some(true) => 0,
        Some(false) => {
            super::panic::panic_text("close of closed channel");
        }
    }
}

/// Gives back this caller's share of a channel; the last share runs its
/// teardown.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_chan_drop(c: *mut GosChan) {
    ffi_entry!({
        if c.is_null() {
            return;
        }
        // SAFETY: `c` is a live channel this caller holds a reference to.
        unsafe { chan_release(c) };
    });
}

/// Records what a queued element word owns, so the channel can give the share
/// back for a value nobody receives. Emitted at each send, where the element's
/// type is known; writing the same kind again is the common case.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_chan_set_elem_kind(c: *mut GosChan, kind: i64) {
    // SAFETY: a channel argument is null or a live channel or `Receiver` end.
    let c = unsafe { chan_of(c) };
    ffi_entry!({
        if c.is_null() {
            return;
        }
        // SAFETY: `c` is a handle from compiled code, checked non-null above and live for the whole call.
        let chan = unsafe { &*c };
        // Every send of the channel records the same kind, so only the first
        // writes the word the receiving side also reads.
        if chan.elem_kind.load(Ordering::Relaxed) != kind {
            chan.elem_kind.store(kind, Ordering::Relaxed);
        }
    });
}

/// Records the ownership descriptor of an aggregate element's slots.
///
/// The channel carries a heap copy of the aggregate, so a value nobody
/// receives holds a share of every heap field in it. The descriptor is what
/// the teardown walks to give those back.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_chan_set_elem_desc(c: *mut GosChan, desc: *const std::ffi::c_char) {
    // SAFETY: a channel argument is null or a live channel or `Receiver` end.
    let c = unsafe { chan_of(c) };
    ffi_entry!({
        if c.is_null() || desc.is_null() {
            return;
        }
        // SAFETY: `c` is a handle from compiled code, checked non-null above and live for the whole call.
        let chan = unsafe { &*c };
        // A channel carries one element type, so the first send's descriptor
        // is every send's.
        chan.elem_desc.get_or_init(|| {
            // SAFETY: `desc` is the descriptor string the compiler emitted for
            // this element type; read through the length header like any
            // other string argument.
            unsafe { crate::c_abi::string::gos_str_arg_bytes(desc) }.into()
        });
    });
}

/// Records the copy layout of the value a goroutine returns, on the channel of
/// its join handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_chan_set_result_meta(c: *mut GosChan, meta: *const i64) {
    // SAFETY: a channel argument is null or a live channel or `Receiver` end.
    let c = unsafe { chan_of(c) };
    ffi_entry!({
        if c.is_null() {
            return;
        }
        // SAFETY: `c` is a handle from compiled code, checked non-null above and live for the whole call.
        unsafe { &*c }
            .result_meta
            .store(meta.cast_mut(), Ordering::Release);
    });
}

/// What the spawn site recorded about the value a goroutine returns: its
/// descriptor and its copy layout.
///
/// # Safety
///
/// `c` is a live channel.
pub(super) unsafe fn result_shape<'a>(c: *mut GosChan) -> (&'a [u8], *const i64) {
    // SAFETY: a channel argument is a live channel or `Receiver` end (this function's contract).
    let chan = unsafe { &*chan_of(c) };
    (
        chan.elem_desc.get().map_or(&[][..], |desc| &desc[..]),
        chan.result_meta.load(Ordering::Acquire),
    )
}

/// The element kind of the boxed outcome a goroutine leaves for `join`.
pub(super) const OUTCOME_ELEM: i64 = 5;

/// The element kind a descriptor character stands for, 0 when the slot owns
/// nothing.
pub(super) fn elem_kind_of(slot: u8) -> i64 {
    match slot {
        b'S' => 1,
        b'V' => 2,
        b'R' => 3,
        b'J' => 4,
        b'M' => 6,
        b'E' => 7,
        b'D' => 8,
        _ => 0,
    }
}

/// Gives back the shares an aggregate element's slots hold, then the copy the
/// channel carries.
///
/// # Safety
///
/// A non-zero `base` addresses a live heap copy laid out as `desc` describes,
/// holding the shares this releases.
unsafe fn release_aggregate(base: i64, desc: &[u8]) {
    if base == 0 {
        return;
    }
    for (slot, kind) in desc.iter().enumerate() {
        let word_at = (base as usize).wrapping_add(slot * 8) as *const i64;
        // SAFETY: the descriptor has one character per slot of the heap copy
        // the send made, so every offset it names is inside that allocation.
        let word = unsafe { std::ptr::read_unaligned(word_at) };
        let shape = elem_kind_of(*kind);
        if shape == 0 {
            continue;
        }
        // SAFETY: the slot's descriptor character names the shape of the
        // share the send stored in it.
        unsafe { release_elem(shape, word) };
    }
    // SAFETY: `base` is the counted heap copy the send made.
    unsafe { release_elem(3, base) };
}

/// Gives back the share the send minted for one queued element word.
///
/// # Safety
///
/// A non-zero `word` is a value of the shape `kind` names, holding the share
/// this releases.
pub(super) unsafe fn release_elem(kind: i64, word: i64) {
    if word == 0 {
        return;
    }
    match kind {
        // SAFETY: the kind is the static type of what the send put in the
        // queue, so the word is a body of exactly that shape.
        1 => unsafe {
            crate::c_abi::string::gos_rt_str_free_typed(word as usize as *mut std::ffi::c_char);
        },
        // SAFETY: a kind-`2` word is a `Vec` holding the share the send minted (this `unsafe
        // fn`'s contract).
        2 => unsafe {
            crate::c_abi::gos_rt_vec_free(word as usize as *mut crate::c_abi::vec::GosVec);
        },
        // SAFETY: a kind-`3` word is a counted node holding the share the send minted (this
        // `unsafe fn`'s contract).
        3 => unsafe {
            crate::c_abi::rc::gos_rt_rc_release(word as usize as *mut u8);
        },
        // SAFETY: a kind-`4` word is a `json::Value` handle the send made for the channel (this
        // `unsafe fn`'s contract).
        4 => unsafe {
            crate::c_abi::json::gos_rt_json_free(word as usize as *mut crate::c_abi::json::GosJson);
        },
        // SAFETY: a kind-`6` word is a `Map` with a reference held for the receiver (this
        // `unsafe fn`'s contract).
        6 => unsafe {
            crate::c_abi::map::gos_rt_map_free(word as usize as *mut crate::c_abi::map::GosMap);
        },
        // SAFETY: as above, for a `Set`.
        7 => unsafe {
            crate::c_abi::map::gos_rt_set_free(word as usize as *mut crate::c_abi::set::GosSet);
        },
        // SAFETY: as above, for a `Deque`, `Queue`, or `Stack`.
        8 => unsafe {
            crate::c_abi::deque::gos_rt_deque_free(
                word as usize as *mut crate::c_abi::deque::GosDeque,
            );
        },
        _ => {}
    }
}

/// Records one more party reaching `chan`.
pub(crate) fn chan_retain(chan: &GosChan) {
    // SAFETY: `chan` is a live counted node the caller reaches through a share.
    unsafe { super::rc::gos_rt_rc_retain(std::ptr::from_ref(chan).cast_mut().cast()) };
}

/// Drops one party's share of `chan`; the last one runs its teardown.
///
/// # Safety
/// `chan` must be null or a live channel the caller holds a share of, and
/// the caller must not touch it again.
pub(crate) unsafe fn chan_release(chan: *mut GosChan) {
    // SAFETY: forwarded from this function's own contract.
    unsafe { super::rc::gos_rt_rc_release(chan.cast()) };
}

super::rc::managed_handle!(GosChan);

impl Drop for GosChan {
    /// Runs when the last share is given back. Nothing can be waiting on the
    /// channel then, since a waiter holds a share, so all that is left is
    /// the share each send minted for a value nobody received.
    fn drop(&mut self) {
        *self.closed.get_mut() = true;
        // A channel counted as holding a ready handoff gives that count back:
        // nothing is left to complete it.
        if *self.counted_ready.get_mut() {
            crate::sched_global::adjust_pending_handoffs(false);
        }
        let kind = *self.elem_kind.get_mut();
        if kind == 0 {
            return;
        }
        let queued: Vec<i64> = match self.buf.get_mut() {
            ChanStorage::I64(deque) => deque.iter().map(|(_, word)| *word).collect(),
            ChanStorage::Bytes(deque) => deque
                .iter()
                .filter(|(_, bytes)| bytes.len() >= 8)
                .map(|(_, bytes)| {
                    let mut tmp = [0u8; 8];
                    tmp.copy_from_slice(&bytes[..8]);
                    i64::from_ne_bytes(tmp)
                })
                .collect(),
        };
        let desc = self.elem_desc.take().unwrap_or_default();
        let meta = self.result_meta.load(Ordering::Acquire);
        for word in queued {
            // SAFETY: the kind and descriptor the send recorded name the shape
            // of the share it queued.
            unsafe { release_sent_word(kind, &desc, meta, word) };
        }
    }
}

/// Gives back the share a send minted for the element word `word`, of the
/// shape the send recorded as `kind`, `desc` and `meta`.
///
/// # Safety
///
/// A non-zero `word` is a value of that shape holding the share this releases.
unsafe fn release_sent_word(kind: i64, desc: &[u8], meta: *const i64, word: i64) {
    if kind == 3 && !desc.is_empty() {
        // SAFETY: the descriptor describes the copy the send made, which holds
        // the shares released here (this function's contract).
        unsafe { release_aggregate(word, desc) };
    } else if kind == OUTCOME_ELEM {
        if word != 0 {
            // SAFETY: a queued outcome is one no `join` received (this function's contract).
            unsafe { super::go::free_unjoined_outcome(word, desc, meta) };
        }
    } else {
        // SAFETY: the kind names the shape of the share (this function's contract).
        unsafe { release_elem(kind, word) };
    }
}

impl GosChan {
    /// Gives back the share an element a send prepared for this channel holds,
    /// for an element the channel never took.
    ///
    /// # Safety
    ///
    /// `element` is an element this channel's send sites prepared, holding the
    /// share their send minted.
    unsafe fn release_unsent(&self, element: &[u8]) {
        let kind = self.elem_kind.load(Ordering::Relaxed);
        let Some(word) = element
            .first_chunk::<8>()
            .map(|bytes| i64::from_ne_bytes(*bytes))
        else {
            return;
        };
        if kind == 0 {
            return;
        }
        let desc = self.elem_desc.get().map_or(&[][..], |d| &d[..]);
        // SAFETY: the kind and descriptor the send sites recorded name the
        // element's shape (this function's contract).
        unsafe { release_sent_word(kind, desc, self.result_meta.load(Ordering::Acquire), word) };
    }
}

// ---------------------------------------------------------------
// select { } multiplexing
// ---------------------------------------------------------------
//
// The compiled tiers lower a `select` to a builder: one `gos_rt_select_new`,
// one `gos_rt_select_arm_*` per arm in source order, then `gos_rt_select_wait`
// (poll + park), `gos_rt_chan_recv_selected` (what the chosen recv arm
// received), and `gos_rt_select_free`. This
// sequence-of-scalar-calls shape keeps the MIR lowering free of array
// construction while the transfer stays atomic inside `wait` (no
// recheck-after-return TOCTOU). Semantics match the VM walker: ready arms are
// polled in pseudo-random order, a recv arm is ready for a value or for the
// close of a drained channel as its pattern accepts (`Some(v)` / `None`), and
// the default arm fires only when nothing else is.

/// A recv arm's pattern takes a received value.
const RECV_TAKES_VALUE: i64 = 1;
/// A recv arm's pattern takes the close of a drained channel.
const RECV_TAKES_CLOSE: i64 = 2;

enum SelectArmRt {
    Recv(*mut GosChan, i64),
    /// The channel and the element the arm sends. The element holds a share
    /// of what it names until the channel takes it.
    Send(*mut GosChan, Vec<u8>),
    Default,
}

fn select_shuffle_indices(n: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..n).collect();
    if n <= 1 {
        return order;
    }
    #[cfg(not(target_arch = "wasm32"))]
    let mut x = {
        let nanos = crate::platform::system_time_now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0_u64, |d| d.as_nanos() as u64);
        nanos ^ 0xA076_1D64_78BD_642F
    };
    #[cfg(target_arch = "wasm32")]
    let mut x = {
        static SELECT_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        SELECT_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed) ^ 0xA076_1D64_78BD_642F
    };
    for i in (1..n).rev() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let j = (x as usize) % (i + 1);
        order.swap(i, j);
    }
    order
}

pub struct SelectBuilder {
    arms: Vec<SelectArmRt>,
    last_value: i64,
    last_closed: bool,
    /// The send arm whose element a channel took.
    sent: Option<usize>,
}

/// A builder holds a share of each arm's channel from the arm's registration
/// until it is freed, so a channel whose last other holder lets go while the
/// select waits stays alive for it. A send arm's element that no channel took
/// is still the builder's, so it is given back here.
impl Drop for SelectBuilder {
    fn drop(&mut self) {
        for (index, arm) in self.arms.iter().enumerate() {
            match arm {
                SelectArmRt::Recv(c, _) => {
                    // SAFETY: the arm's registration took this share.
                    unsafe { chan_release(*c) };
                }
                SelectArmRt::Send(c, element) => {
                    if self.sent != Some(index) && !c.is_null() {
                        // SAFETY: the arm's registration keeps the channel live
                        // until the release below, and the element holds the
                        // share its send minted.
                        unsafe { (*chan_of(*c)).release_unsent(element) };
                    }
                    // SAFETY: the arm's registration took this share.
                    unsafe { chan_release(*c) };
                }
                SelectArmRt::Default => {}
            }
        }
    }
}

/// Takes the builder's share of an arm's channel or `Receiver` end.
fn retain_arm(c: *mut GosChan) {
    if !c.is_null() {
        // SAFETY: an arm's channel or end is a live counted node for its
        // registration (C-ABI contract).
        unsafe { super::rc::gos_rt_rc_retain(c.cast()) };
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_select_new(n: i64) -> *mut SelectBuilder {
    ffi_entry!({
        let cap = usize::try_from(n).unwrap_or(0);
        Box::into_raw(Box::new(SelectBuilder {
            arms: Vec::with_capacity(cap),
            last_value: 0,
            last_closed: false,
            sent: None,
        }))
    })
}

/// Appends a recv arm on `c`. `accepts` is the mask of outcomes the arm's
/// pattern takes: `1` a received value, `2` the close of a drained channel.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_select_arm_recv(
    b: *mut SelectBuilder,
    c: *mut GosChan,
    accepts: i64,
) {
    ffi_entry!({
        if b.is_null() {
            return;
        }
        // The arm holds what it was handed - a `Receiver` end keeps the
        // channel's receiver alive while the select waits - and reaches the
        // channel through it.
        retain_arm(c);
        // SAFETY: `b` is a handle from compiled code, checked non-null above and live for the whole call.
        unsafe { &mut *b }.arms.push(SelectArmRt::Recv(c, accepts));
    });
}

/// Appends a send arm to a select builder: the channel `c` and the element
/// `val` points at, read as [`gos_rt_chan_send`] reads its element. The arm
/// keeps the share the element holds; the channel takes it if the arm fires,
/// and the builder gives it back when it is freed otherwise.
///
/// # Safety
/// `c` is null or a live channel, `val` is null or addresses the channel's
/// element width of readable bytes, and `b` is null or a live builder.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_chan_send_select_arm(
    c: *mut GosChan,
    val: *const u8,
    b: *mut SelectBuilder,
) {
    ffi_entry!({
        if b.is_null() {
            return;
        }
        // SAFETY: a channel argument is null or a live channel or end.
        let chan = unsafe { chan_of(c) };
        let width = if chan.is_null() {
            0
        } else {
            // SAFETY: a non-null arm channel is live for the call (C-ABI contract).
            unsafe { &*chan }.elem_bytes as usize
        };
        let element = if val.is_null() {
            vec![0; width]
        } else {
            // SAFETY: `val` addresses `width` readable bytes (this function's contract).
            unsafe { std::slice::from_raw_parts(val, width) }.to_vec()
        };
        retain_arm(c);
        // SAFETY: `b` is a handle from compiled code, checked non-null above and live for the whole call.
        unsafe { &mut *b }.arms.push(SelectArmRt::Send(c, element));
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_select_arm_default(b: *mut SelectBuilder) {
    ffi_entry!({
        if b.is_null() {
            return;
        }
        // SAFETY: `b` is a handle from compiled code, checked non-null above and live for the whole call.
        unsafe { &mut *b }.arms.push(SelectArmRt::Default);
    });
}

/// Checks whether a select arm became ready while the caller was publishing
/// its waiter registrations. The check happens after every arm is registered,
/// so a readiness transition cannot be lost between the main select poll and
/// suspension.
fn select_arm_is_ready(kind: u8, accepts: i64, chan: &GosChan) -> bool {
    let guard = chan.lock_buf();
    match kind {
        // Receive is ready for a queued value or a closed-and-drained channel,
        // whichever its pattern takes.
        0 if storage_len(&guard) != 0 => accepts & RECV_TAKES_VALUE != 0,
        0 => accepts & RECV_TAKES_CLOSE != 0 && chan.closed.load(Ordering::Acquire),
        // Send is ready when buffer space exists. An unbuffered send instead
        // needs a receiver that has already published its interest.
        1 if chan.cap == 0 => {
            chan.recv_waiters.load(Ordering::Acquire) > 0 || !chan.parked_recv.lock().is_empty()
        }
        1 => chan.cap < 0 || (storage_len(&guard) as i64) < chan.cap,
        _ => false,
    }
}

/// Passes on the wakes a select used up without taking from their channels.
///
/// A send or a consume wakes one parked waiter of the channel. When that
/// waiter is a select which then takes another arm, the value or room it was
/// woken for is still there, and the channel's other waiters stay parked.
/// Each arm but `chosen` that is still ready wakes one waiter of its channel.
fn pass_on_wakes(arms: &[(u8, *mut GosChan, i64)], chosen: usize) {
    for (index, (kind, c, v)) in arms.iter().enumerate() {
        if index == chosen || c.is_null() {
            continue;
        }
        // SAFETY: a non-null arm channel is live for the select (C-ABI contract).
        let chan = unsafe { &**c };
        if !select_arm_is_ready(*kind, *v, chan) {
            continue;
        }
        match kind {
            0 => wake_one_recv(chan),
            1 => wake_send_after_consume(chan, ANY_SEND),
            _ => {}
        }
    }
}

/// Polls the registered arms in pseudo-random order, parking the goroutine until one
/// is ready when there is no default arm. Returns the chosen arm's source
/// index (the default arm's index when nothing else is ready), or -1 on a null
/// builder. The popped value of a chosen recv arm is stored for retrieval via
/// `gos_rt_chan_recv_selected`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_select_wait(b: *mut SelectBuilder) -> i64 {
    ffi_entry_passthrough!({
        if b.is_null() {
            return -1;
        }
        // SAFETY: `b` is a handle from compiled code, checked non-null above and live for the whole call.
        let builder = unsafe { &mut *b };
        // Snapshot (kind, chan, send_val or recv accepts) so the poll/park
        // loops don't hold a borrow of `builder` across the `last_value`
        // write. 0=recv, 1=send, 2=default. Raw pointers are Copy; the
        // snapshot is cheap.
        let arms: Vec<(u8, *mut GosChan, i64)> = builder
            .arms
            .iter()
            .map(|a| match a {
                // SAFETY: the arm holds a share of a live channel or `Receiver` end.
                SelectArmRt::Recv(c, accepts) => (0u8, unsafe { chan_of(*c) }, *accepts),
                SelectArmRt::Send(c, element) => {
                    // SAFETY: the arm holds a share of a live channel or `Sender` end.
                    let chan = unsafe { chan_of(*c) };
                    (1u8, chan, element.as_ptr() as i64)
                }
                SelectArmRt::Default => (2u8, std::ptr::null_mut(), 0i64),
            })
            .collect();
        let default_index = arms.iter().position(|(k, _, _)| *k == 2);
        // Set once the goroutine has parked: a wake may have been meant for an
        // arm this select then does not take.
        let mut woken = false;
        loop {
            for i in select_shuffle_indices(arms.len()) {
                let (kind, c, v) = arms[i];
                if kind == 0 {
                    if c.is_null() {
                        continue;
                    }
                    // SAFETY: a non-null arm channel is live for the select (C-ABI contract).
                    let chan = unsafe { &*c };
                    let width = one_word_width(chan);
                    let mut tmp = 0i64;
                    let mut guard = chan.lock_buf();
                    if v & RECV_TAKES_VALUE != 0 {
                        // SAFETY: `tmp` is a live local of `width` bytes.
                        if let Some(consumed_id) = unsafe {
                            pop_front(&mut guard, std::ptr::addr_of_mut!(tmp).cast::<u8>(), width)
                        } {
                            drop(guard);
                            record_chan_handoff(chan);
                            wake_send_after_consume(chan, consumed_id);
                            builder.last_value = tmp;
                            builder.last_closed = false;
                            if woken {
                                pass_on_wakes(&arms, i);
                            }
                            return i as i64;
                        }
                    }
                    // The close is an outcome only once the buffer is drained.
                    // Hold the `buf` lock while reading `closed` (same lock
                    // order as `gos_rt_chan_recv`) so an empty-then-closed
                    // transition is observed atomically.
                    if v & RECV_TAKES_CLOSE != 0
                        && storage_len(&guard) == 0
                        && chan.closed.load(Ordering::Acquire)
                    {
                        drop(guard);
                        builder.last_value = 0;
                        builder.last_closed = true;
                        if woken {
                            pass_on_wakes(&arms, i);
                        }
                        return i as i64;
                    }
                } else if kind == 1 {
                    if c.is_null() {
                        continue;
                    }
                    // SAFETY: `c` is a non-null arm channel, live for the select (C-ABI
                    // contract), and `v` addresses the arm's element, the channel's
                    // element width of bytes the builder keeps.
                    if unsafe { gos_rt_chan_try_send(c, v as usize as *const u8) } == 1 {
                        builder.sent = Some(i);
                        if woken {
                            pass_on_wakes(&arms, i);
                        }
                        return i as i64;
                    }
                }
            }
            if let Some(idx) = default_index {
                return idx as i64;
            }
            // A cancelled cohort makes every receive answer `None`, so a
            // select under cancellation resolves through its first recv arm
            // that takes the close instead of waiting for a partner that will
            // never come. The check sits after the poll above: an arm that is
            // already ready is taken, because cancellation ends the wait
            // rather than discarding a value the channel is holding. A select
            // with no such arm waits on its channels alone, as one that only
            // takes values does.
            let cancelled = super::cohort::current_is_cancelled();
            if cancelled
                && let Some(index) = arms
                    .iter()
                    .position(|(kind, _, v)| *kind == 0 && v & RECV_TAKES_CLOSE != 0)
            {
                builder.last_value = 0;
                builder.last_closed = true;
                if woken {
                    pass_on_wakes(&arms, index);
                }
                return index as i64;
            }
            // Nothing ready, no default: block until a channel changes, then
            // re-poll. Mirrors the single-channel recv/send park discipline,
            // registering on every arm's queue so any sender/receiver wakes us.
            if gossamer_coro::in_goroutine() {
                // No arm can become ready if nothing is left to run.
                crate::sched_global::report_deadlock_if_stuck("select");
                let mut parked_as = None;
                let mut cohort_wait = 0i64;
                crate::sched_global::park(crate::sched::ParkReason::Chan, |parker| {
                    parked_as = Some(parker.gid);
                    if !cancelled {
                        cohort_wait = super::cohort::register_waiter(parker.gid);
                    }
                    for (kind, c, _) in &arms {
                        if c.is_null() {
                            continue;
                        }
                        // SAFETY: a non-null arm channel is live for the select (C-ABI contract).
                        let chan = unsafe { &**c };
                        if *kind == 0 {
                            chan.recv_waiters.fetch_add(1, Ordering::AcqRel);
                            chan.parked_recv.lock().push_back(parker.gid);
                        } else if *kind == 1 {
                            // A select send arm holds no queued value; it is
                            // waiting for the channel to become sendable.
                            chan.parked_send.lock().push_back(SendWaiter {
                                gid: parker.gid,
                                send_id: ANY_SEND,
                            });
                        }
                    }
                    // An arm may have become ready after the initial poll but
                    // before its waiter entry was published. Recheck after
                    // all entries exist; `unpark` records a pre-unpark wake
                    // until this coroutine has actually suspended.
                    if arms.iter().any(|(kind, c, v)| {
                        // SAFETY: a non-null arm channel is live for the select (C-ABI contract).
                        !c.is_null() && select_arm_is_ready(*kind, *v, unsafe { &**c })
                    }) {
                        crate::sched_global::unpark(parker.gid);
                    }
                });
                woken = true;
                if let Some(gid) = parked_as {
                    super::cohort::deregister_waiter(cohort_wait, gid);
                    for (kind, c, _) in &arms {
                        if c.is_null() {
                            continue;
                        }
                        // SAFETY: a non-null arm channel is live for the select (C-ABI contract).
                        let chan = unsafe { &**c };
                        if *kind == 0 {
                            chan.recv_waiters.fetch_sub(1, Ordering::AcqRel);
                            chan.parked_recv.lock().retain(|g| *g != gid);
                        } else if *kind == 1 {
                            chan.parked_send.lock().retain(|w| w.gid != gid);
                        }
                    }
                }
            } else {
                // An OS thread sleeps on one signal every arm's channel raises
                // when it changes, then re-polls the arms.
                if arms.iter().all(|(kind, c, _)| *kind == 2 || c.is_null()) {
                    return -1;
                }
                let signal = crate::wake::ThreadSignal::new();
                let waker = signal.waker();
                // Each receive arm counts this thread among its channel's
                // receivers, as a parked goroutine's select does, so a sender
                // arriving on any of them reads as a handoff rather than as a
                // program with nobody left to take the value.
                let waits: Vec<(u8, i64, &GosChan)> = arms
                    .iter()
                    .filter(|(kind, c, _)| *kind != 2 && !c.is_null())
                    // SAFETY: a non-null arm channel is live for the select (C-ABI contract).
                    .map(|(kind, c, v)| (*kind, *v, unsafe { &**c }))
                    .collect();
                for (kind, _, chan) in &waits {
                    let guard = chan.lock_buf();
                    if *kind == 0 {
                        chan.recv_waiters.fetch_add(1, Ordering::AcqRel);
                    }
                    chan.wakers.register(&waker);
                    chan.sync_ready(storage_len(&guard));
                }
                crate::sched_global::adjust_channel_waiters(true);
                crate::sched_global::report_deadlock_if_stuck("select");
                // An arm that became ready before its waker was registered
                // raised nothing, so the arms are read again before sleeping.
                let ready = waits
                    .iter()
                    .any(|(kind, v, chan)| select_arm_is_ready(*kind, *v, chan));
                if !ready {
                    signal.wait();
                }
                crate::sched_global::adjust_channel_waiters(false);
                for (kind, _, chan) in &waits {
                    let guard = chan.lock_buf();
                    if *kind == 0 {
                        chan.recv_waiters.fetch_sub(1, Ordering::AcqRel);
                    }
                    chan.wakers.deregister(&waker);
                    chan.sync_ready(storage_len(&guard));
                }
                crate::sched_global::end_main_wait();
            }
        }
    })
}

/// What the recv arm chosen by `gos_rt_select_wait` received, in the same form
/// as [`gos_rt_chan_recv_option`]: `Some(value)`, or `None` if the channel
/// was closed. The caller owns the value.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_chan_recv_selected(b: *mut SelectBuilder) -> i128 {
    ffi_entry!({
        // SAFETY: `b` is null or the live builder of this select (C-ABI contract).
        match unsafe { b.as_mut() } {
            Some(builder) if !builder.last_closed => {
                crate::c_abi::result::pack_result(0, std::mem::take(&mut builder.last_value))
            }
            _ => crate::c_abi::result::pack_result(1, 0),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_select_free(b: *mut SelectBuilder) {
    ffi_entry!({
        if b.is_null() {
            return;
        }
        // SAFETY: `b` is non-null (checked above), the builder `gos_rt_select_new` boxed, which
        // this call consumes (C-ABI contract).
        unsafe {
            drop(Box::from_raw(b));
        }
    });
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_send_arm_hands_its_share_over_only_when_it_fires() {
        // SAFETY: every pointer is a channel, builder, or counted node this
        // test made and still holds a share of.
        unsafe {
            let node = super::super::rc::gos_rt_rc_alloc(8, std::ptr::null());
            let word = node as i64;
            let chan = gos_rt_chan_new(8, 1);
            gos_rt_chan_set_elem_kind(chan, 3);

            // The arm fires: the channel holds the share the arm was given.
            super::super::rc::gos_rt_rc_retain(node);
            let b = gos_rt_select_new(2);
            gos_rt_chan_send_select_arm(chan, std::ptr::addr_of!(word).cast(), b);
            gos_rt_select_arm_default(b);
            assert_eq!(gos_rt_select_wait(b), 0);
            gos_rt_select_free(b);
            assert_eq!(super::super::rc::rc_strong_count(node), 2);

            // The channel is full, so the arm does not fire and the builder
            // gives its share back.
            super::super::rc::gos_rt_rc_retain(node);
            let b = gos_rt_select_new(2);
            gos_rt_chan_send_select_arm(chan, std::ptr::addr_of!(word).cast(), b);
            gos_rt_select_arm_default(b);
            assert_eq!(gos_rt_select_wait(b), 1);
            gos_rt_select_free(b);
            assert_eq!(super::super::rc::rc_strong_count(node), 2);

            // The channel's teardown gives back the share it still holds.
            chan_release(chan);
            assert_eq!(super::super::rc::rc_strong_count(node), 1);
            super::super::rc::gos_rt_rc_release(node);
        }
    }

    #[test]
    fn a_new_channel_counts_its_shares_atomically() {
        // A runtime-made channel, such as a spawn's join handle, is released by
        // the goroutine on each end without passing through a capture.
        let chan = gos_rt_chan_new(8, 1);
        assert!(!chan.is_null());
        // SAFETY: `chan` is the live counted node just made.
        assert!(unsafe { super::super::rc::rc_payload_is_shared(chan.cast()) });
        // SAFETY: this test holds the channel's one share.
        unsafe { chan_release(chan) };
    }

    #[test]
    fn cap_zero_channel_send_waits_for_receiver() {
        let chan = gos_rt_chan_new(8, 0);
        assert!(!chan.is_null());
        let done = Arc::new(AtomicBool::new(false));
        let done_tx = Arc::clone(&done);
        let addr = chan as usize;
        let sender = std::thread::spawn(move || {
            let value = 77_i64;
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe {
                gos_rt_chan_send(addr as *mut GosChan, std::ptr::addr_of!(value).cast());
            }
            done_tx.store(true, Ordering::Release);
        });
        crate::platform::sleep(Duration::from_millis(20));
        assert!(
            !done.load(Ordering::Acquire),
            "unbuffered send returned before recv"
        );
        let mut out = 0_i64;
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let ok = unsafe { gos_rt_chan_recv(chan, std::ptr::addr_of_mut!(out).cast()) };
        assert_eq!(ok, 1);
        assert_eq!(out, 77);
        sender.join().expect("sender");
        assert!(done.load(Ordering::Acquire));
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { gos_rt_chan_drop(chan) };
    }

    #[test]
    fn consuming_a_value_releases_the_sender_that_queued_it() {
        let mut queue = std::collections::VecDeque::from(vec![
            SendWaiter {
                gid: crate::sched::Gid(7),
                send_id: 2,
            },
            SendWaiter {
                gid: crate::sched::Gid(3),
                send_id: 1,
            },
        ]);
        // Taking value 1 must release gid 3, which queued it - not the
        // longest-waiting sender, whose own value is still in the buffer.
        assert_eq!(
            take_released_senders(&mut queue, 1),
            vec![crate::sched::Gid(3)]
        );
        assert_eq!(
            queue.iter().map(|w| w.gid).collect::<Vec<_>>(),
            vec![crate::sched::Gid(7)]
        );
    }

    #[test]
    fn untagged_consumption_releases_the_longest_waiting_sender() {
        let mut queue = std::collections::VecDeque::from(vec![
            SendWaiter {
                gid: crate::sched::Gid(4),
                send_id: ANY_SEND,
            },
            SendWaiter {
                gid: crate::sched::Gid(5),
                send_id: ANY_SEND,
            },
        ]);
        assert_eq!(
            take_released_senders(&mut queue, ANY_SEND),
            vec![crate::sched::Gid(4)]
        );
        assert_eq!(queue.len(), 1);
    }

    #[test]
    fn a_tagged_consumption_also_releases_one_untagged_waiter() {
        let mut queue = std::collections::VecDeque::from(vec![
            SendWaiter {
                gid: crate::sched::Gid(9),
                send_id: ANY_SEND,
            },
            SendWaiter {
                gid: crate::sched::Gid(1),
                send_id: 4,
            },
        ]);
        assert_eq!(
            take_released_senders(&mut queue, 4),
            vec![crate::sched::Gid(1), crate::sched::Gid(9)]
        );
        assert!(queue.is_empty());
    }

    #[test]
    fn a_consumption_no_sender_is_waiting_for_releases_nobody() {
        let mut queue = std::collections::VecDeque::from(vec![SendWaiter {
            gid: crate::sched::Gid(2),
            send_id: 8,
        }]);
        assert!(take_released_senders(&mut queue, 3).is_empty());
        assert_eq!(queue.len(), 1);
    }

    #[test]
    fn every_unbuffered_sender_completes_under_a_single_receiver() {
        const SENDERS: i64 = 8;
        const PER_SENDER: i64 = 20;

        let chan = gos_rt_chan_new(8, 0);
        assert!(!chan.is_null());
        let addr = chan as usize;
        let senders: Vec<_> = (0..SENDERS)
            .map(|id| {
                std::thread::spawn(move || {
                    for i in 0..PER_SENDER {
                        let value = id * 100 + i;
                        // SAFETY: every pointer argument is a value this test built above and
                        // still holds live; a null one is accepted by the callee.
                        unsafe {
                            gos_rt_chan_send(
                                addr as *mut GosChan,
                                std::ptr::addr_of!(value).cast(),
                            );
                        }
                    }
                })
            })
            .collect();

        let mut sum = 0i64;
        for _ in 0..SENDERS * PER_SENDER {
            let mut out = 0i64;
            assert_eq!(
                // SAFETY: every pointer argument is a value this test built above and still holds
                // live; a null one is accepted by the callee.
                unsafe { gos_rt_chan_recv(chan, std::ptr::addr_of_mut!(out).cast()) },
                1
            );
            sum += out;
        }
        // Every send must have returned. A misrouted wake leaves one
        // sender blocked on a value that was already taken, and this join
        // never completes.
        for sender in senders {
            sender.join().expect("sender");
        }

        let expected: i64 = (0..SENDERS)
            .flat_map(|id| (0..PER_SENDER).map(move |i| id * 100 + i))
            .sum();
        assert_eq!(sum, expected);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { gos_rt_chan_drop(chan) };
    }

    #[test]
    fn cap_negative_channel_is_explicitly_unbounded() {
        let chan = gos_rt_chan_new(8, -1);
        assert!(!chan.is_null());
        let value = 11_i64;
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let sent = unsafe { gos_rt_chan_try_send(chan, std::ptr::addr_of!(value).cast()) };
        assert_eq!(sent, 1);
        let mut out = 0_i64;
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let got = unsafe { gos_rt_chan_try_recv(chan, std::ptr::addr_of_mut!(out).cast()) };
        assert_eq!(got, 1);
        assert_eq!(out, 11);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { gos_rt_chan_drop(chan) };
    }

    #[test]
    fn a_retained_channel_outlives_the_first_drop() {
        let chan = gos_rt_chan_new(8, 1);
        assert!(!chan.is_null());
        // SAFETY: `chan` is the channel constructed above, still live.
        unsafe { chan_retain(&*chan) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { gos_rt_chan_drop(chan) };
        // The second party still reaches the channel: sending and
        // receiving here would fault if the first drop had reclaimed it.
        let value = 5_i64;
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let sent = unsafe { gos_rt_chan_try_send(chan, std::ptr::addr_of!(value).cast()) };
        assert_eq!(sent, 1);
        let mut out = 0_i64;
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let got = unsafe { gos_rt_chan_try_recv(chan, std::ptr::addr_of_mut!(out).cast()) };
        assert_eq!(got, 1);
        assert_eq!(out, 5);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { gos_rt_chan_drop(chan) };
    }
}
