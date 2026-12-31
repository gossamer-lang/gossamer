//! Socket transfers that wait in the calling worker's netpoller.
//!
//! A transfer first moves what the kernel can take without waiting. When
//! nothing is ready it parks the goroutine on the socket's registration, which
//! is made on the first wait and kept until the socket closes, and tries again
//! once the netpoller reports readiness, as Go's runtime does. The worker that
//! sleeps in the kernel's event queue is the thread that resumes the
//! goroutine, so a wait costs no thread hop and holds no thread.

#![allow(unsafe_code)]

use std::io::{self, ErrorKind};
use std::mem::MaybeUninit;
use std::os::fd::RawFd;
use std::sync::OnceLock;
use std::time::Duration;

use crate::netpoll::{Direction, Registration};
use crate::platform::Instant;

/// A socket's readiness registration with the netpoller.
pub struct SocketWaits {
    fd: RawFd,
    /// Made on the first wait: `None` when the netpoller does not take the
    /// socket, which then waits on the blocking pool.
    registration: OnceLock<Option<Registration>>,
}

impl SocketWaits {
    /// The waits of socket `fd`, which outlives this.
    #[must_use]
    pub fn new(fd: RawFd) -> Self {
        Self {
            fd,
            registration: OnceLock::new(),
        }
    }

    /// Parks the calling goroutine until the socket may be ready in
    /// `direction`: `Some(false)` when `deadline` passed first, `None` when
    /// the netpoller does not take the socket.
    fn park(&self, direction: Direction, deadline: Option<Instant>) -> Option<bool> {
        let registration = self
            .registration
            .get_or_init(|| Registration::new(&mut mio::unix::SourceFd(&self.fd)).ok())
            .as_ref()?;
        Some(registration.wait(direction, deadline))
    }
}

impl Drop for SocketWaits {
    fn drop(&mut self) {
        if let Some(Some(registration)) = self.registration.take() {
            registration.deregister(&mut mio::unix::SourceFd(&self.fd));
        }
    }
}

/// How a transfer through [`read`] or [`write_all`] ended.
pub enum Waited<T> {
    /// The transfer finished, or failed.
    Done(io::Result<T>),
    /// The netpoller does not take the socket; nothing was transferred, so
    /// the caller waits some other way.
    Unpolled,
}

/// The deadline `timeout` from now sets.
fn deadline(timeout: Option<Duration>) -> Option<Instant> {
    timeout.map(|after| Instant::now() + after)
}

/// The error a transfer whose deadline passed answers: the one a blocking
/// socket answers when its own timeout comes due.
fn timed_out() -> io::Error {
    io::Error::from(ErrorKind::WouldBlock)
}

/// Reads one chunk from stream socket `fd` into `buf`, parking between
/// tries until it is readable or `timeout` passes. `Ok(n)` initialised the
/// first `n` bytes of `buf`; `Ok(0)` is the peer's close.
pub fn read(
    fd: RawFd,
    waits: &SocketWaits,
    buf: &mut [MaybeUninit<u8>],
    timeout: Option<Duration>,
) -> Waited<usize> {
    let mut until = None;
    loop {
        if let Some(done) = recv_now(fd, buf) {
            return Waited::Done(done);
        }
        let at = *until.get_or_insert_with(|| deadline(timeout));
        match waits.park(Direction::Read, at) {
            Some(true) => {}
            Some(false) => return Waited::Done(Err(timed_out())),
            None => return Waited::Unpolled,
        }
    }
}

/// Reads one chunk of at most `max` bytes from stream socket `fd`, as
/// [`read`] does, and hands the bytes that arrived to `take`. They land in
/// room the worker thread keeps between reads, so a read that asks for more
/// than arrives neither zeroes nor allocates the difference.
pub fn read_bytes<T>(
    fd: RawFd,
    waits: &SocketWaits,
    max: usize,
    timeout: Option<Duration>,
    take: impl FnOnce(&[u8]) -> T,
) -> Waited<T> {
    let mut until = None;
    loop {
        // The room is borrowed only for the attempt: a goroutine parked below
        // may resume on another thread, whose room is its own.
        // The bytes stay in the room until this thread next borrows it, which
        // is the borrow that hands them on.
        if let Some(done) = with_scratch(max, |room| recv_now(fd, as_uninit(room))) {
            return Waited::Done(done.map(|n| with_scratch(n, |room| take(room))));
        }
        let at = *until.get_or_insert_with(|| deadline(timeout));
        match waits.park(Direction::Read, at) {
            Some(true) => {}
            Some(false) => return Waited::Done(Err(timed_out())),
            None => return Waited::Unpolled,
        }
    }
}

/// Reads past this size get room of their own rather than growing the
/// thread's.
const SCRATCH_LIMIT: usize = 1 << 20;

thread_local! {
    /// Room for receiving a chunk before it is copied to where it belongs.
    static SCRATCH: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Runs `f` over at least `len` bytes of room this thread keeps, zeroed only
/// when the room grows. `f` must not park: the room belongs to the thread,
/// not to the goroutine.
// Not inlined: a goroutine that parks between two calls may be on another
// thread, and each call must find that thread's room.
#[inline(never)]
pub fn with_scratch<R>(len: usize, f: impl FnOnce(&mut [u8]) -> R) -> R {
    if len > SCRATCH_LIMIT {
        return f(&mut vec![0; len]);
    }
    SCRATCH.with_borrow_mut(|room| {
        if room.len() < len {
            room.resize(len, 0);
        }
        f(&mut room[..len])
    })
}

/// `buf` as room a receive may fill; it holds bytes already, so whatever the
/// receive leaves is still initialised.
pub fn as_uninit(buf: &mut [u8]) -> &mut [MaybeUninit<u8>] {
    // SAFETY: `MaybeUninit<u8>` has `u8`'s layout, and writers of the view
    // write only initialised bytes.
    unsafe { &mut *(std::ptr::from_mut(buf) as *mut [MaybeUninit<u8>]) }
}

/// Writes all of `bytes` to stream socket `fd`, parking whenever the peer's
/// window is full until it takes more or `timeout` passes.
pub fn write_all(
    fd: RawFd,
    waits: &SocketWaits,
    bytes: &[u8],
    timeout: Option<Duration>,
) -> Waited<()> {
    let mut sent = 0;
    let mut until = None;
    loop {
        match send_now(fd, &bytes[sent..]) {
            Ok(n) => sent += n,
            Err(e) => return Waited::Done(Err(e)),
        }
        if sent == bytes.len() {
            return Waited::Done(Ok(()));
        }
        let at = *until.get_or_insert_with(|| deadline(timeout));
        match waits.park(Direction::Write, at) {
            Some(true) => {}
            Some(false) => return Waited::Done(Err(timed_out())),
            // Part of the bytes may be gone already: the caller finishes the
            // rest some other way.
            None if sent == 0 => return Waited::Unpolled,
            None => return Waited::Done(write_rest_blocking(fd, &bytes[sent..])),
        }
    }
}

/// Writes `rest` to `fd`, waiting in the kernel: the last resort for a socket
/// the netpoller refused after part of a write already went out.
fn write_rest_blocking(fd: RawFd, rest: &[u8]) -> io::Result<()> {
    let mut sent = 0;
    while sent < rest.len() {
        // SAFETY: `fd` is the caller's open socket and `rest[sent..]` is
        // valid for its length in readable bytes.
        let n = unsafe {
            libc::send(
                fd,
                rest[sent..].as_ptr().cast(),
                rest.len() - sent,
                SEND_FLAGS & !libc::MSG_DONTWAIT,
            )
        };
        if let Ok(n) = usize::try_from(n) {
            sent += n;
            continue;
        }
        let err = io::Error::last_os_error();
        if err.kind() != ErrorKind::Interrupted {
            return Err(err);
        }
    }
    Ok(())
}

/// Reads what socket `fd` has queued into `buf` without waiting, or `None`
/// when nothing is queued yet. `Ok(n)` initialised the first `n` bytes.
pub fn recv_now(fd: RawFd, buf: &mut [MaybeUninit<u8>]) -> Option<io::Result<usize>> {
    loop {
        // SAFETY: `fd` is the caller's open socket, and `buf` is valid for
        // `buf.len()` writable bytes, which the kernel fills with initialised
        // ones.
        let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), libc::MSG_DONTWAIT) };
        if let Ok(n) = usize::try_from(n) {
            return Some(Ok(n));
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            ErrorKind::Interrupted => {}
            ErrorKind::WouldBlock => return None,
            _ => return Some(Err(err)),
        }
    }
}

// Linux raises SIGPIPE on a send to a closed peer unless asked not to; Apple
// platforms carry `SO_NOSIGPIPE` on every socket `std` opens.
#[cfg(any(target_os = "linux", target_os = "android"))]
const SEND_FLAGS: libc::c_int = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const SEND_FLAGS: libc::c_int = libc::MSG_DONTWAIT;

/// Sends as much of `bytes` as socket `fd` takes without waiting, answering
/// how many it took.
pub fn send_now(fd: RawFd, bytes: &[u8]) -> io::Result<usize> {
    let mut sent = 0;
    while sent < bytes.len() {
        let rest = &bytes[sent..];
        // SAFETY: `fd` is the caller's open socket, and `rest` is valid for
        // `rest.len()` readable bytes.
        let n = unsafe { libc::send(fd, rest.as_ptr().cast(), rest.len(), SEND_FLAGS) };
        if let Ok(n) = usize::try_from(n) {
            sent += n;
            continue;
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            ErrorKind::WouldBlock => break,
            ErrorKind::Interrupted => {}
            _ => return Err(err),
        }
    }
    Ok(sent)
}

/// Parks the calling goroutine until the socket may be ready to read (to
/// accept, for a listener) or, when `writable`, to write; `None` when the
/// netpoller does not take it.
pub fn park(waits: &SocketWaits, writable: bool) -> Option<bool> {
    let direction = if writable {
        Direction::Write
    } else {
        Direction::Read
    };
    waits.park(direction, None)
}
