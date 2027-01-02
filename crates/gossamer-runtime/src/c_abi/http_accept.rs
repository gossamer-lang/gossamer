//! Accepting a server's connections.
//!
//! The thread that called `serve` accepts while connections come slowly. When
//! they come faster than it takes them, scheduler workers accept instead
//! ([`help`]), each on a listener of its own and each keeping the connections
//! it takes unless another worker has fewer. The calling thread then accepts
//! only on the listeners no worker has, and sees to it that connections are
//! taken from a worker's listener while that worker is busy.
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

/// Accepts on `listener` until the server shuts down. Answers `false` when the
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
    let listener = mio::net::TcpListener::from_std(listener);
    #[cfg(target_os = "linux")]
    let Ok(help) = help::Help::new(listener) else {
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
    #[cfg(target_os = "linux")]
    let served = listening.accept();
    #[cfg(not(target_os = "linux"))]
    let served = listening.accept(listener);
    #[cfg(target_os = "linux")]
    listening.help.stop();
    // Dropped here with its listeners, so the port is given back on return.
    debug_assert_eq!(Arc::strong_count(&listening), 1);
    served
}

/// What the accept loops of one server share.
struct Listening {
    admission: Admission,
    live: Arc<AtomicUsize>,
    /// Wakes the loop of the thread or goroutine that called `serve`.
    #[cfg(target_os = "linux")]
    caller: std::sync::OnceLock<CallerWake>,
    /// The listeners, and the workers accepting on them.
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

    /// The accept loop of the thread or goroutine that called `serve`. It
    /// takes connections from the listeners no worker accepts on.
    #[cfg(target_os = "linux")]
    fn accept(self: &Arc<Self>) -> bool {
        let help = &self.help;
        let Ok(mut arrivals) = Arrivals::new(help.watched()) else {
            return false;
        };
        match arrivals.wake() {
            Ok(wake) => drop(self.caller.set(wake)),
            Err(_) => return false,
        }
        let mut backoff = AcceptBackoff::new();
        // Counts the connections taken.
        let mut turn = 0_u32;
        let mut burst = 0_u32;
        let mut slots = Vec::new();
        // For each listener, the batches its worker had taken at the last look.
        let mut looked = Vec::new();
        loop {
            arrivals.begin_look();
            if self.closing() {
                return true;
            }
            help.slots_into(&mut slots);
            looked.resize(slots.len(), 0);
            let mut took = false;
            let mut refused = false;
            for slot in slots.iter().filter(|slot| !slot.helped()) {
                match take(slot.listener()) {
                    Taken::One(accepted) => {
                        backoff.reset();
                        if self.closing() {
                            let _ = accepted.stream.shutdown(Shutdown::Both);
                            return true;
                        }
                        turn = turn.wrapping_add(1);
                        self.start(accepted, turn);
                        took = true;
                        burst += 1;
                        if burst >= help::BURST {
                            burst = 0;
                            help::start_one(self);
                        }
                    }
                    Taken::Empty => {}
                    Taken::Refused => refused = true,
                    Taken::Broken => return false,
                }
            }
            if took {
                continue;
            }
            if refused {
                backoff.settle();
                continue;
            }
            burst = burst.saturating_sub(1);
            let limit = (help.helpers() > 0).then_some(help::HELP_STALLED);
            if arrivals.wait(help.watched(), limit).is_err() {
                return false;
            }
            if limit.is_some() {
                turn = self.take_stalled(&slots, &mut looked, turn);
            }
        }
    }

    /// Takes the connections waiting on each listener whose worker took none
    /// since the last look, unless that worker sleeps until one arrives: a
    /// goroutine that does not yield keeps its worker from its listener.
    /// Answers `turn` counted up by the connections taken.
    #[cfg(target_os = "linux")]
    fn take_stalled(&self, slots: &[Arc<help::Slot>], looked: &mut [usize], mut turn: u32) -> u32 {
        for (slot, looked) in slots.iter().zip(looked) {
            if !slot.helped() {
                continue;
            }
            let taken = slot.taken();
            let moved = std::mem::replace(looked, taken) != taken;
            if moved || crate::sched_global::worker_parked(slot.worker()) {
                continue;
            }
            for _ in 0..help::BATCH {
                let Taken::One(accepted) = take(slot.listener()) else {
                    break;
                };
                turn = turn.wrapping_add(1);
                self.start(accepted, turn);
            }
        }
        turn
    }

    /// The accept loop of the thread or goroutine that called `serve`.
    #[cfg(not(target_os = "linux"))]
    fn accept(self: &Arc<Self>, mut listener: mio::net::TcpListener) -> bool {
        let Ok(mut arrivals) = Arrivals::new(&mut listener) else {
            return false;
        };
        let mut backoff = AcceptBackoff::new();
        // Counts the connections taken.
        let mut turn = 0_u32;
        loop {
            if self.closing() {
                return true;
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
                }
                Taken::Empty => {
                    if arrivals.wait(&mut listener).is_err() {
                        return false;
                    }
                }
                Taken::Refused => backoff.settle(),
                Taken::Broken => return false,
            }
        }
    }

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
/// Ends the wait of the loop that called `serve`, so it looks at its
/// listeners and the shutdown flags again.
#[cfg(target_os = "linux")]
enum CallerWake {
    Goroutine(crate::netpoll::Interrupter),
    Thread(mio::Waker),
}

#[cfg(target_os = "linux")]
impl Listening {
    /// Wakes the loop of the thread or goroutine that called `serve`.
    fn wake_caller(&self) {
        match self.caller.get() {
            Some(CallerWake::Goroutine(wait)) => wait.interrupt(),
            Some(CallerWake::Thread(waker)) => drop(waker.wake()),
            None => {}
        }
    }
}

/// Readiness of the listeners for the thread or goroutine that called `serve`.
struct Arrivals {
    waiter: Waiter,
    /// The interrupts seen before the last look at the listeners and the flags.
    #[cfg(target_os = "linux")]
    seen: u64,
}

enum Waiter {
    /// A goroutine parks until the netpoller reads the readiness.
    Goroutine(crate::netpoll::Registration),
    /// A thread off the scheduler waits in a poll of its own.
    Thread(mio::Poll, mio::Events),
}

const LISTENER: mio::Token = mio::Token(0);

#[cfg(target_os = "linux")]
impl Arrivals {
    fn new(watched: &help::Watched) -> std::io::Result<Self> {
        let fd = watched.fd();
        let mut source = mio::unix::SourceFd(&fd);
        let waiter = if crate::sched_global::current_gid().is_some() {
            Waiter::Goroutine(crate::netpoll::Registration::new(&mut source)?)
        } else {
            let poll = mio::Poll::new()?;
            poll.registry()
                .register(&mut source, LISTENER, mio::Interest::READABLE)?;
            Waiter::Thread(poll, mio::Events::with_capacity(2))
        };
        Ok(Self { waiter, seen: 0 })
    }

    /// What ends this wait from another thread.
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

    /// Marks the start of a look at the listeners and the shutdown flags: a
    /// wake from here on ends the next wait.
    fn begin_look(&mut self) {
        if let Waiter::Goroutine(registration) = &self.waiter {
            self.seen = registration.interrupts();
        }
    }

    /// Waits for a connection on a watched listener or for a [`CallerWake`],
    /// up to `limit`.
    fn wait(
        &mut self,
        watched: &help::Watched,
        limit: Option<std::time::Duration>,
    ) -> std::io::Result<()> {
        match &mut self.waiter {
            Waiter::Goroutine(registration) => {
                let fd = watched.fd();
                registration.follow(&mut mio::unix::SourceFd(&fd))?;
                let until = limit.map(|limit| crate::platform::Instant::now() + limit);
                let _ = registration.park_until_ready(
                    crate::netpoll::Direction::Read,
                    until,
                    self.seen,
                );
                Ok(())
            }
            // Bounded, so that the thread hands back the memory its last
            // connections freed.
            Waiter::Thread(poll, events) => {
                match poll.poll(events, limit.or_else(crate::mark_thread_idle)) {
                    Err(e) if e.kind() != std::io::ErrorKind::Interrupted => Err(e),
                    _ => Ok(()),
                }
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
impl Arrivals {
    fn new(listener: &mut mio::net::TcpListener) -> std::io::Result<Self> {
        let waiter = if crate::sched_global::current_gid().is_some() {
            Waiter::Goroutine(crate::netpoll::Registration::new(&mut Borrowed(listener))?)
        } else {
            let poll = mio::Poll::new()?;
            poll.registry()
                .register(&mut Borrowed(listener), LISTENER, mio::Interest::READABLE)?;
            Waiter::Thread(poll, mio::Events::with_capacity(2))
        };
        Ok(Self { waiter })
    }

    /// Waits for a connection.
    fn wait(&mut self, listener: &mut mio::net::TcpListener) -> std::io::Result<()> {
        match &mut self.waiter {
            Waiter::Goroutine(registration) => {
                registration.follow(&mut Borrowed(listener))?;
                // Nothing interrupts this wait, so it ends only on readiness.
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
/// Linux gives each new connection to one of the listeners sharing a port, so
/// every worker that accepts has a listener of its own and none waits for
/// another to take a connection. Elsewhere the one accept loop stays alone.
#[cfg(target_os = "linux")]
mod help {
    use std::collections::BTreeSet;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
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

    /// How often the calling thread looks for a worker that took no connection
    /// while it was busy: the longest a connection waits on the listener of a
    /// worker held by a goroutine that does not yield.
    pub(super) const HELP_STALLED: std::time::Duration = std::time::Duration::from_millis(5);

    /// How long a worker that accepts waits for a connection before it stops.
    /// While it waits the worker cannot retire, so this is on the scale of the
    /// scheduler's own idle limit.
    pub(super) const HELP_IDLE: std::time::Duration = std::time::Duration::from_secs(10);

    /// One of the listeners on the server's port.
    pub(super) struct Slot {
        listener: mio::net::TcpListener,
        /// Whether a worker accepts on it. The calling thread does otherwise.
        helped: AtomicBool,
        /// Batches of connections its worker took, counted so the calling
        /// thread sees that they are.
        taken: AtomicUsize,
        /// The index of the worker its helper last ran on.
        worker: AtomicUsize,
    }

    impl Slot {
        fn new(listener: mio::net::TcpListener, helped: bool) -> Arc<Self> {
            Arc::new(Self {
                listener,
                helped: AtomicBool::new(helped),
                taken: AtomicUsize::new(0),
                worker: AtomicUsize::new(usize::MAX),
            })
        }

        pub(super) fn listener(&self) -> &mio::net::TcpListener {
            &self.listener
        }

        pub(super) fn helped(&self) -> bool {
            self.helped.load(Ordering::Acquire)
        }

        pub(super) fn taken(&self) -> usize {
            self.taken.load(Ordering::Relaxed)
        }

        pub(super) fn worker(&self) -> usize {
            self.worker.load(Ordering::Relaxed)
        }
    }

    /// The listeners no worker accepts on, as one descriptor that is readable
    /// while a connection waits on any of them.
    pub(super) struct Watched(OwnedFd);

    impl Watched {
        fn new() -> std::io::Result<Self> {
            // SAFETY: the call takes no pointer.
            let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: `fd` was just opened and nothing else owns it.
            Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
        }

        pub(super) fn fd(&self) -> RawFd {
            self.0.as_raw_fd()
        }

        /// Watches `listener`. Connections already waiting on it are reported.
        fn add(&self, listener: &mio::net::TcpListener) -> std::io::Result<()> {
            let mut event = libc::epoll_event {
                events: libc::EPOLLIN.cast_unsigned(),
                u64: 0,
            };
            // SAFETY: both descriptors are open for the call, and `event`
            // outlives it.
            let added = unsafe {
                libc::epoll_ctl(
                    self.fd(),
                    libc::EPOLL_CTL_ADD,
                    listener.as_raw_fd(),
                    &raw mut event,
                )
            };
            if added == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        }

        fn remove(&self, listener: &mio::net::TcpListener) {
            // SAFETY: both descriptors are open for the call, which reads no
            // event for a delete.
            unsafe {
                libc::epoll_ctl(
                    self.fd(),
                    libc::EPOLL_CTL_DEL,
                    listener.as_raw_fd(),
                    std::ptr::null_mut(),
                );
            }
        }
    }

    /// The listeners of one server and the workers accepting on them.
    pub(super) struct Help {
        /// The first is the listener `serve` was given. The others were opened
        /// beside it, one for each worker that accepted at once, and stay open
        /// as long as the server does: closing one would drop the connections
        /// waiting on it.
        slots: parking_lot::RwLock<Vec<Arc<Slot>>>,
        watched: Watched,
        /// The worker indices asked to accept.
        asked: parking_lot::Mutex<BTreeSet<usize>>,
        /// How many of them there are, read without the lock.
        count: AtomicUsize,
        /// The waits a stop has to end, by worker index.
        waits: parking_lot::Mutex<Vec<(usize, Interrupter)>>,
        stopping: AtomicBool,
        open: Arc<Drain>,
    }

    impl Help {
        pub(super) fn new(listener: mio::net::TcpListener) -> std::io::Result<Self> {
            let watched = Watched::new()?;
            watched.add(&listener)?;
            Ok(Self {
                slots: parking_lot::RwLock::new(vec![Slot::new(listener, false)]),
                watched,
                asked: parking_lot::Mutex::default(),
                count: AtomicUsize::new(0),
                waits: parking_lot::Mutex::default(),
                stopping: AtomicBool::new(false),
                open: Arc::default(),
            })
        }

        pub(super) fn watched(&self) -> &Watched {
            &self.watched
        }

        /// How many workers accept.
        pub(super) fn helpers(&self) -> usize {
            self.count.load(Ordering::Acquire)
        }

        /// Brings `slots` up to date with the listeners open now.
        pub(super) fn slots_into(&self, slots: &mut Vec<Arc<Slot>>) {
            let open = self.slots.read();
            if slots.len() != open.len() {
                slots.clone_from(&open);
            }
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

        /// A listener for one more worker: one that no worker accepts on, or a
        /// new one while there are fewer listeners than `workers`.
        pub(super) fn claim(&self, workers: usize) -> Option<Arc<Slot>> {
            let mut slots = self.slots.write();
            let free = slots.iter().find(|slot| {
                slot.helped
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            });
            if let Some(slot) = free {
                self.watched.remove(&slot.listener);
                return Some(Arc::clone(slot));
            }
            if slots.len() >= workers {
                return None;
            }
            let first = socket2::SockRef::from(&slots.first()?.listener);
            let listener = crate::listen::bind_beside(first).ok()?;
            let slot = Slot::new(mio::net::TcpListener::from_std(listener), true);
            slots.push(Arc::clone(&slot));
            Some(slot)
        }

        /// Leaves `slot` to the calling thread again.
        pub(super) fn release(&self, slot: &Slot) {
            slot.helped.store(false, Ordering::Release);
            let _ = self.watched.add(&slot.listener);
        }
    }

    /// Asks one more worker to accept, when one does not yet.
    pub(super) fn start_one(listening: &Arc<Listening>) {
        let help = &listening.help;
        let workers = crate::sched_global::live_worker_count();
        if help.count.load(Ordering::Relaxed) >= workers {
            return;
        }
        let (index, slot) = {
            let mut asked = help.asked.lock();
            if help.stopping.load(Ordering::SeqCst) {
                return;
            }
            let Some(index) = (0..workers).find(|index| !asked.contains(index)) else {
                return;
            };
            let Some(slot) = help.claim(workers) else {
                return;
            };
            asked.insert(index);
            help.count.fetch_add(1, Ordering::AcqRel);
            help.open.enter();
            (index, slot)
        };
        let helper = Helper {
            listening: Arc::clone(listening),
            slot,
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
        slot: Arc<Slot>,
        index: usize,
        /// Counts the connections taken, which picks the worker each is
        /// compared with.
        count: std::cell::Cell<u32>,
        /// Dropped after `listening`, as fields drop in order: once a stop has
        /// seen every helper leave, none of them holds the listeners open.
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
            let help = &self.listening.help;
            help.release(&self.slot);
            help.leave(self.index);
            // The calling thread accepts on this listener again, and reads
            // the flags that may have ended this helper.
            self.listening.wake_caller();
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
            let fd = self.slot.listener.as_raw_fd();
            let mut source = mio::unix::SourceFd(&fd);
            let Ok(mut registration) = Registration::new(&mut source) else {
                return;
            };
            help.waits
                .lock()
                .push((self.index, registration.interrupter(Direction::Read)));
            let mut burst = 0_u32;
            loop {
                if let Some(worker) = crate::sched_global::current_worker() {
                    self.slot.worker.store(worker, Ordering::Relaxed);
                }
                let seen = registration.interrupts();
                let (took, pause) = self.take_batch();
                if took > 0 {
                    self.slot.taken.fetch_add(1, Ordering::Relaxed);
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
            help.waits.lock().retain(|(index, _)| *index != self.index);
        }

        /// Takes up to a batch of connections, answering how many and why it
        /// stopped.
        fn take_batch(&self) -> (u32, Pause) {
            for took in 0..BATCH {
                if self.listening.closing() || self.listening.help.stopping.load(Ordering::SeqCst) {
                    return (took, Pause::Ended);
                }
                match take(&self.slot.listener) {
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

    /// Whether a connection waits on a listener no worker accepts on.
    #[cfg(target_os = "linux")]
    fn watched_is_ready(help: &help::Help) -> bool {
        let mut fd = libc::pollfd {
            fd: help.watched().fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `fd` is one entry, as the count says, and outlives the call.
        unsafe { libc::poll(&raw mut fd, 1, 0) == 1 }
    }

    #[test]
    #[cfg(target_os = "linux")]
    #[cfg_attr(miri, ignore)] // opens sockets, which Miri does not model
    fn each_worker_that_accepts_gets_a_listener_until_every_worker_has_one() {
        let listener = crate::listen::bind_tcp("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let help = help::Help::new(mio::net::TcpListener::from_std(listener)).expect("help");
        let claimed: Vec<_> = std::iter::from_fn(|| help.claim(3)).collect();
        assert_eq!(claimed.len(), 3);
        let mut slots = Vec::new();
        help.slots_into(&mut slots);
        assert_eq!(slots.len(), 3);
        assert!(slots.iter().all(|slot| slot.helped()));
        // A listener given back is the next one claimed, and none is opened.
        help.release(&claimed[1]);
        assert!(!claimed[1].helped());
        let again = help.claim(3).expect("the listener given back");
        assert!(Arc::ptr_eq(&again, &claimed[1]));
        help.slots_into(&mut slots);
        assert_eq!(slots.len(), 3);
    }

    #[test]
    #[cfg(target_os = "linux")]
    #[cfg_attr(miri, ignore)] // opens sockets, which Miri does not model
    fn the_calling_thread_hears_of_connections_only_on_listeners_no_worker_has() {
        let listener = crate::listen::bind_tcp("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        listener.set_nonblocking(true).expect("nonblocking");
        let help = help::Help::new(mio::net::TcpListener::from_std(listener)).expect("help");
        let claimed: Vec<_> = std::iter::from_fn(|| help.claim(3)).collect();
        // Enough clients that each of the three listeners gets some.
        let clients: Vec<_> = (0..90)
            .map(|_| TcpStream::connect(addr).expect("connect"))
            .collect();
        assert!(!watched_is_ready(&help));
        help.release(&claimed[2]);
        assert!(watched_is_ready(&help));
        let waiting = std::iter::from_fn(|| match take(claimed[2].listener()) {
            Taken::One(accepted) => Some(accepted),
            _ => None,
        })
        .count();
        assert!(waiting > 0 && waiting < clients.len());
        assert!(!watched_is_ready(&help));
        // One that arrives later is announced as well.
        let later: Vec<_> = (0..30)
            .map(|_| TcpStream::connect(addr).expect("connect"))
            .collect();
        assert!(watched_is_ready(&help));
        drop((clients, later));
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
            let mut listener = mio::net::TcpListener::from_std(
                crate::listen::bind_tcp("127.0.0.1:0").expect("bind"),
            );
            // A worker's poller exists once one of its goroutines needs it, as
            // accepting does.
            let registration = crate::netpoll::Registration::new(&mut listener).expect("register");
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
            registration.deregister(&mut listener);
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
