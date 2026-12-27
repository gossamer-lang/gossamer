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

use std::collections::VecDeque;

use parking_lot::Mutex;

use super::http_accept::LiveConn;
use super::http_server::{Bench, ConnScratch, HandlerCall, Resumed};
use crate::platform::Instant;
use crate::sched::multi::HostedWait;
use crate::sched::{Gid, ParkReason, Service};

/// How a goroutine's part in serving a connection ended.
pub(crate) enum Served {
    /// The connection is over.
    Ended,
    /// The connection waits for its next request.
    Rest(Box<dyn Connection>),
    /// The connection waits for its next request, on worker `to`.
    Move {
        to: usize,
        conn: Box<dyn Connection>,
    },
    /// A request switched the connection to another protocol, which this
    /// speaks until the connection ends.
    Upgraded(Box<dyn FnOnce() + Send>),
}

/// What [`Connection::begin`] found to do.
pub(crate) enum Begun {
    /// A whole request, read into the kit, for its handler to answer.
    Request(HandlerCall),
    /// Nothing has arrived, so the connection can rest.
    Rest,
    /// The connection is over.
    Ended,
    /// Something [`Connection::serve`] has to see to. What was read is in the
    /// kit.
    Serve,
}

/// How a connection goes on after [`Connection::conclude`].
pub(crate) enum Concluded {
    /// The answer is written. The next request may have arrived.
    Next,
    /// The answer is written, and the connection should wait for its next
    /// request on this worker.
    Move(usize),
    /// The connection is over.
    Ended,
    /// The answer is not written yet, and writing it may wait or run more of
    /// the program: [`Connection::resume`] goes on with it.
    Resume(Resumed),
}

/// A connection a serving goroutine answers requests on.
///
/// Most requests are read and answered without waiting, by
/// [`Connection::begin`] and [`Connection::conclude`] on the worker's own
/// stack. Neither suspends its goroutine nor runs any of the program. The rest
/// go through [`Connection::serve`], which may do both.
pub(crate) trait Connection: Send {
    /// Answers the requests that have arrived.
    fn serve(self: Box<Self>, kit: &mut ServerKit) -> Served;

    /// Reads the next request if it has arrived whole.
    fn begin(&mut self, _kit: &mut ServerKit, _bench: &mut Bench) -> Begun {
        Begun::Serve
    }

    /// Writes what the handler of `call` answered.
    fn conclude(
        &mut self,
        _call: &HandlerCall,
        result: i128,
        _kit: &mut ServerKit,
        _bench: &mut Bench,
    ) -> Concluded {
        Concluded::Resume(Resumed::Handled(Ok(result)))
    }

    /// Finishes the answer to `call`, then answers the requests that have
    /// arrived since.
    fn resume(
        self: Box<Self>,
        _call: HandlerCall,
        _resumed: Resumed,
        kit: &mut ServerKit,
    ) -> Served {
        self.serve(kit)
    }

    /// Where the connection waits for its next request and until when, or
    /// `None` when it cannot wait.
    fn resting_place(&mut self) -> Option<(crate::netpoll::RestingPlace, Option<Instant>)>;

    /// Ends the connection when nothing can serve it.
    fn refuse(self: Box<Self>) {}
}

/// What a serving goroutine keeps from one request to the next, whichever
/// connections they arrive on.
#[derive(Default)]
pub(crate) struct ServerKit(Option<Box<ConnScratch>>);

impl ServerKit {
    pub(crate) fn scratch(&mut self) -> &mut ConnScratch {
        self.0.get_or_insert_with(|| Box::new(ConnScratch::new()))
    }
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
    /// Whether connections wait that no goroutine is about to look at.
    fn needs_server(&self) -> bool {
        !self.ready.is_empty() && !self.called && self.returning == 0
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

    /// Adds the connections in `arrived`, which is left empty.
    /// [`Desk::call_server`] must follow.
    pub(crate) fn arrive_all(&self, arrived: &mut Vec<Open>) {
        if arrived.is_empty() {
            return;
        }
        // Each is served once those before it are, which is time enough for
        // its state to reach the cache.
        for open in &*arrived {
            let conn = std::ptr::from_ref(&*open.conn).cast::<u8>().addr();
            crate::platform::prefetch(conn..conn + size_of_val(&*open.conn));
        }
        self.state.lock().ready.extend(arrived.drain(..));
    }

    /// How many connections wait for a goroutine.
    pub(crate) fn waiting(&self) -> usize {
        self.state.lock().ready.len()
    }

    /// Has a goroutine look at the waiting connections, unless one is about to
    /// already.
    pub(crate) fn call_server(&'static self) {
        {
            let mut state = self.state.lock();
            if !state.needs_server() {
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
            std::mem::take(&mut state.ready)
        };
        for open in refused {
            open.conn.refuse();
        }
    }

    /// Serves connections on this goroutine for as long as it is of use.
    ///
    /// The goroutine's stack holds this loop and a handler. What lies between
    /// two handlers happens in one visit to the worker's stack, so a handler
    /// that waits leaves little behind to go cold.
    fn serve(&'static self, mut kit: ServerKit) {
        let _serving = Serving::enter(self);
        let mut burst = 0;
        let mut work = Work::Nothing;
        let mut result = 0;
        loop {
            let turn = gossamer_coro::on_worker_stack(|| {
                self.turn(&mut kit, &mut work, result, &mut burst)
            });
            match turn {
                Turn::Handle => {
                    let Work::Running(run) = &work else {
                        continue;
                    };
                    // SAFETY: `run` holds the open connection its call came
                    // from, and the kit is not used until the handler is done.
                    match unsafe { run.call.run() } {
                        Ok(answer) => result = answer,
                        Err(panic) => {
                            burst += 1;
                            go_on(&mut kit, &mut work, Some(Resumed::Handled(Err(panic))));
                        }
                    }
                }
                Turn::GoOn => {
                    burst += 1;
                    go_on(&mut kit, &mut work, None);
                }
                Turn::Idle => {
                    crate::sched::multi::count_served(std::mem::take(&mut burst));
                    if !self.wait_for_work() {
                        return;
                    }
                }
                Turn::GiveWay => {
                    crate::sched::multi::count_served(std::mem::take(&mut burst));
                    self.state.lock().returning += 1;
                    crate::sched_global::yield_goroutine();
                    self.state.lock().returning -= 1;
                }
            }
        }
    }

    /// Writes the answer of the request in `work`, if any, and finds the
    /// next request to run a handler for. Never suspends the goroutine.
    // Must not be inlined: its frame belongs on the worker's stack, and the
    // thread-local it reads is that of the thread running it now.
    #[inline(never)]
    fn turn(
        &'static self,
        kit: &mut ServerKit,
        work: &mut Work,
        result: i128,
        burst: &mut u32,
    ) -> Turn {
        BENCH.with_borrow_mut(|bench| {
            let mut next = None;
            if let Work::Running(mut run) = std::mem::take(work) {
                let conn = &mut run.open.conn;
                let memory = std::ptr::from_ref(&**conn).cast::<u8>().addr();
                run.call.fetch_ahead(memory..memory + size_of_val(&**conn));
                match conn.conclude(&run.call, result, kit, bench) {
                    Concluded::Next => next = Some(run.open),
                    Concluded::Ended => *burst += 1,
                    Concluded::Move(to) => {
                        *work = Work::Left(Left::Move(run.open, to));
                        return Turn::GoOn;
                    }
                    Concluded::Resume(resumed) => {
                        *work = Work::Left(Left::Resume(run, resumed));
                        return Turn::GoOn;
                    }
                }
            }
            loop {
                let mut open = if let Some(open) = next.take() {
                    open
                } else {
                    if *burst >= BURST {
                        return Turn::GiveWay;
                    }
                    let (taken, call) = {
                        let mut state = self.state.lock();
                        let taken = state.ready.pop_front();
                        (taken, state.needs_server())
                    };
                    let Some(open) = taken else {
                        return Turn::Idle;
                    };
                    if call {
                        self.call_server();
                    }
                    open
                };
                match open.conn.begin(kit, bench) {
                    Begun::Request(call) => {
                        *work = Work::Running(Running {
                            open,
                            call,
                            arena: crate::c_abi::rc::RequestArenaGuard::new(),
                        });
                        return Turn::Handle;
                    }
                    Begun::Rest => {
                        next = rest(open);
                        *burst += u32::from(next.is_none());
                    }
                    Begun::Ended => *burst += 1,
                    Begun::Serve => {
                        *work = Work::Left(Left::Serve(open));
                        return Turn::GoOn;
                    }
                }
            }
        })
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
                if !state.ready.is_empty() {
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
            if state.ready.is_empty() && state.conns > 0 {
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

thread_local! {
    /// The buffers this worker's connections read into and answer from.
    static BENCH: std::cell::RefCell<Bench> = std::cell::RefCell::default();
}

/// A connection whose request a handler answers.
struct Running {
    open: Open,
    call: HandlerCall,
    /// Closes the arena regions the handler left open, once its answer is
    /// written.
    arena: crate::c_abi::rc::RequestArenaGuard,
}

/// The connection a serving goroutine holds between two [`Desk::turn`]s.
#[derive(Default)]
enum Work {
    #[default]
    Nothing,
    Running(Running),
    Left(Left),
}

/// What a [`Desk::turn`] left for the goroutine's own stack, where it may
/// wait.
enum Left {
    /// [`Connection::serve`].
    Serve(Open),
    /// Hands the connection to this worker.
    Move(Open, usize),
    /// [`Connection::resume`].
    Resume(Running, Resumed),
}

/// What a serving goroutine does after a [`Desk::turn`].
enum Turn {
    /// Runs the handler of the connection in its [`Work`].
    Handle,
    /// Sees to what its [`Work`] was left with, in [`go_on`].
    GoOn,
    /// Waits until a connection is ready.
    Idle,
    /// Lets the others on its worker run.
    GiveWay,
}

/// Sees to what `work` was left with, or to `resumed` for the handler that
/// just ran.
// Must not be inlined: a goroutine whose handler waits would hold its frame.
#[cold]
#[inline(never)]
fn go_on(kit: &mut ServerKit, work: &mut Work, resumed: Option<Resumed>) {
    let left = match (std::mem::take(work), resumed) {
        (Work::Running(run), Some(resumed)) => Left::Resume(run, resumed),
        (Work::Left(left), _) => left,
        (Work::Nothing | Work::Running(_), _) => return,
    };
    match left {
        Left::Serve(Open { conn, seat }) => {
            let served = conn.serve(kit);
            carry_on(seat, served, kit);
        }
        Left::Move(Open { conn, seat }, to) => carry_on(seat, Served::Move { to, conn }, kit),
        Left::Resume(run, resumed) => {
            let Running { open, call, arena } = run;
            let Open { conn, seat } = open;
            let served = conn.resume(call, resumed, kit);
            drop(arena);
            carry_on(seat, served, kit);
        }
    }
}

/// Leaves `open` where it waits for its next request. Answers it back when
/// that has arrived already, and `None` once it rests or is over.
fn rest(mut open: Open) -> Option<Open> {
    let (place, until) = open.conn.resting_place()?;
    open.seat.move_to(place.desk());
    // SAFETY: `place` is the one `open` just answered.
    match unsafe { place.rest(open, until) } {
        Ok(()) | Err(crate::netpoll::Awake::TimedOut) => None,
        Err(crate::netpoll::Awake::Ready(open)) => Some(open),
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
            Served::Upgraded(run) => {
                // The new protocol may go on for long and uses none of it.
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
            Served::Rest(conn) => match rest(Open { conn, seat }) {
                Some(open) => open,
                None => return,
            },
        };
        seat = open.seat;
        served = open.conn.serve(kit);
    }
}
