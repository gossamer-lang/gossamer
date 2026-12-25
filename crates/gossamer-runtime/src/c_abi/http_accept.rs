//! Accepting a server's connections.
//!
//! The thread that called `serve` accepts while connections come slowly. When
//! they come faster than it takes them, scheduler workers accept instead
//! ([`help`]), each keeping the connections it takes unless another has fewer.
//! The calling thread then only sees to it that connections are taken while
//! every one of those workers is busy, and accepts again once they stop.
//!
//! What serves an accepted connection from then on is in [`super::http_conns`].

use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::http_conns::{Connection, Seat, Served, ServerKit, serve_new};
use super::http_server::{
    ConnHome, RESPONSE_503_BYTES, configure_socket_timeouts, install_http_shutdown_signal_handler,
    register_http_shutdown_wake_addr,
};
use crate::accept::{AcceptBackoff, accept_error_is_transient};
use crate::sched::Service;

/// A connection as the listener answered it, in non-blocking mode.
pub(crate) struct Accepted {
    pub(crate) stream: TcpStream,
    pub(crate) peer: SocketAddr,
}

/// How one server treats the connections its listener answers.
pub(crate) struct Admission {
    pub(crate) home: ConnHome,
    /// The server's own shutdown flag, beside the process-wide one.
    pub(crate) shutdown: Option<Arc<AtomicBool>>,
    /// The most connections open at once.
    pub(crate) max_connections: Option<usize>,
    /// Serves one connection.
    // Each server entry point brings its own transport and limits.
    pub(crate) serve: Arc<Serve>,
}

/// Serves an accepted connection.
pub(crate) type Serve = dyn Fn(Accepted, &mut ServerKit) -> Served + Send + Sync;

/// Holds one place in a server's live-connection count, released on every
/// exit path including an unwind.
pub(crate) struct LiveConn(Arc<AtomicUsize>);

impl Drop for LiveConn {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
impl LiveConn {
    /// A place in a count of its own, for a connection no server accepted.
    pub(crate) fn alone() -> Self {
        Self(Arc::new(AtomicUsize::new(1)))
    }
}

/// Accepts on `listener` until the server shuts down. Answers `false` when the
/// listener itself failed. No connection is accepted once this returns.
pub(crate) fn accept_until_shutdown(listener: TcpListener, admission: Admission) -> bool {
    install_http_shutdown_signal_handler();
    let _wake_guard = listener
        .local_addr()
        .ok()
        .map(register_http_shutdown_wake_addr);
    // The loop itself can still admit a connection whose handler reaches a
    // channel, so it counts as an actor while it runs.
    let _actor = crate::sched_global::ExternalActor::enter();
    if listener.set_nonblocking(true).is_err() {
        return false;
    }
    #[cfg(target_os = "linux")]
    let Ok(help) = help::Help::new(&listener) else {
        return false;
    };
    let listening = Arc::new(Listening {
        admission,
        live: Arc::new(AtomicUsize::new(0)),
        #[cfg(target_os = "linux")]
        caller: std::sync::OnceLock::new(),
        #[cfg(target_os = "linux")]
        help,
    });
    let served = listening.accept(mio::net::TcpListener::from_std(listener));
    #[cfg(target_os = "linux")]
    listening.help.stop();
    // Dropped here with its listeners, so the port is given back on return.
    debug_assert_eq!(Arc::strong_count(&listening), 1);
    served
}

/// What the accept loops of one listener share.
struct Listening {
    admission: Admission,
    live: Arc<AtomicUsize>,
    /// Wakes the loop of the thread or goroutine that called `serve`.
    #[cfg(target_os = "linux")]
    caller: std::sync::OnceLock<CallerWake>,
    #[cfg(target_os = "linux")]
    help: help::Help,
}

/// What taking the next connection from the queue answered.
enum Taken {
    One(Accepted),
    /// No connection is waiting.
    Empty,
    /// A condition that passes, such as a full descriptor table.
    Refused,
    /// The listener answers no more connections.
    Broken,
}

/// Takes the next connection waiting on `listener`.
fn take(listener: &mio::net::TcpListener) -> Taken {
    loop {
        match listener.accept() {
            Ok((stream, peer)) => {
                return Taken::One(Accepted {
                    stream: TcpStream::from(stream),
                    peer,
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Taken::Empty,
            // A signal delivered to this thread - the scheduler's own
            // preemption among them - interrupts the call without touching
            // the listener, so it is asked again at once rather than paced
            // like a shortage.
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) if accept_error_is_transient(&e) => return Taken::Refused,
            Err(_) => return Taken::Broken,
        }
    }
}

impl Listening {
    fn closing(&self) -> bool {
        self.admission
            .shutdown
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
            || crate::sched_global::is_shutdown_requested()
    }

    /// The accept loop of the thread or goroutine that called `serve`.
    fn accept(self: &Arc<Self>, mut listener: mio::net::TcpListener) -> bool {
        let Ok(mut arrivals) = Arrivals::new(&mut listener) else {
            return false;
        };
        #[cfg(target_os = "linux")]
        match arrivals.wake() {
            Ok(wake) => drop(self.caller.set(wake)),
            Err(_) => return false,
        }
        let mut backoff = AcceptBackoff::new();
        // Counts the connections taken.
        let mut turn = 0_u32;
        #[cfg(target_os = "linux")]
        let mut burst = 0_u32;
        loop {
            #[cfg(target_os = "linux")]
            arrivals.begin_look();
            if self.closing() {
                return true;
            }
            #[cfg(target_os = "linux")]
            if !arrivals.standing_by && self.help.accepts() {
                if arrivals.stand_by(&listener).is_err() {
                    return false;
                }
                continue;
            }
            match take(&listener) {
                Taken::One(accepted) => {
                    backoff.reset();
                    if self.closing() {
                        let _ = accepted.stream.shutdown(Shutdown::Both);
                        return true;
                    }
                    turn = turn.wrapping_add(1);
                    self.start(accepted, turn);
                    #[cfg(target_os = "linux")]
                    {
                        burst += 1;
                        if burst >= help::BURST {
                            burst = 0;
                            help::start_one(self);
                        }
                    }
                }
                Taken::Empty => {
                    #[cfg(target_os = "linux")]
                    {
                        burst = burst.saturating_sub(1);
                    }
                    #[cfg(target_os = "linux")]
                    if arrivals.standing_by {
                        if self.stand_by(&mut arrivals, &listener).is_err() {
                            return false;
                        }
                        continue;
                    }
                    if arrivals.wait(&mut listener).is_err() {
                        return false;
                    }
                }
                Taken::Refused => backoff.settle(),
                Taken::Broken => return false,
            }
        }
    }

    /// Counts `accepted` among the server's connections, or refuses it when
    /// the server has as many as it may.
    fn admit(&self, accepted: Accepted) -> Option<(LiveConn, Accepted)> {
        if self
            .admission
            .max_connections
            .is_some_and(|max| self.live.load(Ordering::Acquire) >= max)
        {
            refuse(accepted.stream);
            return None;
        }
        self.live.fetch_add(1, Ordering::AcqRel);
        Some((LiveConn(Arc::clone(&self.live)), accepted))
    }

    /// Serves `accepted` on a worker's serving goroutines, or on a goroutine or
    /// thread of its own. Calls count `turn` up.
    fn start(&self, accepted: Accepted, turn: u32) {
        let Some((live, accepted)) = self.admit(accepted) else {
            return;
        };
        let desk = match self.admission.home {
            ConnHome::Goroutine => crate::sched_global::worker_for_connection(turn)
                .and_then(crate::netpoll::worker_poller)
                .map(crate::netpoll::Poller::desk),
            ConnHome::Thread => None,
        };
        let Some(desk) = desk else {
            self.start_anew((live, accepted));
            return;
        };
        let serve = Arc::clone(&self.admission.serve);
        Seat::new(live).serve_at(desk, Box::new(Unserved { accepted, serve }));
    }

    fn start_anew(&self, connection: (LiveConn, Accepted)) {
        let started = match self.admission.home {
            ConnHome::Goroutine => start_with(connection, &self.admission.serve, |task| {
                crate::sched_global::try_spawn_service(Service::Connections, task).is_some()
            }),
            ConnHome::Thread => {
                let stream = &connection.1.stream;
                let _ = stream.set_nonblocking(false);
                configure_socket_timeouts(stream);
                start_with(connection, &self.admission.serve, |task| {
                    std::thread::Builder::new()
                        .name("gos-http-conn".to_string())
                        .spawn(move || {
                            task();
                        })
                        .is_ok()
                })
            }
        };
        if let Err((_live, accepted)) = started {
            refuse(accepted.stream);
        }
    }
}

/// An accepted connection nothing has read from yet.
struct Unserved {
    accepted: Accepted,
    serve: Arc<Serve>,
}

impl Connection for Unserved {
    fn serve(self: Box<Self>, kit: &mut ServerKit) -> Served {
        let Self { accepted, serve } = *self;
        serve(accepted, kit)
    }

    fn resting_place(
        &mut self,
    ) -> Option<(
        crate::netpoll::RestingPlace,
        Option<crate::platform::Instant>,
    )> {
        None
    }

    fn refuse(self: Box<Self>) {
        refuse(self.accepted.stream);
    }
}

/// Answers 503 on a connection nothing can serve.
fn refuse(mut stream: TcpStream) {
    use std::io::Write;
    // The send buffer of a new connection holds the whole answer.
    let _ = stream.write_all(RESPONSE_503_BYTES);
}

/// Hands `value` to a task `spawn` starts, or answers it back when `spawn`
/// started nothing.
pub(crate) fn hand_over<T: Send + 'static>(
    value: T,
    run: impl FnOnce(T) + Send + 'static,
    spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> bool,
) -> Result<(), T> {
    let slot = Arc::new(parking_lot::Mutex::new(Some(value)));
    let taken = Arc::clone(&slot);
    let started = spawn(Box::new(move || {
        let value = taken.lock().take();
        if let Some(value) = value {
            run(value);
        }
    }));
    if started {
        return Ok(());
    }
    let value = slot.lock().take();
    value.map_or(Ok(()), Err)
}

fn start_with(
    connection: (LiveConn, Accepted),
    serve: &Arc<Serve>,
    spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> bool,
) -> Result<(), (LiveConn, Accepted)> {
    let serve = Arc::clone(serve);
    hand_over(
        connection,
        move |(live, accepted)| serve_new(Seat::new(live), |kit| serve(accepted, kit)),
        spawn,
    )
}

/// Ends the wait of the loop that called `serve`, so it looks at the queue and
/// the shutdown flags again.
#[cfg(target_os = "linux")]
enum CallerWake {
    Goroutine(crate::netpoll::Interrupter),
    Thread(mio::Waker),
}

#[cfg(target_os = "linux")]
impl Listening {
    /// Waits while workers accept, until they stop, the server does, or none
    /// of them took a connection for a while, which has the caller look at the
    /// queue itself.
    fn stand_by(
        &self,
        arrivals: &mut Arrivals,
        listener: &mio::net::TcpListener,
    ) -> std::io::Result<()> {
        let mut taken = self.help.taken();
        loop {
            arrivals.begin_look();
            if self.closing() {
                return Ok(());
            }
            if !self.help.accepts() {
                return arrivals.resume(listener);
            }
            arrivals.wait_for_wake(help::HELP_STALLED)?;
            let now = self.help.taken();
            if now == taken {
                return Ok(());
            }
            taken = now;
        }
    }

    /// Wakes the loop of the thread or goroutine that called `serve`.
    fn wake_caller(&self) {
        match self.caller.get() {
            Some(CallerWake::Goroutine(wait)) => wait.interrupt(),
            Some(CallerWake::Thread(waker)) => drop(waker.wake()),
            None => {}
        }
    }
}

/// Readiness of the listener for the thread or goroutine that called `serve`.
struct Arrivals {
    waiter: Waiter,
    /// The interrupts seen before the last look at the queue and the flags.
    #[cfg(target_os = "linux")]
    seen: u64,
    /// Whether the listener's readiness goes to the workers accepting instead.
    #[cfg(target_os = "linux")]
    standing_by: bool,
}

enum Waiter {
    /// A goroutine parks until the netpoller reads the readiness.
    Goroutine(crate::netpoll::Registration),
    /// A thread off the scheduler waits in a poll of its own.
    Thread(mio::Poll, mio::Events),
}

const LISTENER: mio::Token = mio::Token(0);

impl Arrivals {
    fn new(listener: &mut mio::net::TcpListener) -> std::io::Result<Self> {
        let waiter = if crate::sched_global::current_gid().is_some() {
            Waiter::Goroutine(crate::netpoll::Registration::new(&mut source(listener))?)
        } else {
            let poll = mio::Poll::new()?;
            poll.registry()
                .register(&mut source(listener), LISTENER, mio::Interest::READABLE)?;
            Waiter::Thread(poll, mio::Events::with_capacity(2))
        };
        Ok(Self {
            waiter,
            #[cfg(target_os = "linux")]
            seen: 0,
            #[cfg(target_os = "linux")]
            standing_by: false,
        })
    }

    /// What ends this wait from another thread.
    #[cfg(target_os = "linux")]
    fn wake(&self) -> std::io::Result<CallerWake> {
        Ok(match &self.waiter {
            Waiter::Goroutine(registration) => {
                CallerWake::Goroutine(registration.interrupter(crate::netpoll::Direction::Read))
            }
            Waiter::Thread(poll, _) => {
                CallerWake::Thread(mio::Waker::new(poll.registry(), mio::Token(1))?)
            }
        })
    }

    /// Marks the start of a look at the queue and the shutdown flags: a wake
    /// from here on ends the next wait.
    #[cfg(target_os = "linux")]
    fn begin_look(&mut self) {
        if let Waiter::Goroutine(registration) = &self.waiter {
            self.seen = registration.interrupts();
        }
    }

    /// Leaves the listener's readiness to the workers accepting.
    #[cfg(target_os = "linux")]
    fn stand_by(&mut self, listener: &mio::net::TcpListener) -> std::io::Result<()> {
        self.standing_by = true;
        let mut source = source(listener);
        match &self.waiter {
            Waiter::Goroutine(registration) => registration.suspend(&mut source),
            Waiter::Thread(poll, _) => poll.registry().deregister(&mut source),
        }
    }

    /// Takes the listener's readiness back. Connections already waiting are
    /// reported.
    #[cfg(target_os = "linux")]
    fn resume(&mut self, listener: &mio::net::TcpListener) -> std::io::Result<()> {
        self.standing_by = false;
        let mut source = source(listener);
        match &self.waiter {
            Waiter::Goroutine(registration) => registration.resume(&mut source),
            Waiter::Thread(poll, _) => {
                poll.registry()
                    .register(&mut source, LISTENER, mio::Interest::READABLE)
            }
        }
    }

    /// Waits for a [`CallerWake`], up to `limit`.
    #[cfg(target_os = "linux")]
    fn wait_for_wake(&mut self, limit: std::time::Duration) -> std::io::Result<()> {
        match &mut self.waiter {
            Waiter::Goroutine(registration) => {
                let until = crate::platform::Instant::now() + limit;
                let _ = registration.park_until_ready(
                    crate::netpoll::Direction::Read,
                    Some(until),
                    self.seen,
                );
                Ok(())
            }
            Waiter::Thread(poll, events) => match poll.poll(events, Some(limit)) {
                Err(e) if e.kind() != std::io::ErrorKind::Interrupted => Err(e),
                _ => Ok(()),
            },
        }
    }

    /// Waits for a connection, or for a wake to look for something else.
    fn wait(&mut self, listener: &mut mio::net::TcpListener) -> std::io::Result<()> {
        match &mut self.waiter {
            Waiter::Goroutine(registration) => {
                registration.follow(&mut source(listener))?;
                #[cfg(target_os = "linux")]
                let _ =
                    registration.park_until_ready(crate::netpoll::Direction::Read, None, self.seen);
                // Nothing interrupts this wait, so it ends only on readiness.
                #[cfg(not(target_os = "linux"))]
                let _ = registration.wait(crate::netpoll::Direction::Read, None);
                Ok(())
            }
            // Bounded, so that the thread hands back the memory its last
            // connections freed.
            Waiter::Thread(poll, events) => match poll.poll(events, crate::mark_thread_idle()) {
                Err(e) if e.kind() != std::io::ErrorKind::Interrupted => Err(e),
                _ => Ok(()),
            },
        }
    }
}

/// The listener as its readiness is registered.
#[cfg(target_os = "linux")]
fn source(listener: &mio::net::TcpListener) -> help::OneWaiter {
    help::OneWaiter::new(listener)
}

/// The listener as its readiness is registered.
#[cfg(not(target_os = "linux"))]
fn source(listener: &mut mio::net::TcpListener) -> Borrowed<'_> {
    Borrowed(listener)
}

/// A listener registered while something else owns it.
#[cfg(not(target_os = "linux"))]
struct Borrowed<'a>(&'a mut mio::net::TcpListener);

#[cfg(not(target_os = "linux"))]
impl mio::event::Source for Borrowed<'_> {
    fn register(
        &mut self,
        registry: &mio::Registry,
        token: mio::Token,
        interests: mio::Interest,
    ) -> std::io::Result<()> {
        self.0.register(registry, token, interests)
    }

    fn reregister(
        &mut self,
        registry: &mio::Registry,
        token: mio::Token,
        interests: mio::Interest,
    ) -> std::io::Result<()> {
        self.0.reregister(registry, token, interests)
    }

    fn deregister(&mut self, registry: &mio::Registry) -> std::io::Result<()> {
        self.0.deregister(registry)
    }
}

/// Scheduler workers accepting beside the thread that called `serve`.
///
/// Linux can wake a single one of the threads waiting for a connection, and
/// prefers one that is asleep. Elsewhere every waiting thread would wake for
/// each connection, so the one accept loop stays alone there.
#[cfg(target_os = "linux")]
mod help {
    use std::collections::BTreeSet;
    use std::net::TcpListener;
    use std::os::fd::{AsRawFd, RawFd};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::{Listening, Taken, take};
    use crate::drain::Drain;
    use crate::netpoll::{Direction, Interrupter, Registration, Wake};

    /// How far the connections a loop took must outnumber its waits for one
    /// before another worker is asked to accept: connections that come one at a
    /// time never do.
    pub(super) const BURST: u32 = 32;

    /// Connections taken for each worker before the goroutines waiting on the
    /// accepting one run, the ones serving the connections just taken among
    /// them.
    pub(super) const BATCH: u32 = 16;

    /// The most workers taking connections at once. Each connection is taken
    /// under the listener's one lock in the kernel, so past a few threads
    /// another one adds waiting for that lock and takes no more connections.
    pub(super) const MOST_TAKING: usize = 4;

    /// Lets a few workers at a time take connections. One that finds them all
    /// at it goes on with its other goroutines instead of waiting.
    #[derive(Default)]
    pub(super) struct Gate(AtomicUsize);

    impl Gate {
        /// Set in the count of workers inside when one was turned away.
        const TURNED_AWAY: usize = 1 << (usize::BITS - 1);

        /// A turn to take connections, or `None` when enough workers have one.
        /// The next of those to finish is told, and looks at the queue again:
        /// the caller may be the only one woken for a connection in it.
        pub(super) fn enter(&self) -> Option<Turn<'_>> {
            let before = self
                .0
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                    Some(if state & !Self::TURNED_AWAY < MOST_TAKING {
                        state + 1
                    } else {
                        state | Self::TURNED_AWAY
                    })
                });
            let (Ok(before) | Err(before)) = before;
            (before & !Self::TURNED_AWAY < MOST_TAKING).then(|| Turn(self))
        }

        fn leave(&self) -> bool {
            let before = self
                .0
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                    Some((state & !Self::TURNED_AWAY) - 1)
                });
            let (Ok(before) | Err(before)) = before;
            before & Self::TURNED_AWAY != 0
        }
    }

    /// A worker's turn to take connections.
    pub(super) struct Turn<'a>(&'a Gate);

    impl Turn<'_> {
        /// Ends the turn. Answers whether a worker was turned away since the
        /// last turn ended, which leaves the queue to the caller.
        pub(super) fn end(self) -> bool {
            std::mem::ManuallyDrop::new(self).0.leave()
        }
    }

    impl Drop for Turn<'_> {
        fn drop(&mut self) {
            self.0.leave();
        }
    }

    /// How long the workers accepting may go without taking a connection before
    /// the calling thread looks at the queue: the longest one can wait there while
    /// goroutines that do not yield hold every one of those workers.
    pub(super) const HELP_STALLED: std::time::Duration = std::time::Duration::from_millis(5);

    /// How long a worker that accepts waits for a connection before it stops.
    /// While it waits the worker cannot retire, so this is on the scale of the
    /// scheduler's own idle limit.
    pub(super) const HELP_IDLE: std::time::Duration = std::time::Duration::from_secs(10);

    /// The workers accepting on one listener.
    pub(super) struct Help {
        listener: mio::net::TcpListener,
        /// The worker indices asked to accept.
        asked: parking_lot::Mutex<BTreeSet<usize>>,
        /// How many of them there are, read without the lock.
        count: AtomicUsize,
        /// How many are registered for connections.
        registered: AtomicUsize,
        /// Batches of connections taken, counted so the calling thread sees
        /// that they are.
        taken: AtomicUsize,
        gate: Gate,
        /// The waits a stop has to end, by worker index.
        waits: parking_lot::Mutex<Vec<(usize, Interrupter)>>,
        stopping: AtomicBool,
        open: Arc<Drain>,
    }

    impl Help {
        pub(super) fn new(listener: &TcpListener) -> std::io::Result<Self> {
            Ok(Self {
                listener: mio::net::TcpListener::from_std(listener.try_clone()?),
                asked: parking_lot::Mutex::default(),
                count: AtomicUsize::new(0),
                registered: AtomicUsize::new(0),
                taken: AtomicUsize::new(0),
                gate: Gate::default(),
                waits: parking_lot::Mutex::default(),
                stopping: AtomicBool::new(false),
                open: Arc::default(),
            })
        }

        /// Whether a worker is registered for connections.
        pub(super) fn accepts(&self) -> bool {
            self.registered.load(Ordering::SeqCst) > 0
        }

        pub(super) fn taken(&self) -> usize {
            self.taken.load(Ordering::Relaxed)
        }

        /// Ends every helper and waits until none accepts any more.
        pub(super) fn stop(&self) {
            {
                // `start_one` reads the flag under this lock.
                let _asked = self.asked.lock();
                self.stopping.store(true, Ordering::SeqCst);
            }
            for (_, wait) in self.waits.lock().iter() {
                wait.interrupt();
            }
            self.open.wait();
        }

        /// Gives worker `index`'s place back, when its helper ends or never
        /// started.
        fn leave(&self, index: usize) {
            self.asked.lock().remove(&index);
            self.count.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Asks one more worker to accept, when one does not yet.
    pub(super) fn start_one(listening: &Arc<Listening>) {
        let help = &listening.help;
        let workers = crate::sched_global::live_worker_count();
        if help.count.load(Ordering::Relaxed) >= workers {
            return;
        }
        let index = {
            let mut asked = help.asked.lock();
            if help.stopping.load(Ordering::SeqCst) {
                return;
            }
            let Some(index) = (0..workers).find(|index| !asked.contains(index)) else {
                return;
            };
            asked.insert(index);
            help.count.fetch_add(1, Ordering::AcqRel);
            help.open.enter();
            index
        };
        let helper = Helper {
            listening: Arc::clone(listening),
            index,
            count: std::cell::Cell::new(0),
            _open: OpenHelper(Arc::clone(&help.open)),
        };
        // A helper that is never started gives its place back as it drops.
        let _ = crate::sched_global::try_spawn_service_on(
            crate::sched::Service::Background,
            index,
            Box::new(move || helper.run()),
        );
    }

    /// One worker's accept loop.
    struct Helper {
        listening: Arc<Listening>,
        index: usize,
        /// Counts the connections taken, which picks the worker each is
        /// compared with.
        count: std::cell::Cell<u32>,
        /// Dropped after `listening`, as fields drop in order: once a stop has
        /// seen every helper leave, none of them holds the listener open.
        _open: OpenHelper,
    }

    /// Counts a helper as open until it is dropped.
    struct OpenHelper(Arc<Drain>);

    impl Drop for OpenHelper {
        fn drop(&mut self) {
            self.0.leave();
        }
    }

    impl Drop for Helper {
        fn drop(&mut self) {
            self.listening.help.leave(self.index);
        }
    }

    /// Why a helper stopped taking connections for now.
    enum Pause {
        /// It took a batch, and more may wait.
        Batch,
        Empty,
        /// The server is stopping or the listener refuses connections, which
        /// the calling thread's loop paces.
        Ended,
    }

    impl Helper {
        fn run(self) {
            let help = &self.listening.help;
            let mut source = OneWaiter::new(&help.listener);
            let Ok(mut registration) = Registration::new(&mut source) else {
                return;
            };
            help.waits
                .lock()
                .push((self.index, registration.interrupter(Direction::Read)));
            help.registered.fetch_add(1, Ordering::SeqCst);
            let mut burst = 0_u32;
            loop {
                let seen = registration.interrupts();
                let (took, pause) = self.take_batch();
                if took > 0 {
                    help.taken.fetch_add(1, Ordering::Relaxed);
                }
                burst += took;
                match pause {
                    Pause::Batch => {
                        if burst >= BURST {
                            burst = 0;
                            start_one(&self.listening);
                        }
                        crate::sched_global::yield_goroutine();
                    }
                    Pause::Empty => {
                        burst = burst.saturating_sub(1);
                        if registration.follow(&mut source).is_err() {
                            break;
                        }
                        let until = crate::platform::Instant::now() + HELP_IDLE;
                        if registration.park_until_ready(Direction::Read, Some(until), seen)
                            == Wake::TimedOut
                        {
                            break;
                        }
                    }
                    Pause::Ended => break,
                }
            }
            registration.deregister(&mut source);
            help.registered.fetch_sub(1, Ordering::SeqCst);
            // The calling thread accepts again once no worker does, and a wake
            // that ended this helper may have been meant for it.
            self.listening.wake_caller();
            help.waits.lock().retain(|(index, _)| *index != self.index);
            // A connection that arrived as this helper left may have been
            // announced to it alone.
            while matches!(self.take_batch(), (_, Pause::Batch)) {
                crate::sched_global::yield_goroutine();
            }
        }

        /// Takes up to a batch of connections when it gets a turn to, answering
        /// how many and why it stopped.
        fn take_batch(&self) -> (u32, Pause) {
            let Some(turn) = self.listening.help.gate.enter() else {
                return (0, Pause::Empty);
            };
            let (took, pause) = self.take_in_turn();
            match pause {
                Pause::Empty if turn.end() => (took, Pause::Batch),
                pause => (took, pause),
            }
        }

        fn take_in_turn(&self) -> (u32, Pause) {
            for took in 0..BATCH {
                if self.listening.closing() || self.listening.help.stopping.load(Ordering::SeqCst) {
                    return (took, Pause::Ended);
                }
                match take(&self.listening.help.listener) {
                    Taken::One(accepted) => {
                        let count = self.count.get().wrapping_add(1);
                        self.count.set(count);
                        self.listening.start(accepted, count);
                    }
                    Taken::Empty => return (took, Pause::Empty),
                    Taken::Refused | Taken::Broken => return (took, Pause::Ended),
                }
            }
            (BATCH, Pause::Batch)
        }
    }

    /// A listener registered so that a connection wakes one of the threads
    /// waiting for it instead of all of them.
    pub(super) struct OneWaiter(RawFd);

    impl OneWaiter {
        pub(super) fn new(listener: &mio::net::TcpListener) -> Self {
            Self(listener.as_raw_fd())
        }
    }

    impl mio::event::Source for OneWaiter {
        fn register(
            &mut self,
            registry: &mio::Registry,
            token: mio::Token,
            _interests: mio::Interest,
        ) -> std::io::Result<()> {
            let mut event = libc::epoll_event {
                events: (libc::EPOLLIN | libc::EPOLLET | libc::EPOLLEXCLUSIVE).cast_unsigned(),
                u64: token.0 as u64,
            };
            // SAFETY: both descriptors are open for the call, and `event`
            // outlives it.
            let added = unsafe {
                libc::epoll_ctl(
                    registry.as_raw_fd(),
                    libc::EPOLL_CTL_ADD,
                    self.0,
                    &raw mut event,
                )
            };
            if added == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        }

        // The kernel refuses to modify an exclusive registration.
        fn reregister(
            &mut self,
            registry: &mio::Registry,
            token: mio::Token,
            interests: mio::Interest,
        ) -> std::io::Result<()> {
            self.deregister(registry)?;
            self.register(registry, token, interests)
        }

        fn deregister(&mut self, registry: &mio::Registry) -> std::io::Result<()> {
            // SAFETY: both descriptors are open for the call, which reads no
            // event for a delete.
            let removed = unsafe {
                libc::epoll_ctl(
                    registry.as_raw_fd(),
                    libc::EPOLL_CTL_DEL,
                    self.0,
                    std::ptr::null_mut(),
                )
            };
            if removed == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    use super::*;

    /// A listener served with `serve`, stopped as `http::Server::shutdown`
    /// stops one.
    struct Running {
        addr: SocketAddr,
        shutdown: Arc<AtomicBool>,
        acceptor: std::thread::JoinHandle<bool>,
        /// Keeps the port until the wake is sent, which would otherwise reach
        /// whatever listens there next.
        _port: std::net::TcpListener,
    }

    impl Running {
        fn start(
            max_connections: Option<usize>,
            serve: impl Fn(Accepted, &mut ServerKit) -> Served + Send + Sync + 'static,
        ) -> Self {
            let listener = crate::listen::bind_tcp("127.0.0.1:0").expect("bind");
            let addr = listener.local_addr().expect("addr");
            let port = listener.try_clone().expect("a second descriptor");
            let shutdown = Arc::new(AtomicBool::new(false));
            let admission = Admission {
                home: ConnHome::Goroutine,
                shutdown: Some(Arc::clone(&shutdown)),
                max_connections,
                serve: Arc::new(serve),
            };
            let acceptor = std::thread::spawn(move || accept_until_shutdown(listener, admission));
            Self {
                addr,
                shutdown,
                acceptor,
                _port: port,
            }
        }

        fn stop(self) {
            self.shutdown.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect(self.addr).expect("the port is held");
            assert!(self.acceptor.join().expect("the accept loop ends"));
        }
    }

    /// Answers one byte, then ends the connection.
    fn answer(accepted: Accepted, _kit: &mut ServerKit) -> Served {
        let mut stream = accepted.stream;
        let _ = stream.write_all(b"k");
        Served::Ended
    }

    fn read_all(mut client: TcpStream) -> Vec<u8> {
        let mut out = Vec::new();
        let _ = client.read_to_end(&mut out);
        out
    }

    #[test]
    #[cfg_attr(miri, ignore)] // opens sockets, which Miri does not model
    fn every_connection_of_a_storm_is_answered() {
        let running = Running::start(None, answer);
        let addr = running.addr;
        let clients: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(move || {
                    for _ in 0..10 {
                        // Connected together, they queue faster than one loop
                        // takes them. All clients together hold fewer than the
                        // 128 a listener may queue on macOS and FreeBSD, which
                        // refuse the rest.
                        let held: Vec<_> = (0..12)
                            .map(|_| TcpStream::connect(addr).expect("connect"))
                            .collect();
                        for client in held {
                            assert_eq!(read_all(client), b"k");
                        }
                    }
                })
            })
            .collect();
        for client in clients {
            client.join().expect("every connection was answered");
        }
        // The workers that joined in may still wait for connections.
        running.stop();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_few_workers_at_a_time_take_connections() {
        let gate = help::Gate::default();
        let mut turns: Vec<_> = std::iter::from_fn(|| gate.enter()).collect();
        assert_eq!(turns.len(), help::MOST_TAKING);
        // The worker turned away leaves the queue to the next one that is done.
        assert!(turns.pop().expect("a turn").end());
        assert!(!turns.pop().expect("a turn").end());
        // A turn that ended without an answer makes room as well.
        drop(turns);
        let turns: Vec<_> = std::iter::from_fn(|| gate.enter()).collect();
        assert_eq!(turns.len(), help::MOST_TAKING);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_worker_turned_away_leaves_the_queue_to_one_still_taking() {
        // Each thread adds work, then does all there is on its turn or leaves
        // it to a thread that has one, as workers do with the queue.
        let gate = help::Gate::default();
        let queue = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..500 {
                        queue.fetch_add(1, Ordering::SeqCst);
                        while let Some(turn) = gate.enter() {
                            queue.swap(0, Ordering::SeqCst);
                            if !turn.end() {
                                break;
                            }
                        }
                    }
                });
            }
        });
        assert_eq!(queue.load(Ordering::SeqCst), 0);
    }

    #[test]
    #[cfg(target_os = "linux")]
    #[cfg_attr(miri, ignore)] // opens sockets, which Miri does not model
    fn connections_a_worker_accepted_share_a_serving_goroutine() {
        const CONNECTIONS: usize = 10;
        let (tx, rx) = std::sync::mpsc::channel();
        let serve: Arc<Serve> = Arc::new(move |accepted, _kit: &mut ServerKit| {
            let _ = tx.send(crate::sched_global::current_gid());
            drop(accepted.stream);
            Served::Ended
        });
        let live = Arc::new(AtomicUsize::new(0));
        let open = Arc::clone(&live);
        let _ = crate::sched_global::spawn(Box::new(move || {
            let listener = mio::net::TcpListener::from_std(
                crate::listen::bind_tcp("127.0.0.1:0").expect("bind"),
            );
            // A worker's poller exists once one of its goroutines needs it, as
            // accepting does.
            let mut source = source(&listener);
            let registration = crate::netpoll::Registration::new(&mut source).expect("register");
            let addr = listener.local_addr().expect("addr");
            let index = crate::sched::multi::current_worker_index().expect("on a worker");
            let desk = crate::netpoll::worker_poller(index)
                .expect("a poller")
                .desk();
            for _ in 0..CONNECTIONS {
                let (stream, peer) = (TcpStream::connect(addr).expect("connect"), addr);
                let accepted = Accepted { stream, peer };
                let serve = Arc::clone(&serve);
                open.fetch_add(1, Ordering::AcqRel);
                Seat::new(LiveConn(Arc::clone(&open)))
                    .serve_at(desk, Box::new(Unserved { accepted, serve }));
            }
            registration.deregister(&mut source);
        }));
        let servers: std::collections::BTreeSet<_> = (0..CONNECTIONS)
            .map(|_| rx.recv().expect("every connection is served"))
            .map(|gid| gid.expect("on a goroutine").as_u32())
            .collect();
        assert_eq!(servers.len(), 1);
    }

    #[test]
    #[cfg_attr(miri, ignore)] // opens a socket, which Miri does not model
    fn a_worker_behind_on_its_connections_starts_no_goroutine_for_each_burst() {
        const CONNECTIONS: usize = 100_000;
        struct Reports(std::sync::mpsc::Sender<Option<crate::sched::Gid>>);
        impl Connection for Reports {
            fn serve(self: Box<Self>, _kit: &mut ServerKit) -> Served {
                let _ = self.0.send(crate::sched_global::current_gid());
                Served::Ended
            }

            fn resting_place(
                &mut self,
            ) -> Option<(
                crate::netpoll::RestingPlace,
                Option<crate::platform::Instant>,
            )> {
                None
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let live = Arc::new(AtomicUsize::new(CONNECTIONS));
        let _ = crate::sched_global::spawn(Box::new(move || {
            // A worker's poller exists once one of its goroutines needs it.
            let mut source = mio::net::TcpListener::from_std(
                crate::listen::bind_tcp("127.0.0.1:0").expect("bind"),
            );
            let registration = crate::netpoll::Registration::new(&mut source).expect("register");
            let index = crate::sched::multi::current_worker_index().expect("on a worker");
            let desk = crate::netpoll::worker_poller(index)
                .expect("a poller")
                .desk();
            for _ in 0..CONNECTIONS {
                Seat::new(LiveConn(Arc::clone(&live)))
                    .serve_at(desk, Box::new(Reports(tx.clone())));
            }
            registration.deregister(&mut source);
        }));
        let servers: std::collections::BTreeSet<_> = (0..CONNECTIONS)
            .map(|_| rx.recv().expect("every connection is served"))
            .map(|gid| gid.expect("on a goroutine").as_u32())
            .collect();
        // One serves and one is ready to go on if a handler waits. Another
        // starts only when one is interrupted, which the tests that run beside
        // this one can cause, so the bound is on growth with the work.
        assert!(
            servers.len() < CONNECTIONS / 1_000,
            "{} goroutines served",
            servers.len()
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    #[cfg_attr(miri, ignore)] // opens sockets, which Miri does not model
    fn an_accepted_connection_nothing_can_serve_is_answered() {
        let listener = crate::listen::bind_tcp("127.0.0.1:0").expect("bind");
        let client = TcpStream::connect(listener.local_addr().expect("addr")).expect("connect");
        let (stream, peer) = listener.accept().expect("accept");
        let conn = Box::new(Unserved {
            accepted: Accepted { stream, peer },
            serve: Arc::new(answer),
        });
        conn.refuse();
        assert!(read_all(client).starts_with(b"HTTP/1.1 503"));
    }

    #[test]
    #[cfg_attr(miri, ignore)] // opens sockets, which Miri does not model
    fn a_connection_that_moves_goes_on_where_it_was() {
        struct Moving {
            stream: TcpStream,
            moves: usize,
        }
        impl Connection for Moving {
            fn serve(mut self: Box<Self>, _kit: &mut ServerKit) -> Served {
                let digit = b'0' + u8::try_from(self.moves).unwrap_or(0);
                let _ = self.stream.write_all(&[digit]);
                if self.moves == 5 {
                    return Served::Ended;
                }
                // One index past the running workers is placed elsewhere.
                let to = self.moves * 1_000;
                self.moves += 1;
                Served::Move { to, conn: self }
            }

            fn resting_place(
                &mut self,
            ) -> Option<(
                crate::netpoll::RestingPlace,
                Option<crate::platform::Instant>,
            )> {
                None
            }
        }
        let running = Running::start(None, |accepted, kit| {
            let stream = accepted.stream;
            Box::new(Moving { stream, moves: 0 }).serve(kit)
        });
        let client = TcpStream::connect(running.addr).expect("connect");
        assert_eq!(read_all(client), b"012345");
        running.stop();
    }

    #[test]
    #[cfg_attr(miri, ignore)] // opens sockets, which Miri does not model
    fn connections_past_the_limit_are_refused_until_one_ends() {
        let running = Running::start(Some(1), |accepted, _kit| {
            let mut stream = mio::net::TcpStream::from_std(accepted.stream);
            let _ = stream.write_all(b"k");
            // Held until the client ends its side, on the poller so that the
            // worker goes on serving what else is placed on it.
            let ended = crate::netpoll::Registration::new(&mut stream)
                .map(|client| client.wait(crate::netpoll::Direction::Read, None));
            assert!(ended.is_ok(), "the connection is registered");
            Served::Ended
        });
        // Another test's connection to a port the system has since given this
        // server can take the only place for a moment.
        let served = || loop {
            let mut client = TcpStream::connect(running.addr).expect("connect");
            let mut byte = [0; 1];
            client.read_exact(&mut byte).expect("an answer");
            if byte == *b"k" {
                break client;
            }
        };
        let first = served();
        let second = TcpStream::connect(running.addr).expect("connect");
        assert!(read_all(second).starts_with(b"HTTP/1.1 503"));
        drop(first);
        drop(served());
        running.stop();
    }
}
