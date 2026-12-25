//! The finished responses of one HTTP connection that are not on the wire yet.
//!
//! A client that pipelines sends requests without waiting for answers, so the
//! responses to requests that have already arrived go out in one write. A
//! finished response never waits for a handler that is waiting itself: when
//! the goroutine running the handler suspends, its worker sends what the
//! connection holds.

use std::cell::UnsafeCell;
use std::io::Write;

use super::http_server::RawPeerSocket;

/// Bytes past which held responses are written even though another request
/// has already arrived.
const MAX_HELD_BYTES: usize = 64 * 1024;

/// Responses in request order, and how many of their bytes were sent.
#[derive(Debug, Default)]
struct Held {
    bytes: Vec<u8>,
    sent: usize,
}

impl Held {
    /// Sends what the socket takes without waiting. What is left, and any
    /// error, stays for the connection's next write.
    fn send_now(&mut self, socket: RawPeerSocket) {
        // SAFETY: the connection that owns `socket` is on the stack of the
        // goroutine whose handler is running, so the socket is open, and
        // `ManuallyDrop` leaves it open.
        let stream = unsafe { borrow_stream(socket) };
        while self.sent < self.bytes.len() {
            match (&*stream).write(&self.bytes[self.sent..]) {
                Ok(0) => return,
                Ok(n) => self.sent += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    }
}

/// A view of `socket` that does not close it.
///
/// # Safety
///
/// `socket` is an open, non-blocking TCP socket for as long as the answer is
/// used.
#[cfg(unix)]
pub(crate) unsafe fn borrow_stream(
    socket: RawPeerSocket,
) -> std::mem::ManuallyDrop<std::net::TcpStream> {
    use std::os::fd::FromRawFd;
    // SAFETY: this function's contract is the one the callee states.
    std::mem::ManuallyDrop::new(unsafe { std::net::TcpStream::from_raw_fd(socket) })
}

/// A view of `socket` that does not close it.
///
/// # Safety
///
/// `socket` is an open, non-blocking TCP socket for as long as the answer is
/// used.
#[cfg(windows)]
pub(crate) unsafe fn borrow_stream(
    socket: RawPeerSocket,
) -> std::mem::ManuallyDrop<std::net::TcpStream> {
    use std::os::windows::io::FromRawSocket;
    // SAFETY: this function's contract is the one the callee states.
    std::mem::ManuallyDrop::new(unsafe { std::net::TcpStream::from_raw_socket(socket) })
}

thread_local! {
    /// The held responses of the connection whose handler this thread runs.
    /// The [`HandlerRun`] that publishes them clears this before the
    /// connection's responses can go away, so the pointer is live while set.
    static RUNNING: std::cell::Cell<Option<(*mut Held, RawPeerSocket)>> =
        const { std::cell::Cell::new(None) };
}

/// Sends the responses held by the connection whose handler just stopped
/// running on this thread, without waiting for the socket.
// A goroutine can resume on another thread, so each read of the thread-local
// stays in a function of its own.
#[inline(never)]
pub(crate) fn send_held() {
    // A thread on its way out runs no handler.
    let running = RUNNING.try_with(std::cell::Cell::take).ok().flatten();
    if let Some((held, socket)) = running {
        // SAFETY: a published pointer names the held responses of a
        // connection whose `HandlerRun` is still alive (see `RUNNING`), and
        // this runs while that handler's goroutine suspends, so nothing else
        // reaches them meanwhile.
        unsafe { &mut *held }.send_now(socket);
    }
}

#[inline(never)]
fn set_running(running: Option<(*mut Held, RawPeerSocket)>) {
    RUNNING.set(running);
}

/// Keeps a connection's held responses within reach of [`send_held`] while
/// its handler runs.
pub(crate) struct HandlerRun(());

impl Drop for HandlerRun {
    fn drop(&mut self) {
        set_running(None);
    }
}

/// One connection's finished responses.
///
/// Only the connection's own goroutine reaches them, and [`send_held`] while
/// that goroutine suspends, which no method here does, so no two of them
/// ever use the responses at once.
#[derive(Debug, Default)]
pub(crate) struct Responses {
    held: Box<UnsafeCell<Held>>,
    /// How many bytes `held` holds; [`send_held`] only advances what was sent.
    held_len: std::cell::Cell<usize>,
}

impl Responses {
    pub(crate) fn is_empty(&self) -> bool {
        self.held_len.get() == 0
    }

    /// How many bytes are held, sent or not.
    pub(crate) fn len(&self) -> usize {
        self.held_len.get()
    }

    /// Whether enough is held that it should be written now.
    pub(crate) fn is_full(&self) -> bool {
        self.held_len.get() >= MAX_HELD_BYTES
    }

    /// Holds `response` behind the ones already here.
    pub(crate) fn push(&self, response: &[u8]) {
        // SAFETY: nothing else uses the responses during this call (see
        // `Responses`).
        let held = unsafe { &mut *self.held.get() };
        held.bytes.extend_from_slice(response);
        self.held_len.set(held.bytes.len());
    }

    /// Moves everything held and not yet sent to the end of `into`.
    pub(crate) fn move_into(&self, into: &mut Vec<u8>) {
        // SAFETY: nothing else uses the responses during this call (see
        // `Responses`).
        let held = unsafe { &mut *self.held.get() };
        into.extend_from_slice(&held.bytes[held.sent..]);
        held.bytes.clear();
        held.sent = 0;
        self.held_len.set(0);
    }

    /// Lets the handler about to run on `socket`'s connection send these
    /// responses if it suspends.
    pub(crate) fn handler_runs(&self, socket: RawPeerSocket) -> HandlerRun {
        set_running(Some((self.held.get(), socket)));
        HandlerRun(())
    }

    /// Writes everything held through `write`, and holds nothing after,
    /// whether or not the write succeeds.
    #[inline]
    pub(crate) fn write_with(
        &self,
        write: impl FnOnce(&[u8]) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        if self.is_empty() {
            return Ok(());
        }
        // Taken out of the cell: the write can suspend this goroutine.
        // SAFETY: nothing else uses the responses during this statement (see
        // `Responses`).
        let mut held = std::mem::take(unsafe { &mut *self.held.get() });
        self.held_len.set(0);
        let written = if held.sent == held.bytes.len() {
            Ok(())
        } else {
            write(&held.bytes[held.sent..])
        };
        held.bytes.clear();
        super::http_server::release_idle_buffer(&mut held.bytes);
        held.sent = 0;
        // SAFETY: as above.
        unsafe { *self.held.get() = held };
        written
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn connected() -> (std::net::TcpStream, std::net::TcpStream) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let client =
            std::net::TcpStream::connect(listener.local_addr().expect("addr")).expect("connect");
        let (server, _) = listener.accept().expect("accept");
        server.set_nonblocking(true).expect("nonblocking");
        (client, server)
    }

    #[cfg(unix)]
    fn raw(stream: &std::net::TcpStream) -> RawPeerSocket {
        std::os::fd::AsRawFd::as_raw_fd(stream)
    }

    #[cfg(windows)]
    fn raw(stream: &std::net::TcpStream) -> RawPeerSocket {
        std::os::windows::io::AsRawSocket::as_raw_socket(stream)
    }

    #[test]
    #[cfg_attr(miri, ignore)] // Miri has no loopback sockets.
    fn a_suspended_handler_sends_what_its_connection_holds_once() {
        let (mut client, server) = connected();
        let responses = Responses::default();
        responses.push(b"first");
        let run = responses.handler_runs(raw(&server));
        send_held();
        send_held();
        drop(run);
        responses.push(b"second");
        responses
            .write_with(|rest| {
                assert_eq!(
                    rest, b"second",
                    "the bytes already sent are not written again"
                );
                (&server).write_all(rest)
            })
            .expect("write");
        assert!(responses.is_empty());
        let mut got = [0u8; 11];
        client.read_exact(&mut got).expect("read");
        assert_eq!(&got, b"firstsecond");
    }

    #[test]
    #[cfg_attr(miri, ignore)] // Miri has no loopback sockets.
    fn a_finished_handler_leaves_nothing_for_the_next_goroutine_to_send() {
        let (client, server) = connected();
        let responses = Responses::default();
        responses.push(b"held");
        drop(responses.handler_runs(raw(&server)));
        send_held();
        client.set_nonblocking(true).expect("nonblocking");
        let read = (&client).read(&mut [0u8; 8]);
        assert_eq!(
            read.expect_err("nothing was sent").kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert!(!responses.is_empty());
    }
}
