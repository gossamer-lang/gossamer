//! The handoff of an HTTP connection to a WebSocket handler, shared by the
//! servers of every tier.
//!
//! A server gives each connection one [`UpgradeSlot`] and attaches it to
//! every request read off that connection, copies included. A handler that
//! calls `websocket::upgrade` offers a [`Takeover`] into the slot and answers
//! the `101 Switching Protocols` response. Once the server has written a
//! `101` for a request whose slot holds an offer, it stops reading HTTP and
//! hands the socket to the offer as a [`Transport`]. An offer whose response
//! did not stay a `101` (middleware answered something else in its place) is
//! dropped unused, and the connection goes on serving HTTP.

use std::io::{Read, Write};
use std::sync::Arc;

use parking_lot::Mutex;

/// A connection's byte stream, whatever carries it.
pub trait Stream: Read + Write + Send {}

impl<T: Read + Write + Send> Stream for T {}

/// The byte stream a WebSocket runs over: bytes the HTTP server had already
/// read past the upgrade request, then the connection itself.
pub struct Transport {
    pending: Vec<u8>,
    consumed: usize,
    // Plain TCP, a goroutine-parked socket, and TLS all carry a WebSocket, so
    // the stream is chosen at run time.
    inner: Box<dyn Stream>,
}

impl Transport {
    /// A transport over `inner` that first answers `pending`.
    #[must_use]
    pub fn new(pending: Vec<u8>, inner: Box<dyn Stream>) -> Self {
        Self {
            pending,
            consumed: 0,
            inner,
        }
    }

    /// A transport over a connection nothing has read from yet.
    #[must_use]
    pub fn fresh(inner: Box<dyn Stream>) -> Self {
        Self::new(Vec::new(), inner)
    }
}

impl Read for Transport {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.consumed < self.pending.len() {
            let available = &self.pending[self.consumed..];
            let take = available.len().min(out.len());
            out[..take].copy_from_slice(&available[..take]);
            self.consumed += take;
            if self.consumed == self.pending.len() {
                self.pending = Vec::new();
                self.consumed = 0;
            }
            return Ok(take);
        }
        self.inner.read(out)
    }
}

impl Write for Transport {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// What runs the WebSocket once the server hands the connection over.
pub type Takeover = Box<dyn FnOnce(Transport) + Send>;

/// The upgrade offer of one connection's request in flight.
#[derive(Clone, Default)]
pub struct UpgradeSlot(Arc<SlotState>);

#[derive(Default)]
struct SlotState {
    offer: Mutex<Option<Takeover>>,
    /// Set once an offer is stored, so the server's look after every request
    /// takes no lock when no request upgraded.
    offered: std::sync::atomic::AtomicBool,
}

impl UpgradeSlot {
    /// A slot holding no offer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records `takeover` as the request's upgrade, replacing an earlier
    /// offer.
    pub fn offer(&self, takeover: Takeover) {
        *self.0.offer.lock() = Some(takeover);
        self.0
            .offered
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Whether the request made an offer nothing has taken.
    #[must_use]
    pub fn is_offered(&self) -> bool {
        self.0.offered.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Removes and answers the offer, if the request made one.
    #[must_use]
    pub fn take(&self) -> Option<Takeover> {
        if !self.0.offered.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let mut offer = self.0.offer.lock();
        self.0
            .offered
            .store(false, std::sync::atomic::Ordering::Release);
        offer.take()
    }
}

impl std::fmt::Debug for UpgradeSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let offered = self.0.offer.lock().is_some();
        f.debug_struct("UpgradeSlot")
            .field("offered", &offered)
            .finish()
    }
}

/// Whether a response head written as `HTTP/1.1 101 ...` switches protocols.
#[must_use]
pub fn head_switches_protocols(head: &[u8]) -> bool {
    head.splitn(3, |b| *b == b' ').nth(1) == Some(b"101")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_reads_pending_bytes_before_the_stream() {
        let stream = std::io::Cursor::new(b"world".to_vec());
        let mut transport = Transport::new(b"hello ".to_vec(), Box::new(stream));
        let mut text = String::new();
        transport.read_to_string(&mut text).unwrap();
        assert_eq!(text, "hello world");
    }

    #[test]
    fn slot_answers_an_offer_once() {
        let slot = UpgradeSlot::new();
        let copy = slot.clone();
        copy.offer(Box::new(|_| {}));
        assert!(slot.take().is_some());
        assert!(slot.take().is_none());
    }

    #[test]
    fn only_a_101_head_switches_protocols() {
        assert!(head_switches_protocols(
            b"HTTP/1.1 101 Switching Protocols\r\n"
        ));
        assert!(!head_switches_protocols(b"HTTP/1.1 200 OK\r\n"));
        assert!(!head_switches_protocols(b"HTTP/1.1 1010 X\r\n"));
    }
}
