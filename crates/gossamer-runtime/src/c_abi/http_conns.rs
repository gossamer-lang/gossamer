//! The goroutines that serve a server's connections.
//!
//! A connection waiting for its next request holds no goroutine: it rests in
//! its poller's entry for the socket ([`crate::netpoll::RestingPlace`]). Once
//! the socket is readable the poller puts the connection on its worker's
//! [`Desk`], and a serving goroutine answers it there. A few such goroutines
//! answer all of a worker's connections, the one that stopped last first, so
//! requests run on a stack and buffers the processor still has in its caches,
//! and an idle connection costs its own state alone.
//!
//! A handler may wait for as long as it likes. A goroutine that takes a
//! connection while more are ready has another one run behind it, which takes
//! the next connection as soon as the first waits.
//!
//! When several connections are ready at once, a goroutine reads them all,
//! answers them one after another, and writes all the responses together
//! ([`Batch`]), so the reads, the handlers, and the writes each run in a row,
//! and each row of reads or writes is one system call where the kernel has a
//! way ([`crate::batch_send`]). What was read stays on the desk, where any
//! goroutine that serves there can take it. No response waits for a handler
//! that waits: when the goroutine stops running, its worker writes the ones
//! it left ([`write_pending`]). Nor does one wait for a handler that takes
//! long: only requests for a route whose handler has been quick many times in
//! a row run while finished responses are held ([`QuickRoutes`]).

use std::collections::VecDeque;
use std::hint::cold_path;

use parking_lot::Mutex;

use super::http_accept::LiveConn;
use super::http_server::{ConnScratch, RawPeerSocket};
use crate::batch_send::{Arrived, QueuedRead, QueuedSend};
use crate::platform::Instant;
use crate::sched::multi::HostedWait;
use crate::sched::{Gid, ParkReason, Service};

/// How a goroutine's part in serving a connection ended.
pub(crate) enum Served {
    /// The connection is over.
    Ended,
    /// The connection waits for its next request.
    Rest(Box<dyn Connection>),
    /// The connection waits for its next request once the responses it left
    /// with its thread ([`hold_responses`]) are written to `socket`.
    Held {
        conn: Box<dyn Connection>,
        socket: RawPeerSocket,
    },
    /// The connection waits for its next request, on worker `to`.
    Move {
        to: usize,
        conn: Box<dyn Connection>,
    },
    /// A request switched the connection to another protocol, which this
    /// speaks until the connection ends.
    Upgraded(Box<dyn FnOnce() + Send>),
}

/// A connection a serving goroutine answers requests on.
pub(crate) trait Connection: Send {
    /// Answers the requests that have arrived.
    fn serve(self: Box<Self>, kit: &mut ServerKit) -> Served;

    /// Where the connection waits for its next request and until when, or
    /// `None` when it cannot wait.
    fn resting_place(&mut self) -> Option<(crate::netpoll::RestingPlace, Option<Instant>)>;

    /// Ends the connection when nothing can serve it.
    fn refuse(self: Box<Self>) {}

    /// The socket its goroutine may read for it, with those of the other
    /// connections that are ready, before any of them is served. `None` when
    /// the connection reads for itself.
    fn read_ahead_socket(&mut self) -> Option<RawPeerSocket> {
        None
    }

    /// Hears that `read` bytes were read from that socket, where `room` could
    /// have been.
    fn was_read_ahead(&mut self, _read: usize, _room: usize) {}

    /// Keeps `responses`, which its socket had no room for, to write when
    /// it is served next.
    fn keep_unsent(&mut self, _responses: &[u8]) {}

    /// Hears that the responses it left when it answered [`Served::Held`]
    /// were written by `now`, a coarse time. Answers `false` when the
    /// connection ends here.
    fn wrote_held(&mut self, _now: Instant) -> bool {
        true
    }
}

/// What a serving goroutine keeps from one request to the next, whichever
/// connections they arrive on.
#[derive(Default)]
pub(crate) struct ServerKit {
    scratch: Option<Box<ConnScratch>>,
    /// The bytes read ahead for the connection served next.
    pub(crate) input: Option<Vec<u8>>,
    /// Whether the connection served next may leave its responses unwritten
    /// ([`hold_responses`]), because more connections are answered before
    /// this goroutine waits.
    pub(crate) hold: bool,
    /// Storage for the connections read ahead together.
    read: VecDeque<ReadAhead>,
}

impl ServerKit {
    pub(crate) fn scratch(&mut self) -> &mut ConnScratch {
        self.scratch
            .get_or_insert_with(|| Box::new(ConnScratch::new()))
    }
}

/// A connection whose responses wait in a [`Batch`].
struct Held {
    conn: Box<dyn Connection>,
    seat: Seat,
    socket: RawPeerSocket,
    /// The end of its responses among the batch's.
    end: usize,
}

/// The connections the goroutine a thread runs has answered and not yet
/// written to, and the buffers its reads and writes go through.
///
/// A thread has one, for whichever goroutine it runs: [`write_pending`]
/// writes what is held when that goroutine stops running, so the next one
/// finds nothing of another's, and a goroutine that waits keeps no buffer.
#[derive(Default)]
struct Batch {
    /// Where a row of reads lands, a part for each connection.
    into: Vec<u8>,
    reads: Vec<QueuedRead>,
    /// Buffers for what is read ahead.
    spare: Vec<Vec<u8>>,
    /// The responses of `held`, in the order of `held`.
    out: Vec<u8>,
    held: Vec<Held>,
    sends: Vec<QueuedSend>,
    /// When the first of `held` was added.
    since: Option<Instant>,
    routes: QuickRoutes,
    /// The route of the request being answered, and when it began.
    running: Option<(u32, Instant)>,
    /// The desk whose connections were read last.
    desk: Option<&'static Desk>,
}

/// Which routes' handlers have been quick lately, as this thread ran them.
///
/// A route is a request's method and the first segment of its path: enough to
/// tell a site's endpoints apart without reading the request, and where it
/// puts two of them together, the slower decides.
struct QuickRoutes([(u32, u8); 64]);

impl Default for QuickRoutes {
    fn default() -> Self {
        Self([(0, 0); 64])
    }
}

impl QuickRoutes {
    /// The route the request that starts with `head` names.
    fn of(head: &[u8]) -> u32 {
        let mut route = 0x811c_9dc5_u32;
        let mut slashes = 0;
        for &byte in head.iter().take(64) {
            match byte {
                b'/' if slashes == 1 => break,
                b'/' => slashes = 1,
                b'?' | b'\r' | b'\n' => break,
                b' ' if slashes == 1 => break,
                _ => {}
            }
            route = (route ^ u32::from(byte)).wrapping_mul(0x0100_0193);
        }
        route
    }

    fn slot(&mut self, route: u32) -> &mut (u32, u8) {
        &mut self.0[(route >> 26) as usize]
    }

    /// Whether the last [`QUICK_RUNS`] requests for `route` were quick.
    fn is_quick(&mut self, route: u32) -> bool {
        *self.slot(route) == (route, QUICK_RUNS)
    }

    /// Takes in how long a request for `route` took.
    fn ran(&mut self, route: u32, took: std::time::Duration) {
        let slot = self.slot(route);
        *slot = match *slot {
            _ if took >= HELD_TIME => (route, 0),
            (known, runs) if known == route => (route, QUICK_RUNS.min(runs + 1)),
            _ => (route, 1),
        };
    }
}

/// A connection that was read ahead of its turn with what it sent, or with
/// `None` when it reads for itself.
type ReadAhead = (Open, Option<Vec<u8>>);

impl Batch {
    /// Reads `taken` in one go, and adds each connection that has something
    /// to serve to `read`. Answers the ones with nothing to read.
    fn read_ahead(
        &mut self,
        desk: &'static Desk,
        taken: &mut Vec<Open>,
        read: &mut VecDeque<ReadAhead>,
    ) -> Vec<Open> {
        self.desk = Some(desk);
        self.reads.clear();
        // Those that read for themselves may wait to, so they come last.
        let mut ahead = Vec::with_capacity(taken.len());
        let mut alone = Vec::new();
        for mut open in taken.drain(..) {
            if let Some(socket) = open.conn.read_ahead_socket() {
                let start = self.reads.len() * READ_AHEAD_BYTES;
                self.reads
                    .push(QueuedRead::new(socket, start, READ_AHEAD_BYTES));
                ahead.push(open);
            } else {
                alone.push(open);
            }
        }
        let room = self.reads.len() * READ_AHEAD_BYTES;
        if self.into.len() < room {
            self.into.resize(room, 0);
        }
        // SAFETY: each socket belongs to a connection in `ahead`, which keeps
        // it open, and a connection that names a socket to read ahead from
        // has a non-blocking stream socket.
        unsafe { crate::batch_send::read_batch(&mut self.into, &mut self.reads) };
        let mut quiet = Vec::new();
        for (mut open, done) in ahead.into_iter().zip(&self.reads) {
            match done.arrived {
                Some(Arrived::Bytes(n)) => {
                    open.conn.was_read_ahead(n, done.len);
                    let mut input = self.spare.pop().unwrap_or_default();
                    input.extend_from_slice(&self.into[done.start..done.start + n]);
                    read.push_back((open, Some(input)));
                }
                Some(Arrived::Nothing) | None => quiet.push(open),
                Some(Arrived::Ended) => {}
            }
        }
        read.extend(alone.into_iter().map(|open| (open, None)));
        quiet
    }

    /// Hears that a request for `route` runs next, after the one before it.
    /// Answers whether the finished responses may wait for it.
    fn begins(&mut self, route: u32, now: Instant) -> bool {
        self.ends(now);
        self.running = Some((route, now));
        self.routes.is_quick(route)
            && self
                .since
                .is_none_or(|since| now.duration_since(since) < HELD_TIME)
    }

    /// Takes in how long the request that ran took.
    fn ends(&mut self, now: Instant) {
        if let Some((route, began)) = self.running.take() {
            self.routes.ran(route, now.duration_since(began));
        }
    }

    /// Writes every response held without waiting, and sees each connection
    /// to where it waits for its next request. A connection whose socket did
    /// not take all of its responses, or that can be read again already, goes
    /// back to its desk, whose goroutines are told: it need not be the desk
    /// this thread serves.
    fn write(&mut self) {
        self.since = None;
        if self.held.is_empty() {
            return;
        }
        self.sends.clear();
        let mut start = 0;
        for held in &self.held {
            self.sends
                .push(QueuedSend::new(held.socket, start, held.end - start));
            start = held.end;
        }
        // SAFETY: each socket belongs to a connection in `held`, which keeps
        // it open, and a connection that holds responses here has a
        // non-blocking stream socket (`Served::Held`).
        unsafe { crate::batch_send::send_batch(&self.out, &mut self.sends) };
        let now = crate::platform::coarse_now();
        for (held, send) in self.held.drain(..).zip(&self.sends) {
            let Held {
                mut conn, mut seat, ..
            } = held;
            if send.sent < send.len {
                conn.keep_unsent(&self.out[send.start + send.sent..send.start + send.len]);
                if let Some(desk) = seat.desk {
                    desk.arrive(Open { conn, seat });
                    desk.call_server();
                }
                continue;
            }
            if !conn.wrote_held(now) {
                continue;
            }
            let Some((place, until)) = conn.resting_place() else {
                continue;
            };
            let desk = place.desk();
            seat.move_to(desk);
            if let Err(crate::netpoll::Awake::Ready(open)) =
                place.rest(Open { conn, seat }, until, now)
            {
                desk.arrive(open);
                desk.call_server();
            }
        }
        self.out.clear();
        super::http_server::release_idle_buffer(&mut self.out);
    }
}

thread_local! {
    static BATCH: std::cell::RefCell<Batch> = std::cell::RefCell::new(Batch::default());
}

// A goroutine can resume on another thread, so each use of the thread's batch
// stays in a function of its own, and none of them keeps hold of it across a
// call that can suspend.

/// Takes `responses` for the batch this thread is answering, if they are
/// small enough to be worth copying. The connection they belong to must then
/// answer [`Served::Held`].
#[inline(never)]
pub(crate) fn hold_responses(responses: &super::http_responses::Responses) -> bool {
    if responses.len() > HELD_RESPONSE_BYTES {
        return false;
    }
    BATCH.with_borrow_mut(|batch| responses.move_into(&mut batch.out));
    true
}

/// Adds a connection whose responses are the last in the batch, and answers
/// whether the batch should be written before more is added.
#[inline(never)]
fn held(conn: Box<dyn Connection>, socket: RawPeerSocket, seat: Seat) -> bool {
    BATCH.with_borrow_mut(|batch| {
        let end = batch.out.len();
        batch.held.push(Held {
            conn,
            seat,
            socket,
            end,
        });
        batch.since.get_or_insert_with(Instant::now);
        end >= HELD_BYTES
    })
}

/// [`Batch::begins`] for this thread, now.
#[inline(never)]
fn begins(route: u32) -> bool {
    BATCH.with_borrow_mut(|batch| batch.begins(route, Instant::now()))
}

/// [`Batch::ends`] for this thread, now.
#[inline(never)]
fn ends() {
    BATCH.with_borrow_mut(|batch| {
        if batch.running.is_some() {
            batch.ends(Instant::now());
        }
    });
}

/// Writes the responses of the connections that left them with this thread,
/// and sees each to where it waits for its next request.
#[inline(never)]
fn write_held() {
    BATCH.with_borrow_mut(Batch::write);
}

/// [`Batch::read_ahead`] for this thread.
#[inline(never)]
fn read_ahead(
    desk: &'static Desk,
    taken: &mut Vec<Open>,
    read: &mut VecDeque<ReadAhead>,
) -> Vec<Open> {
    BATCH.with_borrow_mut(|batch| batch.read_ahead(desk, taken, read))
}

/// Keeps a buffer a connection's input was read into for the next one.
#[inline(never)]
pub(crate) fn keep_spare(mut buf: Vec<u8>) {
    buf.clear();
    super::http_server::release_idle_buffer(&mut buf);
    BATCH.with_borrow_mut(|batch| {
        if batch.spare.len() < BURST as usize {
            batch.spare.push(buf);
        }
    });
}

/// Writes the responses held by the goroutine that just stopped running on
/// this thread, without waiting for any socket.
#[inline(never)]
pub(crate) fn write_pending() {
    // A thread on its way out runs no goroutine.
    let _ = BATCH.try_with(|batch| {
        // In use only by a goroutine that is running, which writes what it
        // holds itself.
        let Ok(mut batch) = batch.try_borrow_mut() else {
            return;
        };
        // A handler of a connection read ahead stopped to wait. It goes on
        // later, in time that is not this batch's.
        if batch.running.take().is_some()
            && let Some(desk) = batch.desk
        {
            desk.state.lock().one_by_one = ONE_BY_ONE;
        }
        if !batch.held.is_empty() {
            cold_path();
            batch.write();
        }
    });
}

/// An open connection's place among its server's and its worker's.
pub(crate) struct Seat {
    desk: Option<&'static Desk>,
    // Dropped before `_live`: once a server counts no connection, neither does
    // the program's exit.
    _open: crate::sched_global::OpenConnection,
    _live: LiveConn,
    /// A handler can reach a channel for as long as the connection is open,
    /// whether or not a goroutine serves it now.
    _actor: crate::sched_global::ExternalActor,
}

impl Seat {
    pub(crate) fn new(live: LiveConn) -> Self {
        Self {
            desk: None,
            _open: crate::sched_global::OpenConnection::enter(),
            _live: live,
            _actor: crate::sched_global::ExternalActor::enter(),
        }
    }

    /// Has `conn` served at `desk`, on a goroutine that serves there already
    /// when one is free.
    pub(crate) fn serve_at(mut self, desk: &'static Desk, conn: Box<dyn Connection>) {
        self.move_to(desk);
        desk.arrive(Open { conn, seat: self });
        desk.call_server();
    }

    /// Counts the connection at `desk` rather than where it was.
    fn move_to(&mut self, desk: &'static Desk) {
        if self.desk.is_some_and(|at| std::ptr::eq(at, desk)) {
            return;
        }
        if let Some(left) = self.desk.replace(desk) {
            left.leave();
        }
        desk.enter();
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        if let Some(desk) = self.desk {
            desk.leave();
        }
    }
}

/// An open connection no goroutine serves now.
pub(crate) struct Open {
    // Dropped first: the socket closes before the connection stops counting
    // as open.
    conn: Box<dyn Connection>,
    seat: Seat,
}

impl std::fmt::Debug for Open {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Open").finish_non_exhaustive()
    }
}

/// How many goroutines with nothing to serve a worker keeps for the next
/// requests. Handlers that wait need one each, and starting one costs more
/// than waking one.
const IDLE_SERVERS: usize = 64;

/// How many connections a goroutine serves before the others on its worker
/// get a turn.
const BURST: u32 = 32;

/// Unwritten responses past which a goroutine writes what it holds before it
/// answers the next connection.
const HELD_BYTES: usize = 16 * 1024;

/// The largest responses a connection leaves to be written with others'.
/// Larger ones cost more to copy than a write of their own.
pub(crate) const HELD_RESPONSE_BYTES: usize = 4 * 1024;

/// How much of what a connection sent is read ahead of its turn. A longer
/// request takes a read of its own for the rest.
const READ_AHEAD_BYTES: usize = 2 * 1024;

/// How many connections a worker reads as it serves them after a handler
/// waited. Handlers that wait come in runs, and each then has a goroutine of
/// its own, which gains nothing from having its request read for it.
const ONE_BY_ONE: u32 = 512;

/// How long a finished response may wait for the handlers of the connections
/// answered after it, and the time under which a handler is quick.
const HELD_TIME: std::time::Duration = std::time::Duration::from_micros(100);

/// How many requests for a route in a row must be quick before finished
/// responses wait for the next one.
const QUICK_RUNS: u8 = 64;

/// One worker's connections with something to read, and the goroutines
/// serving them.
pub(crate) struct Desk {
    /// The worker whose poller this belongs to, `None` for the poller of the
    /// threads outside the scheduler.
    index: Option<usize>,
    state: Mutex<DeskState>,
}

#[derive(Default)]
struct DeskState {
    ready: VecDeque<Open>,
    /// Connections read ahead of their turn, served before `ready`.
    read: VecDeque<ReadAhead>,
    /// Storage for the connections a goroutine takes together.
    taken: Vec<Open>,
    /// How many more connections are read as each is served, because a
    /// handler waited.
    one_by_one: u32,
    /// Goroutines parked until a connection is ready, last to park last.
    idle: Vec<Gid>,
    /// Goroutines serving here, the idle ones included.
    servers: usize,
    /// Open connections that rest here between requests.
    conns: usize,
    /// Whether a goroutine was started or woken for `ready` and has not looked
    /// at it yet. True whenever `ready` holds a connection no running
    /// goroutine is about to take.
    called: bool,
    /// Goroutines that gave way after a burst and look at `ready` again when
    /// their turn comes.
    returning: usize,
    /// Whether a goroutine waits for `ready` in its worker's place, inside the
    /// worker's poller.
    hosted: bool,
}

impl DeskState {
    /// Whether a connection waits for a goroutine.
    fn has_work(&self) -> bool {
        !self.ready.is_empty() || !self.read.is_empty()
    }
}

impl Desk {
    pub(crate) fn new(index: Option<usize>) -> Self {
        Self {
            index,
            state: Mutex::default(),
        }
    }

    /// Adds a connection that can be read from. [`Desk::call_server`] must
    /// follow.
    pub(crate) fn arrive(&self, open: Open) {
        self.state.lock().ready.push_back(open);
    }

    /// How many connections wait for a goroutine.
    pub(crate) fn waiting(&self) -> usize {
        let state = self.state.lock();
        state.ready.len() + state.read.len()
    }

    /// Has a goroutine look at the waiting connections, unless one is about to
    /// already.
    pub(crate) fn call_server(&'static self) {
        {
            let mut state = self.state.lock();
            if !state.has_work() || state.called || state.returning > 0 {
                return;
            }
            state.called = true;
            if state.hosted {
                drop(state);
                self.end_hosted_wait();
                return;
            }
            if let Some(gid) = state.idle.pop() {
                drop(state);
                crate::sched_global::unpark(gid);
                return;
            }
        }
        let serve = Box::new(move || {
            let _faults = crate::c_abi::panic::IsolatedFaults::enter();
            self.state.lock().called = false;
            self.serve(ServerKit::default());
        });
        let started = match self.index {
            Some(index) => {
                crate::sched_global::try_spawn_service_on(Service::Connections, index, serve)
            }
            None => crate::sched_global::try_spawn_service(Service::Connections, serve),
        };
        if started.is_some() {
            return;
        }
        let refused = {
            let mut state = self.state.lock();
            state.called = false;
            if state.servers > 0 {
                // One of them takes the connections once its handler returns.
                return;
            }
            let mut refused = std::mem::take(&mut state.ready);
            refused.extend(state.read.drain(..).map(|(open, _)| open));
            refused
        };
        for open in refused {
            open.conn.refuse();
        }
    }

    /// Serves connections on this goroutine for as long as it is of use.
    fn serve(&'static self, mut kit: ServerKit) {
        let _serving = Serving::enter(self);
        let mut burst = 0;
        loop {
            let (taken, more) = self.take(&mut kit);
            let Some(Open { conn, seat }) = taken else {
                ends();
                write_held();
                crate::sched::multi::count_served(std::mem::take(&mut burst));
                if !self.wait_for_work() {
                    return;
                }
                continue;
            };
            if more {
                self.call_server();
            }
            // A connection read with others is answered with them: its
            // response waits for theirs, though not for long.
            kit.hold = kit.input.is_some();
            let waits = kit
                .input
                .as_deref()
                .is_some_and(|input| begins(QuickRoutes::of(input)));
            if !waits {
                write_held();
            }
            carry_on(seat, conn.serve(&mut kit), &mut kit);
            burst += 1;
            if burst == BURST {
                ends();
                write_held();
                crate::sched::multi::count_served(std::mem::take(&mut burst));
                self.state.lock().returning += 1;
                crate::sched_global::yield_goroutine();
                self.state.lock().returning -= 1;
            }
        }
    }

    /// The next connection to serve, and whether more wait at the desk behind
    /// it. When several are ready, all are read first, so that their requests
    /// are answered one after another with no read or write between them.
    fn take(&'static self, kit: &mut ServerKit) -> (Option<Open>, bool) {
        loop {
            let mut taken = {
                let mut state = self.state.lock();
                if let Some((open, input)) = state.read.pop_front() {
                    kit.input = input;
                    return (Some(open), state.has_work());
                }
                if state.ready.len() < 2 || state.one_by_one > 0 {
                    state.one_by_one = state.one_by_one.saturating_sub(1);
                    let open = state.ready.pop_front();
                    return (open, !state.ready.is_empty());
                }
                let count = state.ready.len().min(BURST as usize);
                let mut taken = std::mem::take(&mut state.taken);
                taken.extend(state.ready.drain(..count));
                taken
            };
            let mut read = std::mem::take(&mut kit.read);
            let quiet = read_ahead(self, &mut taken, &mut read);
            {
                let mut state = self.state.lock();
                if state.taken.capacity() == 0 {
                    state.taken = taken;
                }
                state.read.append(&mut read);
            }
            kit.read = read;
            for open in quiet {
                carry_on(open.seat, Served::Rest(open.conn), kit);
            }
        }
    }

    /// Has the goroutine that waits in its worker's place look again.
    fn end_hosted_wait(&self) {
        if let Some(poller) = self.index.and_then(crate::netpoll::worker_poller) {
            poller.wake();
        }
    }

    /// Waits until a connection may be ready. Answers `false` when this
    /// goroutine should end instead.
    fn wait_for_work(&self) -> bool {
        // Connections arrive on the worker the desk belongs to; a goroutine
        // that serves here from another is only covering for it.
        let Some(poller) = self
            .index
            .filter(|&index| crate::sched::multi::current_worker_index() == Some(index))
            .and_then(crate::netpoll::worker_poller)
        else {
            return self.waiting() > 0;
        };
        loop {
            {
                let mut state = self.state.lock();
                if state.has_work() {
                    return true;
                }
                if state.conns == 0 || state.idle.len() >= IDLE_SERVERS {
                    return false;
                }
                state.hosted = true;
            }
            let wait = crate::sched::multi::wait_for_worker(poller);
            let mut state = self.state.lock();
            state.hosted = false;
            // This goroutine looks at the desk next, so none need be called.
            state.called = wait == HostedWait::GiveWay;
            match wait {
                HostedWait::Passed => {}
                HostedWait::GiveWay => {
                    drop(state);
                    crate::sched_global::yield_goroutine();
                    self.state.lock().called = false;
                    return true;
                }
                HostedWait::Busy => {
                    drop(state);
                    self.park_for_work();
                    return true;
                }
            }
        }
    }

    /// Parks until a connection may be ready, leaving the worker to others.
    fn park_for_work(&self) {
        let mut parked = None;
        crate::sched_global::park_on_own_poller(ParkReason::Io, |parker| {
            parked = Some(parker.gid);
            let mut state = self.state.lock();
            if !state.has_work() && state.conns > 0 {
                state.idle.push(parker.gid);
            } else {
                drop(state);
                crate::sched_global::unpark(parker.gid);
            }
        });
        let mut state = self.state.lock();
        // Whoever woke this goroutine took it off the list, unless the wake
        // was meant for an earlier wait.
        state.idle.retain(|gid| Some(*gid) != parked);
        state.called = false;
    }

    fn enter(&self) {
        self.state.lock().conns += 1;
        if let Some(index) = self.index {
            crate::sched_global::count_placed(index, true);
        }
    }

    /// The last connection to leave takes the idle goroutines with it.
    fn leave(&self) {
        let (idle, hosted) = {
            let mut state = self.state.lock();
            state.conns -= 1;
            if state.conns == 0 {
                (std::mem::take(&mut state.idle), state.hosted)
            } else {
                (Vec::new(), false)
            }
        };
        if hosted {
            self.end_hosted_wait();
        }
        if let Some(index) = self.index {
            crate::sched_global::count_placed(index, false);
        }
        for gid in idle {
            crate::sched_global::unpark(gid);
        }
    }
}

/// Counts a goroutine among those serving at a desk.
struct Serving(&'static Desk);

impl Serving {
    fn enter(desk: &'static Desk) -> Self {
        desk.state.lock().servers += 1;
        Self(desk)
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        self.0.state.lock().servers -= 1;
    }
}

/// Serves a new connection on this goroutine or thread, then others that are
/// ready on this worker.
pub(crate) fn serve_new(seat: Seat, first: impl FnOnce(&mut ServerKit) -> Served) {
    // One connection is one fault domain: a handler panic ends that request,
    // not the server.
    let _faults = crate::c_abi::panic::IsolatedFaults::enter();
    let mut kit = ServerKit::default();
    let served = first(&mut kit);
    carry_on(seat, served, &mut kit);
    if let Some(poller) =
        crate::sched::multi::current_worker_index().and_then(crate::netpoll::worker_poller)
    {
        poller.desk().serve(kit);
    }
}

/// Sees a connection to where `served` says it goes on.
#[inline]
fn carry_on(mut seat: Seat, mut served: Served, kit: &mut ServerKit) {
    loop {
        let open = match served {
            Served::Ended => return,
            Served::Held { conn, socket } => {
                if held(conn, socket, seat) {
                    write_held();
                }
                return;
            }
            Served::Upgraded(run) => {
                // The new protocol may go on for long and uses none of it.
                write_pending();
                *kit = ServerKit::default();
                run();
                return;
            }
            Served::Move { to, conn } => {
                let moved = super::http_accept::hand_over(
                    Open { conn, seat },
                    |Open { conn, seat }| serve_new(seat, |kit| conn.serve(kit)),
                    |task| {
                        crate::sched_global::try_spawn_service_on(Service::Connections, to, task)
                            .is_some()
                    },
                );
                match moved {
                    Ok(()) => return,
                    // No goroutine could be started, so the connection stays.
                    Err(kept) => kept,
                }
            }
            Served::Rest(mut conn) => {
                let Some((place, until)) = conn.resting_place() else {
                    return;
                };
                seat.move_to(place.desk());
                match place.rest(Open { conn, seat }, until, crate::platform::coarse_now()) {
                    Ok(()) => return,
                    Err(crate::netpoll::Awake::Ready(open)) => open,
                    Err(crate::netpoll::Awake::TimedOut(_closed)) => return,
                }
            }
        };
        seat = open.seat;
        served = open.conn.serve(kit);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::sync::Arc;

    fn connected() -> (std::net::TcpStream, std::net::TcpStream) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let client =
            std::net::TcpStream::connect(listener.local_addr().expect("addr")).expect("connect");
        let (server, _) = listener.accept().expect("accept");
        server.set_nonblocking(true).expect("nonblocking");
        (client, server)
    }

    /// What a connection has been told.
    #[derive(Debug, Default, Clone, PartialEq, Eq)]
    struct Heard {
        unsent: Vec<u8>,
        written: bool,
        served: bool,
    }

    /// A connection that records what its goroutine tells it.
    struct Recorded {
        /// Kept open for as long as the connection is.
        _socket: std::net::TcpStream,
        heard: Arc<Mutex<Heard>>,
    }

    impl Connection for Recorded {
        fn serve(self: Box<Self>, _kit: &mut ServerKit) -> Served {
            self.heard.lock().served = true;
            Served::Ended
        }

        fn resting_place(&mut self) -> Option<(crate::netpoll::RestingPlace, Option<Instant>)> {
            None
        }

        fn keep_unsent(&mut self, responses: &[u8]) {
            self.heard.lock().unsent.extend_from_slice(responses);
        }

        fn wrote_held(&mut self, _now: Instant) -> bool {
            self.heard.lock().written = true;
            true
        }
    }

    /// A connection at `desk` on `socket`, whose responses end at `end`.
    fn held(
        desk: &'static Desk,
        socket: std::net::TcpStream,
        end: usize,
    ) -> (Held, Arc<Mutex<Heard>>) {
        let heard = Arc::new(Mutex::new(Heard::default()));
        let raw = socket.as_raw_fd();
        let mut seat = Seat::new(LiveConn::alone());
        seat.move_to(desk);
        let held = Held {
            conn: Box::new(Recorded {
                _socket: socket,
                heard: Arc::clone(&heard),
            }),
            seat,
            socket: raw,
            end,
        };
        (held, heard)
    }

    #[test]
    #[cfg_attr(miri, ignore)] // opens sockets, which Miri does not model
    fn a_batch_writes_each_connection_its_responses_and_has_a_full_one_served_again() {
        let desk: &'static Desk = Box::leak(Box::new(Desk::new(None)));
        let (_quiet_client, full) = connected();
        let (mut reader, open) = connected();
        // Full once a pass sends nothing after the peer's window and the send
        // buffer have had time to settle.
        let zeros = vec![0_u8; 64 * 1024];
        loop {
            let mut took = false;
            while matches!((&full).write(&zeros), Ok(n) if n > 0) {
                took = true;
            }
            if !took {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let mut batch = Batch {
            out: b"firstsecond".to_vec(),
            ..Batch::default()
        };
        let (first, first_heard) = held(desk, full, 5);
        let (second, second_heard) = held(desk, open, 11);
        batch.held.extend([first, second]);

        batch.write();

        assert!(batch.out.is_empty() && batch.held.is_empty());
        let mut got = [0_u8; 6];
        reader.read_exact(&mut got).expect("read");
        assert_eq!(&got, b"second");
        let written = Heard {
            written: true,
            ..Heard::default()
        };
        assert_eq!(*second_heard.lock(), written);
        // This thread serves no desk, so another goroutine must be told.
        let until = Instant::now() + std::time::Duration::from_secs(10);
        while !first_heard.lock().served {
            assert!(Instant::now() < until, "the full connection is served");
            std::thread::yield_now();
        }
        let refused = Heard {
            unsent: b"first".to_vec(),
            written: false,
            served: true,
        };
        assert_eq!(*first_heard.lock(), refused);
    }

    #[test]
    fn a_route_is_its_method_and_the_first_segment_of_its_path() {
        let route = QuickRoutes::of;
        let first = route(b"GET /users/7?full=1 HTTP/1.1\r\nHost: x\r\n\r\n");
        assert_eq!(first, route(b"GET /users/8/posts HTTP/1.1\r\n\r\n"));
        assert_eq!(first, route(b"GET /users?page=2 HTTP/1.1\r\n\r\n"));
        assert_eq!(first, route(b"GET /users HTTP/1.1\r\n\r\n"));
        assert_ne!(first, route(b"POST /users HTTP/1.1\r\n\r\n"));
        assert_ne!(first, route(b"GET /report HTTP/1.1\r\n\r\n"));
    }

    #[test]
    fn responses_wait_only_for_a_route_that_has_been_quick_many_times() {
        let start = Instant::now();
        let quick = HELD_TIME / 100;
        let mut batch = Batch::default();
        let mut now = start;
        for _ in 0..QUICK_RUNS {
            assert!(!batch.begins(7, now), "it has not proved quick yet");
            now += quick;
        }
        assert!(batch.begins(7, now));
        // In a slot of its own: a route that shares one replaces the other.
        let unknown = u32::MAX;
        assert!(
            !batch.begins(unknown, now + quick),
            "nothing is known of it"
        );
        now += quick * 2;
        batch.since = Some(now);
        assert!(batch.begins(7, now + quick));
        assert!(
            !batch.begins(7, now + HELD_TIME),
            "a response has waited long enough"
        );
        batch.since = None;
        now += HELD_TIME;
        batch.ends(now + HELD_TIME * 2);
        now += HELD_TIME * 2;
        assert!(!batch.begins(7, now), "one slow run starts the count again");
    }
}
