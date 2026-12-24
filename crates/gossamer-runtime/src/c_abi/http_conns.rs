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
use super::http_server::ConnScratch;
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

/// A connection a serving goroutine answers requests on.
pub(crate) trait Connection: Send {
    /// Answers the requests that have arrived.
    fn serve(self: Box<Self>, kit: &mut ServerKit) -> Served;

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
        self.state.lock().ready.len()
    }

    /// Has a goroutine look at the waiting connections, unless one is about to
    /// already.
    pub(crate) fn call_server(&'static self) {
        {
            let mut state = self.state.lock();
            if state.ready.is_empty() || state.called || state.returning > 0 {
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
    fn serve(&'static self, mut kit: ServerKit) {
        let _serving = Serving::enter(self);
        let mut burst = 0;
        loop {
            let (taken, more) = {
                let mut state = self.state.lock();
                let taken = state.ready.pop_front();
                (taken, !state.ready.is_empty())
            };
            let Some(Open { conn, seat }) = taken else {
                crate::sched::multi::count_served(std::mem::take(&mut burst));
                if !self.wait_for_work() {
                    return;
                }
                continue;
            };
            if more {
                self.call_server();
            }
            let served = conn.serve(&mut kit);
            carry_on(seat, served, &mut kit);
            burst += 1;
            if burst == BURST {
                crate::sched::multi::count_served(std::mem::take(&mut burst));
                self.state.lock().returning += 1;
                crate::sched_global::yield_goroutine();
                self.state.lock().returning -= 1;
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
            Served::Rest(mut conn) => {
                let Some((place, until)) = conn.resting_place() else {
                    return;
                };
                seat.move_to(place.desk());
                match place.rest(Open { conn, seat }, until) {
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
