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

use super::http_conns::{Seat, Served, ServerKit, serve_new};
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
                    self.start(accepted, Placement::FewestGoroutines);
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

    /// Starts `accepted` on a goroutine or thread of its own.
    fn start(&self, accepted: Accepted, placement: Placement) {
        if self
            .admission
            .max_connections
            .is_some_and(|max| self.live.load(Ordering::Acquire) >= max)
        {
            refuse(accepted.stream);
            return;
        }
        self.live.fetch_add(1, Ordering::AcqRel);
        let live = LiveConn(Arc::clone(&self.live));
        let started = match self.admission.home {
            ConnHome::Goroutine => start_with((live, accepted), &self.admission.serve, |task| {
                match placement {
                    Placement::FewestGoroutines => {
                        crate::sched_global::try_spawn_service(Service::Connections, task)
                    }
                    #[cfg(target_os = "linux")]
                    Placement::Here => {
                        crate::sched_global::try_spawn_service_near(Service::Connections, task)
                    }
                }
                .is_some()
            }),
            ConnHome::Thread => {
                let _ = accepted.stream.set_nonblocking(false);
                configure_socket_timeouts(&accepted.stream);
                start_with((live, accepted), &self.admission.serve, |task| {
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

/// Which worker a new connection's goroutine starts on.
#[derive(Clone, Copy)]
enum Placement {
    FewestGoroutines,
    /// The worker that accepted it, unless another clearly has fewer.
    #[cfg(target_os = "linux")]
    Here,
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

    use super::{Listening, Placement, Taken, take};
    use crate::drain::Drain;
    use crate::netpoll::{Direction, Interrupter, Registration, Wake};

    /// How far the connections a loop took must outnumber its waits for one
    /// before another worker is asked to accept: connections that come one at a
    /// time never do.
    pub(super) const BURST: u32 = 32;

    /// Connections a worker takes before the goroutines waiting on it run, the
    /// ones serving the connections just taken among them.
    pub(super) const BATCH: u32 = 16;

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

        /// Takes up to a batch of connections, answering how many and why it
        /// stopped.
        fn take_batch(&self) -> (u32, Pause) {
            for took in 0..BATCH {
                if self.listening.closing() || self.listening.help.stopping.load(Ordering::SeqCst) {
                    return (took, Pause::Ended);
                }
                match take(&self.listening.help.listener) {
                    Taken::One(accepted) => self.listening.start(accepted, Placement::Here),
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

    use super::super::http_conns::Connection;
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
