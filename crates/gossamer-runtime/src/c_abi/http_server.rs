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

use std::hint::cold_path;
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::raw::c_char;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use super::http_accept::Accepted;
use super::http_conns::{Begun, Concluded, Connection, Served, ServerKit};
use super::*;

// ---------------------------------------------------------------
// HTTP server
// ---------------------------------------------------------------
//
// HTTP/1 TCP listener with scheduler-owned, non-blocking connections.
// Each serving goroutine keeps a `ConnScratch` it reuses for every
// request on every connection, so the steady state allocates
// nothing on the parse / response paths beyond what the user's
// handler does inside the gossamer arena (which is reset
// between requests). Phase 2 of the http_optimizations plan
// swaps `parse_request_into` for httparse and adds
// BufReader/BufWriter; today the parser is a naive CRLF split
// that's enough for HTTP/1.1 keep-alive bench traffic.

pub(crate) const STATIC_OK_RESPONSE: &[u8] =
    b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok";
pub(crate) const RESPONSE_500_BYTES: &[u8] = b"HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 21\r\nConnection: keep-alive\r\n\r\ninternal server error";
/// The same answer for a connection that ends with it, so the header a
/// client reads is the one the socket then does.
const RESPONSE_500_CLOSE_BYTES: &[u8] = b"HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 21\r\nConnection: close\r\n\r\ninternal server error";
const RESPONSE_400_BYTES: &[u8] =
    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const RESPONSE_413_BYTES: &[u8] =
    b"HTTP/1.1 413 Content Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const RESPONSE_431_BYTES: &[u8] =
    b"HTTP/1.1 431 Request Header Fields Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

// Upper bound on the request head (request line plus header block)
// before its terminating CRLFCRLF. A client that streams header bytes
// without ever completing the head would otherwise grow the read
// accumulator without limit. Parity source of truth: the interp
// server's 8 KiB `Config::default().max_header_bytes`
// (gossamer-std/src/http.rs).
const MAX_REQUEST_HEAD_BYTES: usize = 8 * 1024;

// Upper bound on a request body, Content-Length-declared or
// de-chunked. Parity source of truth: the interp server's
// `Config::default().max_body_bytes` (gossamer-std/src/http.rs,
// 1 MiB) - interp `http::serve` builds that default config
// (gossamer-interp builtins.rs, `http_std::server::Config::default()`)
// with no Gossamer-level or env override, so the compiled tier
// enforces the same fixed cap. Also keeps `header_end +
// content_length` from overflowing on a hostile Content-Length.
const MAX_REQUEST_BODY_BYTES: usize = 1024 * 1024;

// Longest accepted chunk-size line (hex size + optional chunk
// extension). The hex part itself is capped at 16 digits to mirror
// the interp decoder's `max_size_digits`; this bounds the
// extension tail so a hostile peer cannot stream an endless line.
const MAX_CHUNK_SIZE_LINE_BYTES: usize = 1024;

// Cap on the trailer block after the terminal 0-chunk. Mirrors the
// interp server's 8 KiB `max_header_bytes` header-block cap -
// trailers are headers.
const MAX_TRAILER_BYTES: usize = 8 * 1024;

/// The bounds one server applies to every connection it accepts.
///
/// `http::serve` uses the defaults; a `http::Server` sets what it needs.
/// Every default is the interp tier's `Config::default()`, so the two
/// tiers refuse and accept the same requests.
#[derive(Debug, Clone)]
pub struct ServerLimits {
    /// How long the request line plus header block has to arrive. Zero
    /// disables it. Slowloris protection: a socket idle timeout does not
    /// bound a client that trickles one header every 25 seconds.
    pub read_header_timeout_ms: u64,
    /// How long the body has to arrive after the headers. Zero disables.
    pub read_body_timeout_ms: u64,
    /// How long a response has to reach a peer that stopped reading.
    pub write_timeout_ms: u64,
    /// How long a keep-alive connection may sit between requests.
    pub idle_timeout_ms: u64,
    /// Largest accepted header block; past it the answer is 431.
    pub max_header_bytes: usize,
    /// Largest accepted body; past it the answer is 413.
    pub max_body_bytes: usize,
    /// Largest number of live connections; past it the answer is 503. `None`
    /// admits every connection the process has descriptors for.
    pub max_connections: Option<usize>,
    /// `Server` response header, or empty to send none.
    pub server_name: String,
    /// How long one request's context lives before it is cancelled.
    /// Zero leaves the request uncancelled by time - it still ends when
    /// the handler returns, the peer disconnects, or shutdown begins.
    pub request_timeout_ms: u64,
    /// Whether the server may be replaced while the process runs. If so, its
    /// handler is freed when it stops.
    pub reloadable: bool,
    /// The environment of the `on_panic` hook, a closure compiled as
    /// `PanicHookFn`, or 0 for none. The server holds its reference.
    pub on_panic: usize,
}

impl Default for ServerLimits {
    fn default() -> Self {
        Self {
            read_header_timeout_ms: http_read_timeout_ms().unwrap_or(0),
            read_body_timeout_ms: http_read_timeout_ms().unwrap_or(0),
            write_timeout_ms: http_write_timeout_ms().unwrap_or(0),
            idle_timeout_ms: http_read_timeout_ms().unwrap_or(0),
            max_header_bytes: MAX_REQUEST_HEAD_BYTES,
            max_body_bytes: MAX_REQUEST_BODY_BYTES,
            max_connections: None,
            server_name: SERVER_HEADER.to_string(),
            request_timeout_ms: 0,
            reloadable: false,
            on_panic: 0,
        }
    }
}

impl ServerLimits {
    /// Cap on the raw, still-encoded bytes of one chunked frame. The
    /// decoded cap bounds payload; this bounds framing overhead, so a
    /// peer drip-feeding 1-byte chunks with maximal extensions cannot
    /// grow the accumulator without limit.
    fn max_chunked_raw_bytes(&self) -> usize {
        self.max_body_bytes
            .saturating_mul(2)
            .saturating_add(16 * 1024)
    }
}

/// Per-connection mutable scratch. Reused across keep-alive
/// requests so steady state allocates only inside the gossamer
/// arena, which is reset between requests.
pub(crate) struct ConnScratch {
    /// Filled in place by `parse_request_into` and lent to the user handler.
    /// It is used from request to request unless a handler keeps it, in which
    /// case the next request is read into one of its own.
    request: crate::c_abi::http_client::HeldRequest,
    /// Where `request`'s handler offers to take its connection over.
    upgrade: crate::ws_upgrade::UpgradeSlot,
    /// Bytes read and not answered yet, none while a connection rests.
    accum: ReadBuf,
    /// Finished responses, `None` while a connection holds them.
    responses: Option<super::http_responses::Responses>,
    /// Bytes written to the wire. Truncated, never freed,
    /// across requests.
    response_buf: Vec<u8>,
}

impl ConnScratch {
    pub(crate) fn new() -> Self {
        let upgrade = crate::ws_upgrade::UpgradeSlot::new();
        Self {
            request: crate::c_abi::http_client::HeldRequest::new(scratch_request(&upgrade)),
            upgrade,
            accum: ReadBuf::default(),
            responses: None,
            response_buf: Vec::new(),
        }
    }

    /// Lets go of what the last request held, keeping buffers of an ordinary
    /// size. A connection counts as over once it closes, so nothing one of its
    /// requests held may wait here for the goroutine's next connection.
    #[inline]
    fn release_request(&mut self) {
        if self.request.shared_elsewhere() {
            self.upgrade = crate::ws_upgrade::UpgradeSlot::new();
            self.request.replace(scratch_request(&self.upgrade));
            return;
        }
        self.forget_last();
        let request = &mut *self.request;
        request.context_site = None;
        release_idle_buffer(&mut request.body);
    }

    /// Starts the request just read: its deadline runs from here, and its
    /// context is opened the first time its handler asks for one. A peer that
    /// goes away while the handler runs cancels whatever the request opened,
    /// so work it asked for stops instead of being paid for after it left.
    #[inline]
    fn open_request(&mut self, limits: &ServerLimits) {
        let deadline = (limits.request_timeout_ms != 0).then(|| {
            cold_path();
            crate::platform::coarse_deadline(std::time::Duration::from_millis(
                limits.request_timeout_ms,
            ))
        });
        if let Some(site) = self.request.context_site.as_mut() {
            site.deadline = deadline;
            site.live.store(true, std::sync::atomic::Ordering::Release);
        }
    }

    /// Whether the request opened a context, whose end may wake or start
    /// goroutines.
    fn request_opened_context(&self, watch: &PeerWatch) -> bool {
        self.request.context != 0 || watch.ctx.load(std::sync::atomic::Ordering::Acquire) != 0
    }

    /// Empties what the last request brought and its handler left on it.
    #[inline]
    fn forget_last(&mut self) {
        let request = &mut *self.request;
        request.headers.clear();
        request.body.clear();
        // Few handlers read or leave any of these.
        if !request.params.is_empty() {
            request.params.clear();
        }
        if !request.values.is_empty() {
            request.values.clear();
        }
        // The path's string stays for the next request, which takes it only
        // when its own path has the same bytes.
        request.path_text.release_if_long();
    }

    /// Makes `request` ready for the next one on the connection `watch`
    /// watches: the last one's own when no handler kept it, a new one
    /// otherwise. A kept request keeps its upgrade slot, which then reaches
    /// no later request's connection.
    #[inline]
    fn renew_request(&mut self, watch: &Arc<PeerWatch>, peer: &str) {
        if self.request.shared_elsewhere() {
            self.upgrade = crate::ws_upgrade::UpgradeSlot::new();
            self.request.replace(scratch_request(&self.upgrade));
        }
        match self.request.context_site.as_mut() {
            Some(site) if site.watch.is(watch) => {}
            site => {
                let fresh = crate::c_abi::http_client::RequestContextSite {
                    deadline: None,
                    // SAFETY: the connection holds `watch` until its handler
                    // returns, when `HandlerCall::run` has a request the
                    // handler kept take a share.
                    watch: unsafe { crate::c_abi::http_client::LentWatch::new(watch) },
                    live: std::sync::atomic::AtomicBool::new(false),
                };
                match site {
                    Some(site) => *site = fresh,
                    None => self.request.context_site = Some(fresh),
                }
            }
        }
        // Capacities persist, so an ordinary request allocates nothing here.
        self.forget_last();
        let request = &mut *self.request;
        request.method.clear();
        request.url.clear();
        request.body_offset = 0;
        request.peer.clear();
        request.peer.push_str(peer);
        request.context = 0;
        drop(self.upgrade.take());
    }
}

/// An empty request with room for a typical request's method and target.
fn scratch_request(upgrade: &crate::ws_upgrade::UpgradeSlot) -> GosHttpRequest {
    let mut request = crate::c_abi::http_client::empty_request();
    request.upgrade = Some(upgrade.clone());
    request.method.reserve(8);
    request.url.reserve(64);
    request
}

/// Per-connection idle / slow-read timeout in milliseconds. Mirrors the
/// interp tier's 30s default; `GOSSAMER_HTTP_READ_TIMEOUT_MS=0` disables
/// it.
const DEFAULT_HTTP_READ_TIMEOUT_MS: u64 = 30_000;

/// Per-connection write timeout. A peer which stops reading must not retain a
/// scheduler goroutine forever while its send buffer remains full. The interp
/// server uses the same 30s default for its write timeout.
const DEFAULT_HTTP_WRITE_TIMEOUT_MS: u64 = 30_000;

/// Returns the configured idle / slow-read timeout. A zero value disables
/// it. Every compiled HTTP transport consumes this through the netpoller.
fn http_read_timeout_ms() -> Option<u64> {
    let ms = std::env::var("GOSSAMER_HTTP_READ_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(DEFAULT_HTTP_READ_TIMEOUT_MS);
    (ms != 0).then_some(ms)
}

/// Returns the configured response-write timeout. `0` disables it. Kept
/// separate from the read setting so a deployment can allow long uploads
/// without granting an unbounded slow-reader resource hold.
fn http_write_timeout_ms() -> Option<u64> {
    let ms = std::env::var("GOSSAMER_HTTP_WRITE_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(DEFAULT_HTTP_WRITE_TIMEOUT_MS);
    (ms != 0).then_some(ms)
}

/// Applies the compiled server's slow-peer limits before transferring an
/// accepted socket to its connection thread. The timeout is socket-local, so
/// one stalled peer cannot retain a thread indefinitely.
pub(super) fn configure_socket_timeouts(stream: &TcpStream) {
    let read = http_read_timeout_ms().map(std::time::Duration::from_millis);
    let write = http_write_timeout_ms().map(std::time::Duration::from_millis);
    let _ = stream.set_read_timeout(read);
    let _ = stream.set_write_timeout(write);
}

pub(super) const RESPONSE_503_BYTES: &[u8] =
    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

/// Packs an `Err(errors::Error)` runtime `Result` carrying `msg` -
/// the bind-failure value `gos_rt_http_serve` and
/// `gos_rt_http2_bind_and_run_h2c` hand back to the caller's
/// `Result<(), http::Error>` match.
fn http_serve_err_result(msg: &str) -> i128 {
    let err = crate::c_abi::errors::error_new_from_bytes(msg.as_bytes());
    super::result::pack_result(1, err as i64)
}

/// Starts an HTTP listener and dispatches each request to
/// `handler_fn(handler_env, request)`. Returns 200/payload from
/// the handler's `Ok(Response)`, 500 from `Err`, and a static
/// `200 OK\r\n\r\nok` when `handler_fn` is null (legacy stub).
///
/// Returns the Gossamer-visible `Result<(), http::Error>`: a
/// packed `Err` when the address cannot be bound (interp parity -
/// the VM hands the same `Err` to the caller's match), or a packed
/// `Ok(())` if the accept loop ever exits (graceful shutdown).
///
/// Every connection is admitted. Running out of descriptors is an accept
/// error, which the accept loop waits out.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_http_serve(
    addr: *const c_char,
    handler_env: *mut u8,
    handler_fn: i64,
) -> i128 {
    {
        let addr_s = if addr.is_null() {
            "0.0.0.0:8080".to_string()
        } else {
            // SAFETY: `addr` is this shim's argument, live for the call (C-ABI contract) or null,
            // which `gos_str_arg_string` accepts.
            unsafe { crate::c_abi::gos_str_arg_string(addr) }
        };
        let listener = match crate::listen::bind_tcp(&addr_s) {
            Ok(l) => l,
            Err(e) => {
                // Startup-time failure: hand back `Err` with the
                // interp's message shape so all tiers print the same
                // text from `match http::serve(..) { Err(e) => .. }`.
                return http_serve_err_result(&format!("http::serve: {e}"));
            }
        };
        let env_addr = handler_env as usize;
        let fn_addr = handler_fn as usize;
        // SAFETY: the caller passes the live environment its handler takes (C-ABI contract).
        let _serving = unsafe { begin_serving(env_addr, fn_addr, false) };
        serve_listener(listener, Arc::new(Site::unlimited(env_addr, fn_addr)), None);
    }
    // The accept loop exited: graceful shutdown request or a fatal
    // listener error. Either way the server ran - report `Ok(())`,
    // matching the interp's `bind_and_run` return shape.
    super::result::pack_result(0, 0)
}

/// Where an accepted connection runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnHome {
    /// A goroutine while it is served, and none between requests. The
    /// connection's transfers must park the goroutine rather than block
    /// ([`GoroutineTcpConn`]), so one waiting on its peer holds no thread.
    Goroutine,
    /// An OS thread of its own, with the socket's deadlines applied, for a
    /// transport whose I/O blocks.
    Thread,
}

/// A configured server's shutdown flag, count of requests being answered, and
/// open connections.
///
/// A request counts from its handler's start until its response is written,
/// so a keep-alive connection waiting between requests is not work a
/// shutdown drains: the shutdown closes it. Once shutdown begins, a
/// connection answering a request closes after the response it is writing.
pub(crate) struct RequestGate {
    pub(crate) shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub(crate) conns: std::sync::Arc<OpenConns>,
}

impl RequestGate {
    fn closing(&self) -> bool {
        // Sequentially consistent with the store `shutdown` makes before it
        // closes idle connections, so a connection turning idle either sees
        // the flag or is seen idle.
        self.shutdown.load(Ordering::SeqCst) || crate::sched_global::is_shutdown_requested()
    }
}

/// Where a connection is between requests, as [`OpenConns`] tracks it.
mod conn_state {
    pub(super) const IDLE: u8 = 0;
    pub(super) const BUSY: u8 = 1;
    pub(super) const CLOSED: u8 = 2;
}

/// A server's open connections, so a shutdown can close the ones waiting
/// between requests.
#[derive(Default, Debug)]
pub struct OpenConns {
    next_id: std::sync::atomic::AtomicU64,
    /// The connections by id, spread over several tables: every connection
    /// opened or closed locks one, from whichever worker serves it.
    conns: [crossbeam_utils::CachePadded<ConnTable>; CONN_TABLES],
    open: crate::drain::Drain,
}

type ConnTable = parking_lot::Mutex<std::collections::HashMap<u64, OpenConn>>;

const CONN_TABLES: usize = 16;

/// The socket used to close an idle connection at shutdown.
#[derive(Debug)]
enum OpenSocket {
    /// A duplicate descriptor.
    Shared(TcpStream),
    /// The connection's own descriptor. The connection removes itself from
    /// [`OpenConns`] before closing it.
    #[cfg(any(unix, windows))]
    Borrowed(RawPeerSocket),
}

impl OpenSocket {
    fn close(&self) {
        match self {
            Self::Shared(socket) => drop(socket.shutdown(Shutdown::Both)),
            #[cfg(any(unix, windows))]
            Self::Borrowed(socket) => {
                // SAFETY: the connection that owns `socket` leaves the table,
                // under the lock the caller holds, before it closes it.
                let socket = unsafe { super::http_responses::borrow_stream(*socket) };
                drop(socket.shutdown(Shutdown::Both));
            }
        }
    }
}

/// One open connection: its socket and its state.
#[derive(Debug)]
struct OpenConn {
    socket: OpenSocket,
    state: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

impl OpenConns {
    /// Tracks the connection on `stream` until the answer is dropped, or
    /// `None` when its socket cannot be shared.
    pub fn track(self: &std::sync::Arc<Self>, stream: &TcpStream) -> Option<TrackedConn> {
        Some(self.enter(OpenSocket::Shared(stream.try_clone().ok()?)))
    }

    /// [`OpenConns::track`] without a second descriptor.
    ///
    /// # Safety
    /// `socket` must stay open until the returned guard is dropped.
    #[cfg(any(unix, windows))]
    unsafe fn track_borrowed(self: &std::sync::Arc<Self>, socket: RawPeerSocket) -> TrackedConn {
        self.enter(OpenSocket::Borrowed(socket))
    }

    /// Waits until every tracked connection has ended. A goroutine parks and
    /// gives its worker back; any other thread waits on a condvar.
    pub fn wait_drained(&self) {
        self.open.wait();
    }

    fn table(&self, id: u64) -> &ConnTable {
        &self.conns[id as usize % CONN_TABLES]
    }

    /// The number of connections handling a request.
    pub fn busy(&self) -> usize {
        self.conns
            .iter()
            .map(|table| {
                table
                    .lock()
                    .values()
                    .filter(|conn| conn.state.load(Ordering::SeqCst) == conn_state::BUSY)
                    .count()
            })
            .sum()
    }

    fn enter(self: &std::sync::Arc<Self>, socket: OpenSocket) -> TrackedConn {
        let state = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(conn_state::IDLE));
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.open.enter();
        self.table(id).lock().insert(
            id,
            OpenConn {
                socket,
                state: std::sync::Arc::clone(&state),
            },
        );
        TrackedConn {
            conns: std::sync::Arc::clone(self),
            id,
            state,
        }
    }

    /// Closes every connection waiting between requests. One answering a
    /// request closes once its response is written.
    pub fn close_idle(&self) {
        for table in &self.conns {
            for conn in table.lock().values() {
                if conn
                    .state
                    .compare_exchange(
                        conn_state::IDLE,
                        conn_state::CLOSED,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    )
                    .is_ok()
                {
                    conn.socket.close();
                }
            }
        }
    }
}

/// A connection's entry in [`OpenConns`], removed when the connection ends.
#[derive(Debug)]
pub struct TrackedConn {
    conns: std::sync::Arc<OpenConns>,
    id: u64,
    state: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

impl TrackedConn {
    /// Marks the connection busy answering a request, or answers `false` when
    /// a shutdown already closed it.
    pub fn begin_request(&self) -> bool {
        self.state
            .compare_exchange(
                conn_state::IDLE,
                conn_state::BUSY,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    /// Marks the connection idle again once its response is written. A
    /// shutdown that begins after this closes it.
    pub fn end_request(&self) {
        self.state.store(conn_state::IDLE, Ordering::SeqCst);
    }
}

impl Drop for TrackedConn {
    fn drop(&mut self) {
        self.conns.table(self.id).lock().remove(&self.id);
        self.conns.open.leave();
    }
}

/// One connection of a configured server, as its [`RequestGate`] sees it.
pub(crate) struct ConnGate<'a> {
    gate: &'a RequestGate,
    /// The connection's state in [`OpenConns`], `None` when it is not there.
    state: Option<std::sync::Arc<std::sync::atomic::AtomicU8>>,
}

impl<'a> ConnGate<'a> {
    fn new(gate: &'a RequestGate, tracked: Option<&TrackedConn>) -> Self {
        Self {
            gate,
            state: tracked.map(|tracked| std::sync::Arc::clone(&tracked.state)),
        }
    }

    fn closing(&self) -> bool {
        self.gate.closing()
    }

    /// Marks the connection busy. Returns `None` if shutdown already closed it.
    fn enter(&self) -> Option<InFlightRequest<'_>> {
        let state = self.state.as_deref();
        if state.is_some_and(|state| {
            state
                .compare_exchange(
                    conn_state::IDLE,
                    conn_state::BUSY,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_err()
        }) {
            return None;
        }
        Some(self.entered())
    }

    /// The mark a request already in flight left on the connection.
    fn entered(&self) -> InFlightRequest<'_> {
        InFlightRequest {
            state: self.state.as_deref(),
        }
    }
}

/// A request in progress. Shutdown waits until its response is written.
/// Each connection has its own state, so connections do not all update one
/// shared counter.
struct InFlightRequest<'a> {
    state: Option<&'a std::sync::atomic::AtomicU8>,
}

impl Drop for InFlightRequest<'_> {
    fn drop(&mut self) {
        if let Some(state) = self.state {
            state.store(conn_state::IDLE, Ordering::SeqCst);
        }
    }
}

/// Whether compiled code may pin the handler the next serve call takes. `server`
/// is the `http::Server` handle serving it, or -1 for a serve call with none.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_http_keeps_handler(server: i64) -> i64 {
    ffi_entry!({
        let reloadable = super::http_server_handle::is_reloadable(server);
        i64::from(super::rc::pin::may_pin_handler(reloadable))
    })
}

/// Starts serving the handler at `fn_addr`. Dropping the returned guard ends
/// it.
/// Pins the runtime's own handlers (middleware and routers). Compiled code pins
/// the program's handlers, because only it knows their layout.
///
/// # Safety
///
/// `env_addr` is the live environment `fn_addr` takes.
pub(crate) unsafe fn begin_serving(
    mut env_addr: usize,
    mut fn_addr: usize,
    reloadable: bool,
) -> super::rc::pin::Serving {
    use super::{http_bridges, http_middleware, rc::pin};
    let chained = http_middleware::gos_rt_middleware_serve as *const () as usize;
    let routed = http_bridges::gos_rt_router_serve as *const () as usize;
    if env_addr != 0
        && (fn_addr == chained || fn_addr == routed)
        && pin::may_pin_handler(reloadable)
    {
        while fn_addr == chained && env_addr != 0 {
            let chain = std::ptr::with_exposed_provenance_mut::<u8>(env_addr);
            // SAFETY: a middleware handler's environment is a live, counted chain node.
            unsafe {
                pin::gos_rt_rc_pin(chain);
                (env_addr, fn_addr) = http_middleware::wrapped_handler(chain);
            }
        }
        if fn_addr == routed && env_addr != 0 {
            // SAFETY: a router handler's environment is a live router.
            unsafe { http_bridges::pin_routes(std::ptr::with_exposed_provenance(env_addr)) };
        }
    }
    pin::Serving::new()
}

/// A handler and what bounds the connections it is served on. The handler's
/// environment outlives every connection: `serve` returns, and its caller
/// gives the environment up, only after the last one.
pub(crate) struct Site {
    /// The live environment `fn_addr` takes.
    env_addr: usize,
    /// The entry address of the compiled handler method.
    fn_addr: usize,
    limits: ServerLimits,
    /// The configured server's shutdown state, `None` for the one-line
    /// `http::serve` forms.
    gate: Option<RequestGate>,
}

impl Site {
    /// The site of a one-line `http::serve` call.
    fn unlimited(env_addr: usize, fn_addr: usize) -> Self {
        Self {
            env_addr,
            fn_addr,
            limits: ServerLimits::default(),
            gate: None,
        }
    }

    /// The site of a configured `http::Server`.
    pub(crate) fn configured(
        env_addr: usize,
        fn_addr: usize,
        limits: ServerLimits,
        gate: RequestGate,
    ) -> Self {
        Self {
            env_addr,
            fn_addr,
            limits,
            gate: Some(gate),
        }
    }
}

/// The TLS configuration for the next handshake, read for each connection so
/// a reload reaches it.
pub(crate) type TlsSource = Box<dyn Fn() -> Arc<rustls::ServerConfig> + Send + Sync>;

/// Serves `site` on `listener` until it shuts down, over TLS when `tls` names
/// a configuration. Answers `false` when the listener failed.
pub(crate) fn serve_listener(
    listener: TcpListener,
    site: Arc<Site>,
    tls: Option<TlsSource>,
) -> bool {
    let shutdown = site.gate.as_ref().map(|gate| Arc::clone(&gate.shutdown));
    let max_connections = site.limits.max_connections;
    let serve: Arc<super::http_accept::Serve> = match tls {
        Some(config) => Arc::new(move |accepted, kit| {
            serve_tls_connection(accepted, Arc::clone(&site), config(), kit)
        }),
        None => {
            Arc::new(move |accepted, kit| serve_plain_connection(accepted, Arc::clone(&site), kit))
        }
    };
    super::http_accept::accept_until_shutdown(
        listener,
        super::http_accept::Admission {
            home: ConnHome::Goroutine,
            shutdown,
            max_connections,
            serve,
        },
    )
}

/// Wraps an accepted connection in the transport its goroutine reads from,
/// counted among the open connections of `site`'s server.
fn transport_for(stream: TcpStream, site: &Site) -> Option<GoroutineTcpConn> {
    let mut conn = GoroutineTcpConn::nonblocking(stream, site.limits.write_timeout_ms).ok()?;
    if let Some(gate) = &site.gate {
        conn.join(&gate.conns);
    }
    Some(conn)
}

fn serve_plain_connection(accepted: Accepted, site: Arc<Site>, kit: &mut ServerKit) -> Served {
    let Some(conn) = transport_for(accepted.stream, &site) else {
        return Served::Ended;
    };
    HttpConnection::start(conn, accepted.peer, site, kit)
}

/// The handshake runs on the accepted stream, then the connection is served
/// as a plain one is.
fn serve_tls_connection(
    accepted: Accepted,
    site: Arc<Site>,
    config: Arc<rustls::ServerConfig>,
    kit: &mut ServerKit,
) -> Served {
    let Ok(session) = rustls::ServerConnection::new(config) else {
        return Served::Ended;
    };
    let Some(mut transport) = transport_for(accepted.stream, &site) else {
        return Served::Ended;
    };
    // The TLS handshake has the same time limit as a request head.
    transport.set_read_deadline(ReadPhase::Header.deadline(&site.limits));
    let Some(tls) = TlsServerConn::accept(session, transport) else {
        return Served::Ended;
    };
    HttpConnection::start(tls, accepted.peer, site, kit)
}

/// A connection answering one server's requests, from its first to its last.
struct HttpConnection<C> {
    // Dropped before `conn`, whose socket it watches.
    watch: PeerWatchGuard,
    conn: C,
    /// The client's address, as the handler reads it.
    peer: String,
    site: Arc<Site>,
    /// The time limit of the request being read.
    clock: ReadClock,
    /// Whether it has answered a request, which makes its next wait idle time.
    answered_one: bool,
    /// Whether its last request was one only [`Connection::serve`] reads, as
    /// the next one then likely is.
    outgrown: bool,
}

impl<C> HttpConnection<C>
where
    C: HttpIo + crate::ws_upgrade::Stream + 'static,
{
    /// Answers the first requests on `conn`.
    fn start(conn: C, peer: SocketAddr, site: Arc<Site>, kit: &mut ServerKit) -> Served {
        Box::new(Self {
            watch: PeerWatch::begin(conn.peer_socket()),
            conn,
            peer: peer.to_string(),
            site,
            clock: ReadClock::default(),
            answered_one: false,
            outgrown: false,
        })
        .serve(kit)
    }

    /// Answers the requests that have arrived, after `resumed`, one that
    /// [`Connection::conclude`] left unfinished.
    fn serve_from(
        mut self: Box<Self>,
        resumed: Option<(Persistence, Resumed)>,
        kit: &mut ServerKit,
    ) -> Served {
        let next = {
            let this = &mut *self;
            let site = &*this.site;
            let gate = site
                .gate
                .as_ref()
                .map(|gate| ConnGate::new(gate, this.conn.tracked()));
            let mut progress = Progress {
                clock: &mut this.clock,
                answered_one: &mut this.answered_one,
                outgrown: &mut this.outgrown,
                resumed,
            };
            // SAFETY: `site` holds a live handler environment and its compiled
            // method, by its own contract.
            unsafe {
                handle_http_conn_limited(
                    &mut this.conn,
                    &ConnServing {
                        env_addr: site.env_addr,
                        fn_addr: site.fn_addr,
                        peer: &this.peer,
                        limits: &site.limits,
                        gate: gate.as_ref(),
                        watch: &this.watch.0,
                    },
                    &mut progress,
                    kit.scratch(),
                )
            }
        };
        match next {
            None => Served::Ended,
            Some(ConnNext::Rest) => Served::Rest(self),
            Some(ConnNext::Move(to)) => Served::Move { to, conn: self },
            Some(ConnNext::Takeover(takeover)) => Served::Upgraded(Box::new(move || {
                cold_path();
                let Self {
                    watch, mut conn, ..
                } = *self;
                drop(watch);
                conn.set_read_deadline(None);
                takeover.run(conn);
            })),
        }
    }
}

impl<C> Connection for HttpConnection<C>
where
    C: HttpIo + crate::ws_upgrade::Stream + 'static,
{
    fn serve(self: Box<Self>, kit: &mut ServerKit) -> Served {
        self.serve_from(None, kit)
    }

    fn begin(&mut self, kit: &mut ServerKit, bench: &mut Bench) -> Begun {
        let site = &*self.site;
        if !C::HAS_NOW || self.outgrown || site.fn_addr == 0 {
            return Begun::Serve;
        }
        if site.gate.as_ref().is_some_and(RequestGate::closing) {
            cold_path();
            return Begun::Ended;
        }
        let limits = &site.limits;
        if limits.on_panic != 0 {
            cold_path();
            super::panic::keep_fault_traces();
        }
        let phase = if self.answered_one {
            ReadPhase::Idle
        } else {
            ReadPhase::Header
        };
        self.clock.enter(&mut self.conn, phase, limits);
        let read = match self.conn.read_now(bench.reads()) {
            Ok(None) => return Begun::Rest,
            Ok(Some(n)) if n > 0 => n,
            Ok(Some(_)) | Err(_) => return Begun::Ended,
        };
        let read = &bench.reads()[..read];
        let scratch = kit.scratch();
        scratch.renew_request(&self.watch.0, &self.peer);
        let whole = match parse_head(read, &mut scratch.request) {
            HeadParse::Ready(head, header_end) => head
                .whole_request(header_end, read.len(), limits)
                .then_some((head, header_end)),
            HeadParse::Incomplete | HeadParse::Refused => None,
        };
        let Some((head, header_end)) = whole else {
            cold_path();
            scratch.accum.for_read().extend_from_slice(read);
            return Begun::Serve;
        };
        self.clock = ReadClock::default();
        self.answered_one = true;
        if !self.conn.tracked().is_none_or(TrackedConn::begin_request) {
            cold_path();
            return Begun::Ended;
        }
        scratch.open_request(limits);
        scratch.request.body.extend_from_slice(&read[header_end..]);
        Begun::Request(HandlerCall {
            fn_addr: site.fn_addr,
            env_addr: site.env_addr,
            request: scratch.request.as_ptr(),
            persistence: head.connection,
            watch: shared_memory(&self.watch.0).start,
            poll_entry: self.conn.poll_entry().start,
        })
    }

    fn conclude(
        &mut self,
        call: &HandlerCall,
        result: i128,
        kit: &mut ServerKit,
        bench: &mut Bench,
    ) -> Concluded {
        let scratch = kit.scratch();
        // SAFETY: the compiled handler answered `result`, a
        // `Result<http::Response, _>` carrier.
        let plain = unsafe { answers_plainly(result) };
        if !plain || scratch.upgrade.is_offered() || scratch.request_opened_context(&self.watch.0) {
            cold_path();
            return Concluded::Resume(Resumed::Handled(Ok(result)));
        }
        let mut keep_alive = !call.persistence.ends();
        bench.answer.clear();
        // SAFETY: `result` holds a live response, which nothing reads after
        // it is dropped here.
        unsafe {
            extract_response_into(
                result,
                &mut bench.answer,
                &mut keep_alive,
                call.persistence.http_1_0,
            );
            drop_handler_result(result);
        }
        end_request_context(&mut scratch.request, &self.watch.0);
        gos_rt_gc_reset();
        scratch.release_request();
        let written = self.conn.write_now(&bench.answer);
        let sent = matches!(written, Ok(n) if n == bench.answer.len());
        if let Ok(n) = written
            && !sent
        {
            cold_path();
            let responses = scratch.responses.get_or_insert_default();
            responses.push(&bench.answer[n..]);
            release_idle_buffer(&mut bench.answer);
            return Concluded::Resume(Resumed::Unsent { keep_alive });
        }
        release_idle_buffer(&mut bench.answer);
        if let Some(tracked) = self.conn.tracked() {
            tracked.end_request();
        }
        if !sent || !keep_alive {
            cold_path();
            return Concluded::Ended;
        }
        crate::sched::multi::take_idle_peer().map_or(Concluded::Next, Concluded::Move)
    }

    fn resume(self: Box<Self>, call: HandlerCall, resumed: Resumed, kit: &mut ServerKit) -> Served {
        self.serve_from(Some((call.persistence, resumed)), kit)
    }

    fn resting_place(
        &mut self,
    ) -> Option<(
        crate::netpoll::RestingPlace,
        Option<crate::platform::Instant>,
    )> {
        self.conn.resting_place()
    }
}

pub(super) struct HttpWakeAddrGuard(SocketAddr);

impl Drop for HttpWakeAddrGuard {
    fn drop(&mut self) {
        http_wake_addrs().lock().retain(|addr| *addr != self.0);
    }
}

pub(super) fn register_http_shutdown_wake_addr(addr: SocketAddr) -> HttpWakeAddrGuard {
    http_wake_addrs().lock().push(addr);
    HttpWakeAddrGuard(addr)
}

fn http_wake_addrs() -> &'static parking_lot::Mutex<Vec<SocketAddr>> {
    static ADDRS: OnceLock<parking_lot::Mutex<Vec<SocketAddr>>> = OnceLock::new();
    ADDRS.get_or_init(|| parking_lot::Mutex::new(Vec::new()))
}

/// Breaks every live accept loop out of its blocking `accept()` by
/// connecting to the address it is bound to.
///
/// An acceptor parked in `accept()` reaches its shutdown check only when a
/// connection arrives, so the flag alone leaves it parked until one does.
/// The self-connect is the arrival, and the loop's own check closes the
/// connection and leaves. This is what the interp tier's acceptor does, so
/// a shutdown ends the same way on every tier.
pub(crate) fn wake_http_acceptors() {
    let addrs = http_wake_addrs().lock().clone();
    for addr in addrs {
        let _ = TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(200));
    }
}

pub(super) fn install_http_shutdown_signal_handler() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        // The shared signal relay runs the shutdown, so a server needs no
        // thread of its own for it. SIGINT and SIGTERM; a Windows console
        // event is mapped onto them.
        for sig in [2, 15] {
            let _ = crate::c_abi::signal::on_signal_internal(sig, request_http_shutdown);
        }
    });
}

/// Begins a graceful shutdown on SIGINT or SIGTERM: stops accepting and
/// wakes every acceptor to see it.
fn request_http_shutdown() {
    crate::sched_global::request_shutdown();
    wake_http_acceptors();
}

/// TLS-terminating HTTP/1.1 server:
/// `serve_tls(addr, cert_pem, key_pem, handler)`. Mirror of
/// [`gos_rt_http_serve`] that builds a rustls server config from the
/// PEM-encoded certificate chain and private key, then drives each
/// accepted connection through the same request/response core after TLS
/// termination - so HTTPS handlers behave identically to plaintext ones.
/// Returns the Gossamer `Result<(), http::Error>`: `Err` on bind or
/// TLS-config failure, `Ok(())` on graceful shutdown.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_http_serve_tls(
    addr: *const c_char,
    cert_pem: *const c_char,
    key_pem: *const c_char,
    handler_env: *mut u8,
    handler_fn: i64,
) -> i128 {
    {
        let addr_s = if addr.is_null() {
            "0.0.0.0:8443".to_string()
        } else {
            // SAFETY: `addr` is this shim's argument, live for the call (C-ABI contract) or null,
            // which `gos_str_arg_string` accepts.
            unsafe { crate::c_abi::gos_str_arg_string(addr) }
        };
        let cert = if cert_pem.is_null() {
            String::new()
        } else {
            // SAFETY: `cert_pem` is this shim's argument, live for the call (C-ABI contract) or
            // null, which `gos_str_arg_string` accepts.
            unsafe { crate::c_abi::gos_str_arg_string(cert_pem) }
        };
        let key = if key_pem.is_null() {
            String::new()
        } else {
            // SAFETY: `key_pem` is this shim's argument, live for the call (C-ABI contract) or
            // null, which `gos_str_arg_string` accepts.
            unsafe { crate::c_abi::gos_str_arg_string(key_pem) }
        };
        let server_config = match build_server_config_from_pem(cert.as_bytes(), key.as_bytes()) {
            Ok(c) => c,
            Err(e) => return http_serve_err_result(&format!("http::serve_tls: {e}")),
        };
        let listener = match crate::listen::bind_tcp(&addr_s) {
            Ok(l) => l,
            Err(e) => return http_serve_err_result(&format!("http::serve_tls: {e}")),
        };
        let env_addr = handler_env as usize;
        let fn_addr = handler_fn as usize;
        // SAFETY: the caller passes the live environment its handler takes (C-ABI contract).
        let _serving = unsafe { begin_serving(env_addr, fn_addr, false) };
        serve_listener(
            listener,
            Arc::new(Site::unlimited(env_addr, fn_addr)),
            Some(Box::new(move || Arc::clone(&server_config))),
        );
    }
    super::result::pack_result(0, 0)
}

/// `http::serve_tls_config(addr, config, handler)`, after the front end has
/// read the configuration's registry id: serves TLS with the live
/// configuration `config_id` names, read again for each accepted connection
/// so a reload or a new SNI certificate reaches the next handshake.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_http_serve_tls_live(
    addr: *const c_char,
    config_id: i64,
    handler_env: *mut u8,
    handler_fn: i64,
) -> i128 {
    let addr_s = if addr.is_null() {
        "0.0.0.0:8443".to_string()
    } else {
        // SAFETY: `addr` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `gos_str_arg_string` accepts.
        unsafe { crate::c_abi::gos_str_arg_string(addr) }
    };
    let Some(live) = crate::tls_server::live(config_id) else {
        return http_serve_err_result("http::serve_tls_config: the configuration was released");
    };
    let listener = match crate::listen::bind_tcp(&addr_s) {
        Ok(l) => l,
        Err(e) => return http_serve_err_result(&format!("http::serve_tls_config: {e}")),
    };
    let env_addr = handler_env as usize;
    let fn_addr = handler_fn as usize;
    // SAFETY: the caller passes the live environment its handler takes (C-ABI contract).
    let _serving = unsafe { begin_serving(env_addr, fn_addr, false) };
    serve_listener(
        listener,
        Arc::new(Site::unlimited(env_addr, fn_addr)),
        Some(Box::new(move || live.current())),
    );
    super::result::pack_result(0, 0)
}

/// Reads a String argument as owned text, or the empty string for null.
///
/// # Safety
///
/// `ptr` is null or a live string body for the call.
unsafe fn tls_text(ptr: *const c_char) -> String {
    if ptr.is_null() {
        String::new()
    } else {
        // SAFETY: the caller's contract.
        unsafe { crate::c_abi::gos_str_arg_string(ptr) }
    }
}

fn tls_unit_result(result: Result<(), String>) -> i128 {
    match result {
        Ok(()) => super::result::pack_result(0, 0),
        Err(e) => http_serve_err_result(&format!("tls::ServerConfig: {e}")),
    }
}

/// `__gos_tls_server_config_new_raw(cert_pem, key_pem, has_ca, ca_pem,
/// ca_optional) -> Result<i64, Error>`: a live configuration's registry id.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_tls_server_config_new_raw(
    cert_pem: *const c_char,
    key_pem: *const c_char,
    has_ca: i64,
    ca_pem: *const c_char,
    ca_optional: i64,
) -> i128 {
    ffi_entry!({
        // SAFETY: the String arguments are this shim's (C-ABI contract).
        let (cert, key, ca) = unsafe { (tls_text(cert_pem), tls_text(key_pem), tls_text(ca_pem)) };
        let ca = (has_ca != 0).then_some(ca.as_str());
        match crate::tls_server::create(&cert, &key, ca, ca_optional != 0) {
            Ok(id) => super::result::pack_result(0, id),
            Err(e) => http_serve_err_result(&format!("tls::ServerConfig::new: {e}")),
        }
    })
}

/// `__gos_tls_server_config_add_sni_raw(id, host, cert_pem, key_pem)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_tls_server_config_add_sni_raw(
    id: i64,
    host: *const c_char,
    cert_pem: *const c_char,
    key_pem: *const c_char,
) -> i128 {
    ffi_entry!({
        // SAFETY: the String arguments are this shim's (C-ABI contract).
        let (host, cert, key) = unsafe { (tls_text(host), tls_text(cert_pem), tls_text(key_pem)) };
        tls_unit_result(crate::tls_server::add_sni(id, &host, &cert, &key))
    })
}

/// `__gos_tls_server_config_reload_raw(id, cert_pem, key_pem)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_tls_server_config_reload_raw(
    id: i64,
    cert_pem: *const c_char,
    key_pem: *const c_char,
) -> i128 {
    ffi_entry!({
        // SAFETY: the String arguments are this shim's (C-ABI contract).
        let (cert, key) = unsafe { (tls_text(cert_pem), tls_text(key_pem)) };
        tls_unit_result(crate::tls_server::reload(id, &cert, &key))
    })
}

/// `__gos_tls_server_config_release_raw(id) -> Result<(), Error>`: gives back
/// the registry's hold on a configuration as its last reference goes.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_tls_server_config_release_raw(id: i64) -> i128 {
    ffi_entry!({
        crate::tls_server::release(id);
        super::result::pack_result(0, 0)
    })
}

/// rustls-terminated server connection. The accepted socket has the same
/// read/write deadlines as plaintext HTTP.
struct TlsServerConn {
    inner: rustls::StreamOwned<rustls::ServerConnection, GoroutineTcpConn>,
}

impl TlsServerConn {
    /// Completes the handshake over `transport`, or returns `None` if the peer does
    /// not.
    /// The handshake uses far more stack than serving requests, so the extra stack
    /// pages are returned to the system afterwards.
    fn accept(
        mut session: rustls::ServerConnection,
        mut transport: GoroutineTcpConn,
    ) -> Option<Self> {
        while session.is_handshaking() {
            session.complete_io(&mut transport).ok()?;
        }
        gossamer_coro::release_unused_stack();
        Some(Self {
            inner: rustls::StreamOwned::new(session, transport),
        })
    }
}

impl HttpIo for TlsServerConn {
    fn read_into(&mut self, into: &mut Vec<u8>) -> std::io::Result<usize> {
        let plain = std::io::BufRead::fill_buf(&mut self.inner)?;
        let n = plain.len();
        into.extend_from_slice(plain);
        std::io::BufRead::consume(&mut self.inner, n);
        Ok(n)
    }
    fn read_if_ready(&mut self, into: &mut Vec<u8>) -> std::io::Result<Option<usize>> {
        self.inner.sock.waits_to_read = false;
        let read = self.read_into(into);
        self.inner.sock.waits_to_read = true;
        some_if_ready(read)
    }
    fn resting_place(
        &mut self,
    ) -> Option<(
        crate::netpoll::RestingPlace,
        Option<crate::platform::Instant>,
    )> {
        self.inner.sock.resting_place()
    }
    fn set_read_deadline(&mut self, at: Option<crate::platform::Instant>) {
        self.inner.sock.read_deadline = at;
    }
    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        std::io::Write::write_all(&mut self.inner, buf)?;
        std::io::Write::flush(&mut self.inner)
    }
    fn tracked(&self) -> Option<&TrackedConn> {
        self.inner.sock.tracked.as_ref()
    }
}

impl std::io::Read for TlsServerConn {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        std::io::Read::read(&mut self.inner, buf)
    }
}

impl std::io::Write for TlsServerConn {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = std::io::Write::write(&mut self.inner, buf)?;
        std::io::Write::flush(&mut self.inner)?;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        std::io::Write::flush(&mut self.inner)
    }
}

/// Builds a rustls `ServerConfig` from a PEM certificate chain and
/// private key. No client-certificate verification.
fn build_server_config_from_pem(
    cert_pem: &[u8],
    key_pem: &[u8],
) -> Result<std::sync::Arc<rustls::ServerConfig>, String> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    crate::tls_provider::install_default();
    let certs = CertificateDer::pem_slice_iter(cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("parse certificate PEM: {e}"))?;
    if certs.is_empty() {
        return Err("no certificates in PEM".to_string());
    }
    let key = PrivateKeyDer::pem_slice_iter(key_pem)
        .next()
        .ok_or_else(|| "no private key in PEM".to_string())?
        .map_err(|e| format!("parse key PEM: {e}"))?;
    let config = crate::tls_provider::server_builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("build server config: {e}"))?;
    Ok(std::sync::Arc::new(config))
}

type HandlerFn = unsafe extern "C-unwind" fn(env: *mut u8, req: *mut GosHttpRequest) -> i128;

/// What a handler answered, or the panic that ended it.
type Handled = std::thread::Result<i128>;

/// A request read and ready for its handler, and what its answer needs.
#[derive(Clone, Copy)]
pub(crate) struct HandlerCall {
    /// The entry address of the compiled handler.
    fn_addr: usize,
    /// The live environment it takes.
    env_addr: usize,
    /// The serving goroutine's own request.
    request: *mut GosHttpRequest,
    persistence: Persistence,
    /// The addresses of the connection's [`PeerWatch`] and poll entry, the
    /// latter 0 when it has none.
    watch: usize,
    poll_entry: usize,
}

impl HandlerCall {
    /// Runs the handler. A panicking one is a server fault, not the
    /// program's, so it ends here.
    ///
    /// # Safety
    ///
    /// The connection this came from is still open and holds its server's
    /// handler environment, and the kit it was read into is untouched.
    pub(crate) unsafe fn run(&self) -> Handled {
        // SAFETY: `fn_addr` came from `gos_fn_addr("T::serve")` at the
        // program's `http::serve(addr, app)` call. The address is recovered
        // through the exposed-provenance API the rest of the C-ABI uses.
        let handler: HandlerFn = unsafe {
            std::mem::transmute::<*const (), HandlerFn>(std::ptr::with_exposed_provenance(
                self.fn_addr,
            ))
        };
        // SAFETY: the environment and the request are live, by this function's
        // contract.
        let handled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            handler(self.env_addr as *mut u8, self.request)
        }));
        // SAFETY: the kit still holds its share of the request.
        unsafe { crate::c_abi::http_client::settle_request(self.request) };
        handled
    }

    /// Asks for the memory the answer goes on to use, `conn`'s included, so it
    /// arrives together. A handler that waited comes back to a connection that
    /// thousands of others have pushed out of the cache.
    pub(crate) fn fetch_ahead(&self, conn: std::ops::Range<usize>) {
        for (start, bytes) in [
            (conn.start, conn.len()),
            (self.request.addr(), size_of::<GosHttpRequest>()),
            (self.watch, size_of::<PeerWatch>()),
            (self.poll_entry, crate::netpoll::POLL_ENTRY_BYTES),
        ] {
            if start != 0 {
                crate::platform::prefetch(start..start + bytes);
            }
        }
    }
}

/// What is left to do for a request whose answer may wait.
pub(crate) enum Resumed {
    /// The handler is done and nothing of its answer is written.
    Handled(Handled),
    /// The answer is with the kit's responses, and the socket took no more.
    Unsent { keep_alive: bool },
}

/// How much one read takes from a socket at most.
const BENCH_READ_BYTES: usize = 64 * 1024;

/// The buffers a worker reads requests into and writes answers from. One pair
/// serves all its connections, since neither is needed while a handler runs.
#[derive(Default)]
pub(crate) struct Bench {
    reads: Vec<u8>,
    answer: Vec<u8>,
}

impl Bench {
    /// The buffer a read goes into.
    fn reads(&mut self) -> &mut [u8] {
        if self.reads.is_empty() {
            self.reads = vec![0; BENCH_READ_BYTES];
        }
        &mut self.reads
    }
}

/// A server's `on_panic` hook: the request, the panic's message and its
/// call stack, returning the response sent in place of the fixed 500.
type PanicHookFn = unsafe extern "C-unwind" fn(
    env: *mut u8,
    req: *mut GosHttpRequest,
    message: *mut c_char,
    backtrace: *mut c_char,
) -> *mut GosHttpResponse;

/// HTTP/2 cleartext server. Mirror of [`gos_rt_http_serve`] for
/// HTTP/2 - the MIR lowerer emits this call when the compiled
/// program invokes `http2::bind_and_run_h2c(addr, app, config)`.
/// The h2 server implementation lives in
/// [`crate::http2_server`]; this thunk just adapts the C-ABI
/// signature into the Rust API.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http2_bind_and_run_h2c(
    addr: *const c_char,
    handler_env: *mut u8,
    handler_fn: i64,
) -> i128 {
    let addr_s = if addr.is_null() {
        "0.0.0.0:8080".to_string()
    } else {
        // SAFETY: `addr` is a String argument from compiled code, null or a live string body for the whole call.
        unsafe { crate::c_abi::gos_str_arg_string(addr) }
    };
    let env_addr = handler_env as usize;
    let fn_addr = handler_fn as usize;
    // SAFETY: the caller passes the live environment its handler takes (C-ABI contract).
    let _serving = unsafe { begin_serving(env_addr, fn_addr, false) };
    match crate::http2_server::serve_h2c_with_handler(&addr_s, env_addr, fn_addr) {
        Ok(()) => super::result::pack_result(0, 0),
        Err(e) => http_serve_err_result(&format!("http::serve_h2c: {e}")),
    }
}

/// Byte transport for one HTTP connection. Plaintext sockets and TLS streams
/// share this request/response core.
trait HttpIo {
    /// Reads once and appends to `into`, waiting if nothing has arrived. `Ok(0)`
    /// means the peer closed the stream. No buffer is held while waiting.
    fn read_into(&mut self, into: &mut Vec<u8>) -> std::io::Result<usize>;
    /// Like [`HttpIo::read_into`], but answers `None` rather than wait where
    /// the connection can wait in its [`HttpIo::resting_place`].
    fn read_if_ready(&mut self, into: &mut Vec<u8>) -> std::io::Result<Option<usize>> {
        self.read_into(into).map(Some)
    }
    /// Where the connection waits for its next request with no goroutine, and
    /// until when.
    fn resting_place(
        &mut self,
    ) -> Option<(
        crate::netpoll::RestingPlace,
        Option<crate::platform::Instant>,
    )> {
        None
    }
    /// Sets the deadline for later waits in [`HttpIo::read_into`], or removes it.
    fn set_read_deadline(&mut self, _at: Option<crate::platform::Instant>) {}
    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()>;
    /// Whether [`HttpIo::read_now`] and [`HttpIo::write_now`] work here.
    const HAS_NOW: bool = false;
    /// Reads once into `into` without waiting, `None` when nothing has
    /// arrived.
    fn read_now(&mut self, _into: &mut [u8]) -> std::io::Result<Option<usize>> {
        Ok(None)
    }
    /// Writes what the transport takes of `buf` without waiting, and answers
    /// how much that was.
    fn write_now(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
        Ok(0)
    }
    /// The socket behind this transport, for a peer-liveness peek. `None`
    /// where there is no descriptor to peek - a TLS session's plaintext is
    /// not the wire, and an in-memory transport has no peer at all.
    #[cfg(any(unix, windows))]
    fn peer_socket(&self) -> Option<RawPeerSocket> {
        None
    }
    /// The connection's entry among its server's open ones.
    fn tracked(&self) -> Option<&TrackedConn> {
        None
    }
    /// The memory of the connection's entry with its poller, empty when it has
    /// none.
    fn poll_entry(&self) -> std::ops::Range<usize> {
        0..0
    }
}

/// The memory `shared` and its counts take.
pub(crate) fn shared_memory<T>(shared: &Arc<T>) -> std::ops::Range<usize> {
    let value = Arc::as_ptr(shared).addr();
    let counts = std::mem::align_of::<T>().max(2 * size_of::<usize>());
    value - counts..value + size_of::<T>()
}

/// `None` for a read that found nothing and did not wait.
fn some_if_ready(read: std::io::Result<usize>) -> std::io::Result<Option<usize>> {
    match read {
        Ok(n) => Ok(Some(n)),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(e) => Err(e),
    }
}

/// The raw socket behind `socket`, as a peer probe reads it.
#[cfg(any(unix, windows))]
fn raw_peer_socket(
    #[cfg(unix)] socket: &impl std::os::fd::AsRawFd,
    #[cfg(windows)] socket: &impl std::os::windows::io::AsRawSocket,
) -> RawPeerSocket {
    #[cfg(unix)]
    {
        socket.as_raw_fd()
    }
    #[cfg(windows)]
    {
        socket.as_raw_socket()
    }
}

/// Accepted-connection transport for a connection served on a goroutine. The
/// socket is non-blocking and registered with the netpoller once; a transfer
/// that would block parks the goroutine until the socket is ready or the
/// transfer's deadline passes, so a waiting connection holds no thread.
pub(crate) struct GoroutineTcpConn {
    stream: mio::net::TcpStream,
    registration: Option<crate::netpoll::Registration>,
    /// The last read came back short, so the socket's receive queue was empty
    /// then. Where a new arrival raises a readiness edge of its own, the next
    /// read waits for one rather than spending a system call to be told there
    /// is nothing yet. Windows re-arms a source only once a read has reported
    /// `WouldBlock`, so the read happens there.
    #[cfg(not(windows))]
    drained: bool,
    /// Whether a read that finds nothing waits, rather than answer
    /// `WouldBlock`.
    waits_to_read: bool,
    read_deadline: Option<crate::platform::Instant>,
    write_timeout: Option<std::time::Duration>,
    /// This connection's entry in its server's list of open connections.
    tracked: Option<TrackedConn>,
}

impl GoroutineTcpConn {
    /// Wraps `stream`, which is in non-blocking mode. `write_ms` limits each write
    /// (zero for no limit). Reads have no limit until a deadline is set.
    fn nonblocking(stream: TcpStream, write_ms: u64) -> std::io::Result<Self> {
        let mut stream = mio::net::TcpStream::from_std(stream);
        let registration = crate::netpoll::Registration::new(&mut stream)?;
        Ok(Self {
            stream,
            registration: Some(registration),
            #[cfg(not(windows))]
            drained: false,
            waits_to_read: true,
            read_deadline: None,
            write_timeout: (write_ms != 0).then(|| std::time::Duration::from_millis(write_ms)),
            tracked: None,
        })
    }

    /// Counts this connection among `conns` until it ends.
    fn join(&mut self, conns: &std::sync::Arc<OpenConns>) {
        #[cfg(any(unix, windows))]
        {
            // SAFETY: the entry is dropped in this connection's `drop`, before
            // the socket closes.
            self.tracked = Some(unsafe { conns.track_borrowed(raw_peer_socket(&self.stream)) });
        }
        #[cfg(not(any(unix, windows)))]
        let _ = conns;
    }

    /// Waits for `direction`, answering `TimedOut` once `deadline` passed.
    fn wait(
        &mut self,
        direction: crate::netpoll::Direction,
        deadline: Option<crate::platform::Instant>,
    ) -> std::io::Result<()> {
        let Some(registration) = self.registration.as_mut() else {
            return Err(std::io::Error::from(std::io::ErrorKind::NotConnected));
        };
        registration.follow(&mut self.stream)?;
        if registration.wait(direction, deadline) {
            Ok(())
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "HTTP connection timed out",
            ))
        }
    }
}

impl Drop for GoroutineTcpConn {
    fn drop(&mut self) {
        // Must be removed before the socket closes.
        self.tracked = None;
        if let Some(registration) = self.registration.take() {
            registration.deregister(&mut self.stream);
        }
    }
}

/// The result of one socket read: the byte count, and whether the receive queue
/// is now empty.
struct ReadOutcome {
    bytes: usize,
    // Not used on Windows, which always tries a read before waiting.
    #[cfg(not(windows))]
    drained: bool,
}

/// The most one read takes from a socket.
const READ_SCRATCH_BYTES: usize = 64 * 1024;

/// Reads `stream` once without waiting and appends the bytes to `into`. All
/// connections on a thread share one read buffer.
// Must not be inlined: a goroutine can resume on another thread, where the
// thread-local is a different one.
#[inline(never)]
fn read_through_scratch(
    stream: &mut mio::net::TcpStream,
    into: &mut Vec<u8>,
) -> std::io::Result<ReadOutcome> {
    thread_local! {
        static SCRATCH: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    SCRATCH.with_borrow_mut(|buf| {
        buf.resize(READ_SCRATCH_BYTES, 0);
        let bytes = std::io::Read::read(stream, buf)?;
        into.extend_from_slice(&buf[..bytes]);
        Ok(ReadOutcome {
            bytes,
            #[cfg(not(windows))]
            drained: bytes < buf.len(),
        })
    })
}

impl GoroutineTcpConn {
    /// Calls `read` until it gets data, parking the goroutine while there is none.
    /// `read` itself must not block.
    fn read_when_ready(
        &mut self,
        mut read: impl FnMut(&mut mio::net::TcpStream) -> std::io::Result<ReadOutcome>,
    ) -> std::io::Result<usize> {
        #[cfg(not(windows))]
        let mut wait_first = std::mem::take(&mut self.drained);
        #[cfg(windows)]
        let mut wait_first = false;
        loop {
            if wait_first {
                if !self.waits_to_read {
                    return Err(std::io::ErrorKind::WouldBlock.into());
                }
                self.wait(crate::netpoll::Direction::Read, self.read_deadline)?;
            }
            match read(&mut self.stream) {
                Ok(outcome) => {
                    #[cfg(not(windows))]
                    {
                        self.drained = outcome.bytes > 0 && outcome.drained;
                    }
                    return Ok(outcome.bytes);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => wait_first = true,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => wait_first = false,
                Err(e) => return Err(e),
            }
        }
    }
}

impl std::io::Read for GoroutineTcpConn {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.read_when_ready(|stream| {
            let bytes = std::io::Read::read(stream, buf)?;
            Ok(ReadOutcome {
                bytes,
                #[cfg(not(windows))]
                drained: bytes < buf.len(),
            })
        })
    }
}

impl std::io::Write for GoroutineTcpConn {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut deadline = None;
        loop {
            match std::io::Write::write(&mut self.stream, buf) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    let at = *deadline.get_or_insert_with(|| {
                        self.write_timeout.map(crate::platform::coarse_deadline)
                    });
                    self.wait(crate::netpoll::Direction::Write, at)?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl HttpIo for GoroutineTcpConn {
    fn read_into(&mut self, into: &mut Vec<u8>) -> std::io::Result<usize> {
        self.read_when_ready(|stream| read_through_scratch(stream, into))
    }
    fn read_if_ready(&mut self, into: &mut Vec<u8>) -> std::io::Result<Option<usize>> {
        self.waits_to_read = false;
        let read = self.read_into(into);
        self.waits_to_read = true;
        some_if_ready(read)
    }
    fn resting_place(
        &mut self,
    ) -> Option<(
        crate::netpoll::RestingPlace,
        Option<crate::platform::Instant>,
    )> {
        let registration = self.registration.as_mut()?;
        registration.follow(&mut self.stream).ok()?;
        Some((registration.resting_place(), self.read_deadline))
    }
    fn set_read_deadline(&mut self, at: Option<crate::platform::Instant>) {
        self.read_deadline = at;
    }
    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        std::io::Write::write_all(self, buf)
    }
    const HAS_NOW: bool = true;
    fn read_now(&mut self, into: &mut [u8]) -> std::io::Result<Option<usize>> {
        self.waits_to_read = false;
        let read = std::io::Read::read(self, into);
        self.waits_to_read = true;
        some_if_ready(read)
    }
    fn write_now(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        loop {
            match std::io::Write::write(&mut self.stream, buf) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(0),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                written => return written,
            }
        }
    }
    #[cfg(any(unix, windows))]
    fn peer_socket(&self) -> Option<RawPeerSocket> {
        Some(raw_peer_socket(&self.stream))
    }
    fn poll_entry(&self) -> std::ops::Range<usize> {
        self.registration
            .as_ref()
            .map_or(0..0, crate::netpoll::Registration::entry_memory)
    }
    fn tracked(&self) -> Option<&TrackedConn> {
        self.tracked.as_ref()
    }
}

#[cfg(test)]
impl HttpIo for HttpConn {
    fn read_into(&mut self, into: &mut Vec<u8>) -> std::io::Result<usize> {
        let mut buf = [0u8; 8192];
        let n = HttpConn::read(self, &mut buf)?;
        into.extend_from_slice(&buf[..n]);
        Ok(n)
    }
    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        HttpConn::write_all(self, buf)
    }
}

/// The responses a connection finished and has not written, with the request
/// gate's count of them: a shutdown waits for both.
#[derive(Default)]
struct Output<'a> {
    responses: super::http_responses::Responses,
    in_flight: Option<InFlightRequest<'a>>,
}

impl<'a> Output<'a> {
    /// Counts the next request in flight. Answers `false` when a shutdown
    /// closed the connection or began while finished responses were held.
    fn begin_request(&mut self, gate: Option<&'a ConnGate<'_>>) -> bool {
        let Some(gate) = gate else {
            return true;
        };
        if self.in_flight.is_some() {
            return !gate.closing();
        }
        self.in_flight = gate.enter();
        self.in_flight.is_some()
    }

    /// Writes everything held.
    fn flush<C: HttpIo>(&mut self, conn: &mut C) -> std::io::Result<()> {
        self.responses.write_with(|bytes| conn.write_all(bytes))
    }

    /// Ends a request with `response`: written now, unless `more` requests
    /// have already arrived and their responses can go out with it.
    fn finish<C: HttpIo>(
        &mut self,
        conn: &mut C,
        response: &[u8],
        more: bool,
    ) -> std::io::Result<()> {
        if !more && self.responses.is_empty() {
            conn.write_all(response)?;
        } else {
            cold_path();
            self.responses.push(response);
            if more && !self.responses.is_full() {
                return Ok(());
            }
            self.flush(conn)?;
        }
        self.in_flight = None;
        Ok(())
    }
}

/// The largest buffer a serving goroutine keeps for its next request. Anything
/// bigger is freed, so one large request does not raise its memory for good.
const IDLE_BUFFER_BYTES: usize = 64 * 1024;

/// Frees `buf` if it is larger than a serving goroutine may keep. Its contents
/// are no longer needed.
pub(super) fn release_idle_buffer(buf: &mut Vec<u8>) {
    if buf.capacity() > IDLE_BUFFER_BYTES {
        cold_path();
        *buf = Vec::new();
    }
}

/// What a connection is waiting to read. Each phase has its own time limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadPhase {
    /// The first byte of the next request on a connection kept alive.
    Idle,
    /// The rest of a request head, the first on a connection included.
    Header,
    /// The rest of a request body.
    Body,
}

impl ReadPhase {
    /// The deadline for a phase starting now. It covers the whole phase, so sending
    /// one byte at a time does not extend it.
    fn deadline(self, limits: &ServerLimits) -> Option<crate::platform::Instant> {
        let ms = match self {
            Self::Idle => limits.idle_timeout_ms,
            Self::Header => limits.read_header_timeout_ms,
            Self::Body => limits.read_body_timeout_ms,
        };
        (ms != 0).then(|| crate::platform::coarse_deadline(std::time::Duration::from_millis(ms)))
    }
}

/// The current read phase. Its deadline is set once, when the phase starts.
#[derive(Debug, Default)]
struct ReadClock {
    phase: Option<ReadPhase>,
}

impl ReadClock {
    fn enter<C: HttpIo>(&mut self, conn: &mut C, phase: ReadPhase, limits: &ServerLimits) {
        if self.phase != Some(phase) {
            self.phase = Some(phase);
            conn.set_read_deadline(phase.deadline(limits));
        }
    }
}

/// The bytes a connection has read and not yet answered.
///
/// Answered requests are dropped by moving the start forward, so the requests
/// a client pipelined behind them are not copied once per request; what
/// remains moves to the front only before the next read.
#[derive(Debug, Default)]
struct ReadBuf {
    buf: Vec<u8>,
    start: usize,
}

impl ReadBuf {
    /// Drops the first `n` unread bytes.
    fn consume(&mut self, n: usize) {
        self.start += n;
        if self.start >= self.buf.len() {
            self.buf.clear();
            self.start = 0;
        }
    }

    /// The buffer a read appends to, holding only the unread bytes.
    fn for_read(&mut self) -> &mut Vec<u8> {
        if self.start > 0 {
            self.buf.drain(..self.start);
            self.start = 0;
        }
        &mut self.buf
    }

    /// Drops every byte, and a buffer too large to keep.
    fn reset(&mut self) {
        self.start = 0;
        self.buf.clear();
        release_idle_buffer(&mut self.buf);
    }

    /// The unread bytes, as a vector of their own.
    fn take_unread(&mut self) -> Vec<u8> {
        self.buf.drain(..std::mem::take(&mut self.start));
        std::mem::take(&mut self.buf)
    }
}

impl std::ops::Deref for ReadBuf {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.buf[self.start..]
    }
}

/// How one read for a request went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadMore {
    Read,
    /// Nothing has arrived and nothing is held, so the connection can rest.
    Rest,
    /// The peer closed the connection, or the socket failed.
    Ended,
}

/// Appends one read's worth of bytes to `accum`, once every finished response
/// is written.
#[inline]
fn read_more<C: HttpIo>(conn: &mut C, output: &mut Output<'_>, accum: &mut ReadBuf) -> ReadMore {
    if output.flush(conn).is_err() {
        return ReadMore::Ended;
    }
    output.in_flight = None;
    let read = if accum.is_empty() {
        conn.read_if_ready(accum.for_read())
    } else {
        conn.read_into(accum.for_read()).map(Some)
    };
    match read {
        Ok(None) => ReadMore::Rest,
        Ok(Some(n)) if n > 0 => ReadMore::Read,
        Ok(Some(_)) | Err(_) => ReadMore::Ended,
    }
}

/// # Safety
///
/// `env_addr` is a live handler environment and `fn_addr` the entry address
/// of its compiled handler method.
#[cfg(test)]
unsafe fn handle_http_conn<C: HttpIo>(conn: &mut C, env_addr: usize, fn_addr: usize) {
    let watch = PeerWatch::begin(conn.peer_socket());
    // SAFETY: this function's contract is the one the callee states.
    drop(unsafe {
        handle_http_conn_limited(
            conn,
            &ConnServing {
                env_addr,
                fn_addr,
                peer: "",
                limits: &ServerLimits::default(),
                gate: None,
                watch: &watch.0,
            },
            &mut Progress {
                clock: &mut ReadClock::default(),
                answered_one: &mut false,
                outgrown: &mut false,
                resumed: None,
            },
            &mut ConnScratch::new(),
        )
    });
}

/// A connection a request upgraded, with the bytes its client sent past the
/// request that upgraded it.
pub(crate) struct ConnTakeover {
    takeover: crate::ws_upgrade::Takeover,
    pending: Vec<u8>,
}

impl ConnTakeover {
    /// Hands `conn` to the upgrade's handler, which runs on this goroutine
    /// until the upgraded connection ends.
    pub(crate) fn run(self, conn: impl crate::ws_upgrade::Stream + 'static) {
        let transport = crate::ws_upgrade::Transport::new(self.pending, Box::new(conn));
        (self.takeover)(transport);
    }
}

/// What a connection's requests are answered with, the same for all of them.
struct ConnServing<'a> {
    /// The live handler environment `fn_addr` takes.
    env_addr: usize,
    /// The entry address of the compiled handler method.
    fn_addr: usize,
    /// The client's address, as the handler reads it.
    peer: &'a str,
    limits: &'a ServerLimits,
    gate: Option<&'a ConnGate<'a>>,
    /// The connection's watch for its client leaving.
    watch: &'a Arc<PeerWatch>,
}

/// How far a connection has come, kept from one request to the next.
struct Progress<'a> {
    /// The time limit of the request being read.
    clock: &'a mut ReadClock,
    /// Whether the connection has answered a request.
    answered_one: &'a mut bool,
    /// Whether the last request was one [`Connection::begin`] leaves to
    /// [`Connection::serve`].
    outgrown: &'a mut bool,
    /// A request already read whose answer comes first.
    resumed: Option<(Persistence, Resumed)>,
}

/// A request whose handler is done, or which needs none.
struct Answering {
    persistence: Persistence,
    /// End of the request in the read buffer.
    req_end: usize,
    /// Whether bytes past `req_end` have arrived.
    more: bool,
    /// What the handler answered, `None` for a server that has none.
    handled: Option<Handled>,
}

/// How a connection goes on once this goroutine stops answering its requests.
enum ConnNext {
    /// A request upgraded it, and the `101` that switches protocols is
    /// written: the caller hands the connection over.
    Takeover(ConnTakeover),
    /// It waits for its next request with nothing read or unwritten.
    Rest,
    /// It waits for its next request with nothing read or unwritten, and
    /// should wait on this worker, which is asleep while this one has more
    /// connections than it can serve.
    Move(usize),
}

/// Answers the requests that arrive on a connection under one server's
/// limits. Answers `None` when the connection is over. `progress` is the
/// connection's, kept while it rests, and `scratch` is the serving
/// goroutine's.
///
/// # Safety
///
/// `serving` names a live handler environment and its compiled method.
unsafe fn handle_http_conn_limited<C: HttpIo>(
    conn: &mut C,
    serving: &ConnServing<'_>,
    progress: &mut Progress<'_>,
    scratch: &mut ConnScratch,
) -> Option<ConnNext> {
    let mut output = Output {
        responses: scratch.responses.take().unwrap_or_default(),
        in_flight: None,
    };
    let next =
        // SAFETY: this function's contract is the one the callee states.
        unsafe { answer_http_requests(conn, serving, &mut output, progress, scratch) };
    // However the connection goes on, its finished responses go out first, and
    // the next connection finds none of its bytes.
    let written = output.flush(conn);
    scratch.accum.reset();
    scratch.response_buf.clear();
    release_idle_buffer(&mut scratch.response_buf);
    scratch.responses = Some(output.responses);
    scratch.release_request();
    written.ok()?;
    next
}

/// A complete request in the connection's buffer, its head parsed.
struct ReadyRequest {
    head: Head,
    /// End of the head and start of the body.
    header_end: usize,
    /// End of the request. Bytes after it belong to the next one.
    req_end: usize,
    /// The decoded body of a chunked request.
    chunked: Option<ChunkedRequest>,
}

/// What a connection has to answer next.
enum NextRequest {
    Ready(ReadyRequest),
    /// None has begun to arrive.
    Rest,
    /// The peer closed the connection, it timed out, or the request was
    /// refused, in which case the error response is held for writing.
    Ended,
}

/// Reads until the connection's buffer holds a complete request, whose head
/// goes into the scratch request as soon as it has arrived. `answered_one` is
/// true once the connection has served a request, which makes the next wait
/// idle time.
fn read_request<C: HttpIo>(
    conn: &mut C,
    serving: &ConnServing<'_>,
    output: &mut Output<'_>,
    scratch: &mut ConnScratch,
    clock: &mut ReadClock,
    answered_one: bool,
) -> NextRequest {
    let ConnServing {
        peer,
        limits,
        gate,
        watch,
        ..
    } = *serving;
    // The request being read, once its head is complete.
    let mut pending: Option<PendingRequest> = None;
    loop {
        if scratch.accum.is_empty() && gate.is_some_and(ConnGate::closing) {
            cold_path();
            return NextRequest::Ended;
        }
        let request = if let Some(request) = &mut pending {
            request
        } else {
            let parsed = if scratch.accum.is_empty() {
                HeadParse::Incomplete
            } else {
                scratch.renew_request(watch, peer);
                parse_head(&scratch.accum, &mut scratch.request)
            };
            let (head, header_end) = match parsed {
                HeadParse::Ready(head, end) => (head, end),
                HeadParse::Refused => {
                    cold_path();
                    // How many bytes the bogus request claims is unknown, so
                    // nothing after it can be read as a request.
                    output.responses.push(RESPONSE_400_BYTES);
                    return NextRequest::Ended;
                }
                HeadParse::Incomplete => {
                    // Bound the request head: a slow client that never sends the
                    // terminating CRLFCRLF cannot grow `accum` without limit.
                    // Mirrors the interp server's 8 KiB header cap.
                    if scratch.accum.len() > limits.max_header_bytes {
                        cold_path();
                        output.responses.push(RESPONSE_431_BYTES);
                        return NextRequest::Ended;
                    }
                    let phase = if scratch.accum.is_empty() && answered_one {
                        ReadPhase::Idle
                    } else {
                        ReadPhase::Header
                    };
                    clock.enter(conn, phase, limits);
                    match read_more(conn, output, &mut scratch.accum) {
                        ReadMore::Read => continue,
                        ReadMore::Rest => return NextRequest::Rest,
                        ReadMore::Ended => return NextRequest::Ended,
                    }
                }
            };
            pending.insert(PendingRequest::new(head, header_end))
        };
        let header_end = request.header_end;
        // RFC 9110 §10.1.1: grant a client waiting on
        // `Expect: 100-continue` before its body is read, matching the
        // interp tier. Granted once, however many reads the body takes.
        if request.head.framing.expects.replace(false) == Some(true) {
            cold_path();
            output.responses.push(b"HTTP/1.1 100 Continue\r\n\r\n");
            if output.flush(conn).is_err() {
                return NextRequest::Ended;
            }
        }
        // Consume the body too: `req_end` covers the header section
        // plus the body bytes (Content-Length-declared, or the full
        // chunked frame). Anything past it is the next pipelined
        // request - keep it in `accum` for the next iteration.
        let mut chunked_req: Option<ChunkedRequest> = None;
        let req_end;
        if let Some(body) = &mut request.chunked {
            match body.advance(&scratch.accum, header_end, limits) {
                ChunkedAssembly::Incomplete => {
                    clock.enter(conn, ReadPhase::Body, limits);
                    if read_more(conn, output, &mut scratch.accum) == ReadMore::Read {
                        continue;
                    }
                    return NextRequest::Ended;
                }
                ChunkedAssembly::Reject(response) => {
                    cold_path();
                    output.responses.push(response);
                    return NextRequest::Ended;
                }
                ChunkedAssembly::Ready(decoded) => {
                    req_end = decoded.raw_end;
                    decoded.join_trailers(&mut request.head, &mut scratch.request);
                    chunked_req = Some(decoded);
                }
            }
        } else {
            let body_len = request.head.framing.content_length.unwrap_or(0);
            if body_len > limits.max_body_bytes {
                cold_path();
                output.responses.push(RESPONSE_413_BYTES);
                return NextRequest::Ended;
            }
            req_end = header_end + body_len;
            if scratch.accum.len() < req_end {
                clock.enter(conn, ReadPhase::Body, limits);
                if read_more(conn, output, &mut scratch.accum) == ReadMore::Read {
                    continue;
                }
                return NextRequest::Ended;
            }
        }
        *clock = ReadClock::default();
        return NextRequest::Ready(ReadyRequest {
            head: request.head,
            header_end,
            req_end,
            chunked: chunked_req,
        });
    }
}

/// Reports the panic `payload` a handler ended in and answers what the
/// server's panic hook makes of it, if it has one.
///
/// Kept out of [`answer_http_requests`], as is every step no ordinary request
/// takes: that frame stays on the goroutine's stack while a handler waits.
///
/// # Safety
///
/// `on_panic` is 0 or a live hook environment.
#[cold]
#[inline(never)]
unsafe fn recover_from_panic(
    payload: &Box<dyn std::any::Any + Send>,
    on_panic: usize,
    request: &mut crate::c_abi::http_client::HeldRequest,
) -> Option<i128> {
    let message = panic_message(payload);
    report_request_panic(&message, request);
    // SAFETY: the hook is live by this function's contract, and the request is
    // the connection's own.
    unsafe { recover_with_hook(on_panic, &message, request.as_ptr()) }
}

/// Writes a streamed response (`Response::stream`): its head, then what its
/// reader yields, in chunked frames and without buffering. Answers whether the
/// connection can go on.
///
/// # Safety
///
/// `result` is a handler's answer whose `Ok` payload is a live response that
/// streams `handle`, and nothing reads it after this.
#[cold]
#[inline(never)]
unsafe fn answer_with_stream<C: HttpIo>(
    conn: &mut C,
    output: &mut Output<'_>,
    scratch: &mut ConnScratch,
    watch: &PeerWatch,
    result: i128,
    handle: i64,
) -> bool {
    end_request_context(&mut scratch.request, watch);
    // SAFETY: `result` is a live handler answer, by this function's contract.
    unsafe {
        extract_stream_head_into(result, &mut scratch.response_buf);
        drop_handler_result(result);
    }
    gos_rt_gc_reset();
    output.responses.push(&scratch.response_buf);
    // A stream that fails midway closes the connection without the last
    // chunk, so the client sees that it was cut short (RFC 7230 section 4.1).
    output.flush(conn).is_ok() && drain_stream_chunked(conn, handle)
}

/// Reads the next request and runs its handler. Answers `Err` with how the
/// connection goes on when there is none.
///
/// # Safety
///
/// As [`handle_http_conn_limited`].
unsafe fn next_handled<'a, C: HttpIo>(
    conn: &mut C,
    serving: &ConnServing<'a>,
    output: &mut Output<'a>,
    progress: &mut Progress<'_>,
    scratch: &mut ConnScratch,
) -> Result<Answering, Option<ConnNext>> {
    let ConnServing {
        env_addr,
        fn_addr,
        limits,
        gate,
        watch,
        ..
    } = *serving;
    let answered_one = *progress.answered_one;
    let request = read_request(conn, serving, output, scratch, progress.clock, answered_one);
    let ReadyRequest {
        head,
        header_end,
        req_end,
        chunked: chunked_req,
    } = match request {
        NextRequest::Ready(ready) => ready,
        NextRequest::Rest => return Err(Some(ConnNext::Rest)),
        NextRequest::Ended => return Err(None),
    };
    *progress.answered_one = true;
    if !output.begin_request(gate) {
        cold_path();
        return Err(None);
    }
    let more = scratch.accum.len() > req_end;
    *progress.outgrown = more || chunked_req.is_some();
    let mut answering = Answering {
        persistence: head.connection,
        req_end,
        more,
        handled: None,
    };
    if fn_addr == 0 {
        cold_path();
        return Ok(answering);
    }
    scratch.open_request(limits);
    let body = match &chunked_req {
        Some(c) => &c.body[..],
        None => &scratch.accum[header_end..req_end],
    };
    scratch.request.body.extend_from_slice(body);
    let call = HandlerCall {
        fn_addr,
        env_addr,
        request: scratch.request.as_ptr(),
        persistence: head.connection,
        watch: shared_memory(watch).start,
        poll_entry: conn.poll_entry().start,
    };
    // Finished responses do not wait for this handler when it waits:
    // its worker sends them if it suspends. A transport with no
    // socket of its own to send on writes them before it runs.
    let handler_run = if output.responses.is_empty() {
        None
    } else if let Some(socket) = conn.peer_socket() {
        Some(output.responses.handler_runs(socket))
    } else if output.flush(conn).is_err() {
        return Err(None);
    } else {
        None
    };
    // A panicking handler is a server fault, not the program's: the
    // client gets a 500 and the operator gets the record naming the
    // request, exactly as the bytecode VM reports it.
    // SAFETY: the handler's environment is live by this function's contract,
    // and `conn` and `scratch` are borrowed for as long as it runs.
    answering.handled = Some(unsafe { call.run() });
    let start = std::ptr::from_mut(conn).addr();
    call.fetch_ahead(start..start + size_of::<C>());
    drop(handler_run);
    Ok(answering)
}

/// The request loop of [`handle_http_conn_limited`], leaving in `output` the
/// responses it did not write.
///
/// # Safety
///
/// As [`handle_http_conn_limited`].
unsafe fn answer_http_requests<'a, C: HttpIo>(
    conn: &mut C,
    serving: &ConnServing<'a>,
    output: &mut Output<'a>,
    progress: &mut Progress<'_>,
    scratch: &mut ConnScratch,
) -> Option<ConnNext> {
    let ConnServing {
        limits,
        gate,
        watch,
        ..
    } = *serving;
    if limits.on_panic != 0 {
        cold_path();
        super::panic::keep_fault_traces();
    }
    loop {
        // A handler can park on I/O, a channel, or a timer. Its arena state
        // remains attached to that coroutine while parked, and this guard
        // closes any raw regions it left open on every exit path below,
        // including write timeout, peer shutdown, and unwinding.
        let _request_arena = crate::c_abi::rc::RequestArenaGuard::new();
        let answering = match progress.resumed.take() {
            Some((persistence, Resumed::Handled(handled))) => {
                output.in_flight = gate.map(ConnGate::entered);
                Answering {
                    persistence,
                    req_end: 0,
                    more: false,
                    handled: Some(handled),
                }
            }
            Some((_, Resumed::Unsent { keep_alive })) => {
                output.in_flight = gate.map(ConnGate::entered);
                if output.flush(conn).is_err() || !keep_alive {
                    return None;
                }
                output.in_flight = None;
                continue;
            }
            // SAFETY: this function's contract is the one the callee states.
            None => match unsafe { next_handled(conn, serving, output, progress, scratch) } {
                Ok(answering) => answering,
                Err(next) => return next,
            },
        };
        let Answering {
            persistence,
            req_end,
            more,
            handled,
        } = answering;
        // A request the connection outlives keeps it; one that names its
        // own end closes it once the answer is written.
        let mut keep_alive = true;
        scratch.response_buf.clear();
        if let Some(handled) = handled {
            keep_alive = !persistence.ends();
            let result_ptr = match handled {
                Ok(result) => result,
                Err(payload) => {
                    // SAFETY: `on_panic` is 0 or the live hook environment the server holds a
                    // share of.
                    let recovered = unsafe {
                        recover_from_panic(&payload, limits.on_panic, &mut scratch.request)
                    };
                    if let Some(result) = recovered {
                        result
                    } else {
                        end_request_context(&mut scratch.request, watch);
                        gos_rt_gc_reset();
                        let response = if keep_alive {
                            RESPONSE_500_BYTES
                        } else {
                            RESPONSE_500_CLOSE_BYTES
                        };
                        if output.finish(conn, response, more).is_err() || !keep_alive {
                            return None;
                        }
                        scratch.accum.consume(req_end);
                        continue;
                    }
                }
            };
            // SAFETY: the compiled handler answered `result_ptr`, a `Result<http::Response, _>` carrier.
            if let Some(handle) = unsafe { streamed_ok_handle(result_ptr) } {
                // SAFETY: the compiled handler answered `result_ptr`, whose `Ok` payload is the
                // live response `handle` streams, and nothing reads it after this.
                if !unsafe { answer_with_stream(conn, output, scratch, watch, result_ptr, handle) }
                {
                    return None;
                }
                if !keep_alive {
                    return None;
                }
                output.in_flight = None;
                scratch.accum.consume(req_end);
                continue;
            }
            // SAFETY: the compiled handler answered `result_ptr`, a `Result<http::Response, _>` carrier.
            if !unsafe {
                extract_response_into(
                    result_ptr,
                    &mut scratch.response_buf,
                    &mut keep_alive,
                    persistence.http_1_0,
                )
            } {
                cold_path();
                // SAFETY: the compiled handler answered `result_ptr`, a `Result<http::Response, _>`
                // carrier whose `Err` payload is a live error.
                unsafe { report_request_error(result_ptr, &scratch.request) };
                scratch.response_buf.extend_from_slice(if keep_alive {
                    RESPONSE_500_BYTES
                } else {
                    RESPONSE_500_CLOSE_BYTES
                });
            }
            // SAFETY: the compiled handler answered `result_ptr`, whose `Ok` payload is null or a
            // live response nothing reads after this.
            unsafe { drop_handler_result(result_ptr) };
            end_request_context(&mut scratch.request, watch);

            // Legacy collector hook. RequestArenaGuard owns real arena
            // cleanup and deliberately remains live until the response has
            // been written, so a suspended handler can never have its live
            // region reset by a later request on this connection.
            gos_rt_gc_reset();
        } else {
            cold_path();
            scratch.response_buf.extend_from_slice(STATIC_OK_RESPONSE);
        }
        let takeover = scratch.upgrade.take();
        if output
            .finish(conn, &scratch.response_buf, more && keep_alive)
            .is_err()
        {
            cold_path();
            return None;
        }
        if let Some(takeover) = takeover
            && crate::ws_upgrade::head_switches_protocols(&scratch.response_buf)
        {
            cold_path();
            // The connection now speaks the upgraded protocol: whatever the
            // client sent past this request is the first of its bytes.
            scratch.accum.consume(req_end);
            return Some(ConnNext::Takeover(ConnTakeover {
                takeover,
                pending: scratch.accum.take_unread(),
            }));
        }
        if !keep_alive {
            cold_path();
            return None;
        }
        // Drop the answered request, keeping any pipelined remainder.
        scratch.accum.consume(req_end);
        if scratch.accum.is_empty()
            && let Some(worker) = crate::sched::multi::take_idle_peer()
        {
            return Some(ConnNext::Move(worker));
        }
    }
}

/// Reports a handler that answered `Err`, or answered something that is
/// not a response, in the `slog` record shape every tier's server path
/// uses. The error's own message reaches the operator; the client still
/// gets the bare 500 that leaks nothing about the fault.
///
/// # Safety
/// `result` is a handler's `Result` carrier, whose `Err` payload is a live
/// error.
pub(crate) unsafe fn report_request_error(result: i128, req: &GosHttpRequest) {
    let message = if crate::c_abi::result::gos_rt_result_disc(result) == 0 {
        "handler did not return http::Response".to_string()
    } else {
        let err = crate::c_abi::result::gos_rt_result_payload(result)
            as *const crate::c_abi::errors::GosError;
        // SAFETY: an `Err` payload is a live error (this `unsafe fn`'s contract).
        unsafe { crate::c_abi::errors::error_chain_text(err) }
    };
    crate::c_abi::slog::emit_json_line(
        "ERROR",
        "http: handler failed",
        &[
            ("method", req.method.as_str()),
            ("path", req.url_path_only()),
            ("status", "500"),
            ("error", &message),
        ],
    );
}

/// The raw socket a peer probe reads from, as each platform names it.
#[cfg(unix)]
pub type RawPeerSocket = std::os::fd::RawFd;

/// The raw socket a peer probe reads from, as each platform names it.
#[cfg(windows)]
pub type RawPeerSocket = std::os::windows::io::RawSocket;

/// The raw socket a peer probe reads from, as each platform names it.
#[cfg(not(any(unix, windows)))]
pub type RawPeerSocket = i32;

/// Whether the peer closed its side of `socket`, by a zero-length peek.
///
/// `MSG_PEEK` leaves whatever is queued in place, so a pipelined request
/// still arrives intact, and `MSG_DONTWAIT` keeps the probe from blocking
/// on a peer that is merely quiet. Only a zero-byte answer means the peer
/// is gone. Answers `false` on a platform with no such probe, where a
/// request simply runs to completion after its client leaves.
#[cfg(unix)]
#[allow(
    unsafe_code,
    reason = "probing a socket needs a raw recv with no safe wrapper"
)]
#[must_use]
pub fn peer_is_gone(socket: RawPeerSocket) -> bool {
    let mut probe = [0u8; 1];
    // SAFETY: `socket` is a live socket owned by the caller for the
    // duration of the call, and the buffer outlives it.
    let seen = unsafe {
        libc::recv(
            socket,
            probe.as_mut_ptr().cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    seen == 0
}

/// Whether the peer closed its side of `socket`, by a zero-length peek.
///
/// Winsock has no `MSG_DONTWAIT`, and putting the socket in non-blocking
/// mode would change it for the connection thread too, so readiness comes
/// from a `select` with a zero timeout instead: a socket that is not
/// readable has neither data nor an end-of-stream waiting, and a readable
/// one answers the `MSG_PEEK` immediately without consuming the byte.
#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "probing a socket needs a raw recv with no safe wrapper"
)]
#[must_use]
pub fn peer_is_gone(socket: RawPeerSocket) -> bool {
    use windows_sys::Win32::Networking::WinSock::{FD_SET, MSG_PEEK, TIMEVAL, recv, select};

    let handle = socket as windows_sys::Win32::Networking::WinSock::SOCKET;
    let mut readable = FD_SET {
        fd_count: 1,
        fd_array: [0; 64],
    };
    readable.fd_array[0] = handle;
    let immediate = TIMEVAL {
        tv_sec: 0,
        tv_usec: 0,
    };
    // SAFETY: `socket` is a live socket owned by the caller for the
    // duration of the call, and both structures outlive it. Winsock
    // ignores `nfds`.
    let ready = unsafe {
        select(
            0,
            &raw mut readable,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw const immediate,
        )
    };
    if ready <= 0 {
        return false;
    }
    let mut probe = [0u8; 1];
    // SAFETY: as above; the probe buffer outlives the call and
    // `MSG_PEEK` leaves whatever is queued in place.
    let seen = unsafe { recv(handle, probe.as_mut_ptr(), 1, MSG_PEEK) };
    seen == 0
}

#[cfg(not(any(unix, windows)))]
#[must_use]
pub fn peer_is_gone(_socket: RawPeerSocket) -> bool {
    false
}

/// One connection's socket and the slot naming the context to cancel when
/// its peer goes away.
///
/// The slot holds the in-flight request's context, or zero between requests.
/// Registration is per connection, so a request's own path writes one relaxed
/// store rather than taking the registry lock.
#[cfg(any(unix, windows))]
struct PeerWatchEntry {
    socket: RawPeerSocket,
    ctx: Arc<PeerWatch>,
}

/// The slot value that records the peer left while no request was in flight:
/// never a context handle, which is a pointer.
#[cfg(any(unix, windows))]
const PEER_GONE: usize = usize::MAX;

/// Every connection currently being watched, and the id the next one takes.
#[cfg(any(unix, windows))]
#[derive(Default)]
struct PeerWatchState {
    entries: rustc_hash::FxHashMap<u64, PeerWatchEntry>,
    next_id: u64,
    watcher_running: bool,
    /// Where connections register to hear that their peer hung up, shared
    /// with the watcher before it starts.
    #[cfg(target_os = "linux")]
    registry: Option<std::sync::Arc<HangupSet>>,
    /// Where connections register for readiness, cloned from the watcher's
    /// poll before the watcher starts.
    #[cfg(all(unix, not(target_os = "linux")))]
    registry: Option<mio::Registry>,
}

/// An epoll set that reports a watched socket only when its peer shuts down
/// or the socket fails, never when request bytes arrive, so a busy keep-alive
/// connection costs the watcher nothing per request.
#[cfg(target_os = "linux")]
struct HangupSet {
    epoll: std::os::fd::OwnedFd,
}

#[cfg(target_os = "linux")]
impl HangupSet {
    fn new() -> Option<Self> {
        use std::os::fd::FromRawFd;
        // SAFETY: `epoll_create1` takes a flag word and answers a new descriptor or -1.
        let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        // SAFETY: `fd` is the descriptor just created, owned from here on.
        let epoll = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
        Some(Self { epoll })
    }

    /// Watches `socket` for its peer hanging up, reported under `id`.
    fn register(&self, socket: RawPeerSocket, id: u64) -> bool {
        use std::os::fd::AsRawFd;
        // EPOLLHUP and EPOLLERR are always reported; EPOLLRDHUP adds the peer
        // shutting down its side. Edge-triggered, each is reported once.
        let mut event = libc::epoll_event {
            events: (libc::EPOLLRDHUP | libc::EPOLLET) as u32,
            u64: id,
        };
        // SAFETY: both descriptors are live and `event` outlives the call.
        unsafe {
            libc::epoll_ctl(
                self.epoll.as_raw_fd(),
                libc::EPOLL_CTL_ADD,
                socket,
                &raw mut event,
            ) == 0
        }
    }

    fn deregister(&self, socket: RawPeerSocket) {
        use std::os::fd::AsRawFd;
        // SAFETY: both descriptors are live; a null event is accepted for a delete.
        unsafe {
            libc::epoll_ctl(
                self.epoll.as_raw_fd(),
                libc::EPOLL_CTL_DEL,
                socket,
                std::ptr::null_mut(),
            );
        }
    }

    /// Blocks until a watched peer hangs up, filling `ids` with whose.
    fn wait(&self, events: &mut [libc::epoll_event], ids: &mut Vec<u64>) {
        use std::os::fd::AsRawFd;
        ids.clear();
        let capacity = i32::try_from(events.len()).unwrap_or(i32::MAX);
        // SAFETY: `events` holds `capacity` writable entries for the call.
        let n =
            unsafe { libc::epoll_wait(self.epoll.as_raw_fd(), events.as_mut_ptr(), capacity, -1) };
        for event in events.iter().take(usize::try_from(n).unwrap_or(0)) {
            ids.push(event.u64);
        }
    }
}

#[cfg(any(unix, windows))]
static PEER_WATCH: std::sync::LazyLock<parking_lot::Mutex<PeerWatchState>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(PeerWatchState::default()));

/// Signalled when the first entry of an idle round is registered, so the
/// Windows watcher parks instead of waking on an empty set.
#[cfg(windows)]
static PEER_WATCH_WAKE: parking_lot::Condvar = parking_lot::Condvar::new();

/// What cancels a connection's request when its client leaves: the slot the
/// request publishes its context into, and the connection's entry with the
/// watcher.
///
/// A connection is watched from the first context one of its requests opens.
/// Most handlers open none, and a client that leaves then has nothing to
/// cancel, so accepting and closing a connection costs the watcher nothing.
pub(crate) struct PeerWatch {
    /// The open context, 0 for none, or [`PEER_GONE`].
    ctx: AtomicUsize,
    socket: parking_lot::Mutex<WatchedSocket>,
}

/// The connection's socket while it is open, and its place with the watcher
/// once it has one.
struct WatchedSocket {
    open: Option<RawPeerSocket>,
    watch: Option<DisconnectWatch>,
}

/// Ends a connection's watch when its request loop ends, before the socket
/// closes.
struct PeerWatchGuard(Arc<PeerWatch>);

impl Drop for PeerWatchGuard {
    fn drop(&mut self) {
        let mut socket = self.0.socket.lock();
        socket.open = None;
        socket.watch = None;
    }
}

impl PeerWatch {
    fn begin(socket: Option<RawPeerSocket>) -> PeerWatchGuard {
        PeerWatchGuard(Arc::new(Self {
            ctx: AtomicUsize::new(0),
            socket: parking_lot::Mutex::new(WatchedSocket {
                open: socket,
                watch: None,
            }),
        }))
    }

    /// Has the watcher watch this connection, unless it does or the
    /// connection is over. A client that has already left is reported at once.
    fn watch(self: &Arc<Self>) {
        let mut socket = self.socket.lock();
        if socket.watch.is_none()
            && let Some(open) = socket.open
        {
            socket.watch = watch_for_disconnect(open, Arc::clone(self));
        }
    }
}

/// Watches an accepted socket for the peer going away while a request is
/// in flight, and cancels that request's context when it does.
///
/// The connection thread is inside the handler and cannot also read, so the
/// hang-up is observed from elsewhere without consuming a byte, and a
/// pipelined successor still arrives intact. A client that aborts therefore
/// stops the work it asked for instead of paying for it to finish.
///
/// One process-wide thread watches every connection. On Linux it sleeps in an
/// epoll set that reports only a peer's hang-up; on the other Unix systems in
/// a kqueue whose readable events carry an end-of-stream flag; on Windows,
/// which has no readiness source for a borrowed socket, it probes each round
/// with a zero-length peek.
/// Registration happens at most once for a connection, so a request after it
/// costs a store rather than a turn of a process-wide lock.
/// A thread per connection would cost a stack mapping, a clone, and a join,
/// and those mappings serialise on the address space across every connection
/// the server is serving.
#[cfg(any(unix, windows))]
fn watch_for_disconnect(socket: RawPeerSocket, ctx: Arc<PeerWatch>) -> Option<DisconnectWatch> {
    let mut state = PEER_WATCH.lock();
    if !state.watcher_running {
        // Started on the first watched connection, so a program that serves
        // nothing never carries the thread.
        start_peer_watcher(&mut state)?;
        state.watcher_running = true;
    }
    let id = state.next_id;
    state.next_id = state.next_id.wrapping_add(1);
    #[cfg(target_os = "linux")]
    if !state.registry.as_ref()?.register(socket, id) {
        return None;
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let registry = state.registry.as_ref()?;
        registry
            .register(
                &mut mio::unix::SourceFd(&socket),
                mio::Token(usize::try_from(id).ok()?),
                mio::Interest::READABLE,
            )
            .ok()?;
    }
    #[cfg(windows)]
    let was_idle = state.entries.is_empty();
    state.entries.insert(id, PeerWatchEntry { socket, ctx });
    drop(state);
    #[cfg(windows)]
    if was_idle {
        PEER_WATCH_WAKE.notify_one();
    }
    Some(DisconnectWatch { id })
}

/// Starts the watcher thread, and on Unix the poll it sleeps in, whose
/// registry `state` keeps for connections to register with.
#[cfg(any(unix, windows))]
fn start_peer_watcher(state: &mut PeerWatchState) -> Option<()> {
    #[cfg(target_os = "linux")]
    {
        let set = std::sync::Arc::new(HangupSet::new()?);
        state.registry = Some(std::sync::Arc::clone(&set));
        std::thread::Builder::new()
            .name("gos-http-peer-watch".to_string())
            .spawn(move || peer_hangup_loop(&set))
            .ok()?;
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let poll = mio::Poll::new().ok()?;
        state.registry = Some(poll.registry().try_clone().ok()?);
        std::thread::Builder::new()
            .name("gos-http-peer-watch".to_string())
            .spawn(move || peer_watch_loop(poll))
            .ok()?;
    }
    #[cfg(windows)]
    {
        let _ = state;
        std::thread::Builder::new()
            .name("gos-http-peer-watch".to_string())
            .spawn(peer_probe_loop)
            .ok()?;
    }
    Some(())
}

/// Cancels the request in flight on `slot` when its peer has gone, or marks
/// the slot so the next request to publish there cancels itself.
#[cfg(any(unix, windows))]
fn peer_left(slot: &std::sync::atomic::AtomicUsize) {
    use std::sync::atomic::Ordering;
    loop {
        let ctx = slot.load(Ordering::Acquire);
        if ctx == PEER_GONE {
            return;
        }
        if slot
            .compare_exchange(ctx, PEER_GONE, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            if ctx != 0 {
                // The slot held a share of its own, which taking it hands to
                // this cancel; the request keeps its share until it ends.
                crate::c_abi::context::cancel_handle(ctx);
                crate::c_abi::context::release_handle(ctx);
            }
            return;
        }
    }
}

/// Sleeps until a watched peer hangs up, then marks or cancels its connection.
///
/// Events are handled under the registry lock, and a connection deregisters
/// under that same lock while it still owns its socket; ids name connections,
/// so an event for one that ended finds no entry even when its descriptor was
/// reused.
#[cfg(target_os = "linux")]
fn peer_hangup_loop(set: &HangupSet) {
    // SAFETY: an all-zero `epoll_event` is a valid value to be overwritten.
    let mut events = vec![unsafe { std::mem::zeroed::<libc::epoll_event>() }; 64];
    let mut ids = Vec::new();
    loop {
        set.wait(&mut events, &mut ids);
        if ids.is_empty() {
            continue;
        }
        let state = PEER_WATCH.lock();
        for id in &ids {
            if let Some(entry) = state.entries.get(id) {
                peer_left(&entry.ctx.ctx);
            }
        }
    }
}

/// Sleeps until a watched socket turns readable, then marks or cancels the
/// connections whose peer has left.
///
/// A readable socket may only hold the next pipelined request, so the peer
/// has left only when the event carries kqueue's end-of-stream flag, which it
/// does whatever bytes are still queued. Readiness is edge-triggered, and a
/// request and its client's hang-up can arrive in one edge, so the flag is
/// the only report of that hang-up: no later edge follows once the request
/// has been read. Events are handled under the registry lock, and a
/// connection deregisters under that same lock while it still owns its
/// socket; ids name connections, so an event for one that ended finds no
/// entry even when its descriptor was reused.
#[cfg(all(unix, not(target_os = "linux")))]
fn peer_watch_loop(mut poll: mio::Poll) {
    let mut events = mio::Events::with_capacity(256);
    loop {
        if let Err(error) = poll.poll(&mut events, None) {
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        let state = PEER_WATCH.lock();
        for event in &events {
            let id = event.token().0 as u64;
            if (event.is_read_closed() || event.is_error())
                && let Some(entry) = state.entries.get(&id)
            {
                peer_left(&entry.ctx.ctx);
            }
        }
    }
}

/// Probes every watched connection that has a request in flight once per
/// interval, cancelling the context of any whose peer has left.
///
/// Probing happens under the registry lock, and a connection deregisters under
/// that same lock while it still owns its socket. A descriptor is therefore
/// never probed after the connection that registered it has ended, so a
/// recycled one is never mistaken for the socket it replaced. A connection
/// between requests publishes a zero context and is left alone: its own next
/// read is what observes the close.
#[cfg(windows)]
fn peer_probe_loop() {
    use std::sync::atomic::Ordering;
    loop {
        {
            let mut state = PEER_WATCH.lock();
            while state.entries.is_empty() {
                PEER_WATCH_WAKE.wait(&mut state);
            }
            for entry in state.entries.values() {
                let ctx = entry.ctx.ctx.load(Ordering::Relaxed);
                if ctx != 0 && ctx != PEER_GONE && peer_is_gone(entry.socket) {
                    peer_left(&entry.ctx.ctx);
                }
            }
        }
        crate::platform::sleep(std::time::Duration::from_millis(PEER_WATCH_INTERVAL_MS));
    }
}

/// How long the Windows watcher waits between rounds of probes. It only
/// bounds how late a disconnect is noticed; a request that ends first
/// deregisters and is never probed again.
#[cfg(windows)]
const PEER_WATCH_INTERVAL_MS: u64 = 20;

/// Deregisters the connection from the peer watch when it closes.
#[cfg(any(unix, windows))]
struct DisconnectWatch {
    id: u64,
}

#[cfg(any(unix, windows))]
impl Drop for DisconnectWatch {
    fn drop(&mut self) {
        let mut state = PEER_WATCH.lock();
        if let Some(entry) = state.entries.remove(&self.id) {
            #[cfg(target_os = "linux")]
            if let Some(registry) = state.registry.as_ref() {
                registry.deregister(entry.socket);
            }
            #[cfg(all(unix, not(target_os = "linux")))]
            if let Some(registry) = state.registry.as_ref() {
                let _ = registry.deregister(&mut mio::unix::SourceFd(&entry.socket));
            }
            #[cfg(windows)]
            let _ = entry;
        }
    }
}

/// Opens `request`'s context on first use, publishing it to the peer watch
/// so a client that leaves still cancels it. `None` for a request the server
/// is not serving, which has nothing to bound it.
pub(crate) fn open_served_request_context(request: &GosHttpRequest) -> Option<usize> {
    let site = request
        .context_site
        .as_ref()
        .filter(|site| site.live.load(std::sync::atomic::Ordering::Acquire))?;
    let ctx = crate::c_abi::context::open_request_context_at(site.deadline);
    // The watch holds a share of its own, so whichever of the watcher and
    // the request's end takes the slot gives that share back.
    crate::c_abi::context::retain_handle(ctx);
    let previous = site
        .watch
        .ctx
        .swap(ctx, std::sync::atomic::Ordering::AcqRel);
    #[cfg(any(unix, windows))]
    if previous == PEER_GONE {
        // The peer left before this request began.
        peer_left(&site.watch.ctx);
    } else {
        // After the context is published, so that a client leaving at any
        // moment from here on finds it.
        site.watch.watch();
    }
    #[cfg(not(any(unix, windows)))]
    let _ = previous;
    Some(ctx)
}

/// Ends the request's context and stops the peer watch from naming it.
///
/// The slot is taken first, so the watcher cannot pick up a context this
/// call is about to close, and the share the slot held is given back here
/// when the watcher did not take it.
///
/// Runs on every path out of a served request, so a handler that spawned
/// work under the context does not leave it running once the request it
/// belongs to is over.
#[inline]
fn end_request_context(
    request: &mut crate::c_abi::http_client::HeldRequest,
    peer_watch: &PeerWatch,
) {
    let watch_ctx = &peer_watch.ctx;
    if let Some(site) = request.context_site.as_ref() {
        site.live.store(false, std::sync::atomic::Ordering::Release);
    }
    // Nothing was published unless the request opened its context or the
    // peer left; the watcher's own write is seen by the next request's end.
    if watch_ctx.load(std::sync::atomic::Ordering::Acquire) == 0 {
        request.end_context();
        return;
    }
    let watched = watch_ctx.swap(0, std::sync::atomic::Ordering::AcqRel);
    #[cfg(any(unix, windows))]
    if watched == PEER_GONE {
        // A request already read off a connection whose peer has left is
        // cancelled when it begins.
        watch_ctx.store(PEER_GONE, std::sync::atomic::Ordering::Release);
        request.end_context();
        return;
    }
    crate::c_abi::context::release_handle(watched);
    request.end_context();
}

/// Reports a handler panic in the `slog` record shape every tier's server
/// path uses, naming the request that provoked it.
pub(crate) fn panic_message(payload: &Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<&'static str>()
        .map(|s| (*s).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .or_else(|| {
            payload
                .downcast_ref::<gossamer_coro::GosPanic>()
                .map(|p| p.0.clone())
        })
        .unwrap_or_else(|| "(non-string panic payload)".to_string())
}

/// The `Ok` result holding the response a server's `on_panic` hook builds for
/// the request whose handler panicked with `message`. `None` when no hook is
/// set or the hook panics too, which leaves the fixed 500.
///
/// # Safety
///
/// `env` is 0 or a live hook environment compiled as [`PanicHookFn`], and
/// `req` is the live request the handler was given.
unsafe fn recover_with_hook(env: usize, message: &str, req: *mut GosHttpRequest) -> Option<i128> {
    if env == 0 {
        return None;
    }
    let trace = super::panic::take_fault_trace().unwrap_or_default();
    // SAFETY: the closure ABI places the body address at env[0].
    let code = unsafe { (env as *const usize).read() };
    // SAFETY: `code` is the hook's body, compiled to `PanicHookFn`.
    let hook: PanicHookFn =
        unsafe { std::mem::transmute::<*const (), PanicHookFn>(crate::c_abi::code_address(code)) };
    let message_ptr = super::alloc_cstring(message.as_bytes());
    let trace_ptr = super::alloc_cstring(trace.as_bytes());
    // SAFETY: the hook borrows its arguments for the call; both strings are
    // fresh and `req` is live (this function's contract).
    let answered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        hook(env as *mut u8, req, message_ptr, trace_ptr)
    }));
    // SAFETY: both strings were allocated above and the hook only borrowed them.
    unsafe {
        super::string::gos_rt_str_free(message_ptr);
        super::string::gos_rt_str_free(trace_ptr);
    }
    match answered {
        Ok(response) if !response.is_null() => Some(super::result::pack_result(0, response as i64)),
        Ok(_) => None,
        Err(payload) => {
            // SAFETY: `req` is live (this function's contract).
            report_request_panic(&panic_message(&payload), unsafe { &*req });
            None
        }
    }
}

pub(crate) fn report_request_panic(message: &str, req: &GosHttpRequest) {
    crate::c_abi::slog::emit_json_line(
        "ERROR",
        "http: handler failed",
        &[
            ("method", req.method.as_str()),
            ("path", req.url_path_only()),
            ("status", "500"),
            ("error", message),
        ],
    );
}

/// The headers that describe a request's body.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Framing {
    /// Whether `Expect` asks for `100-continue` (RFC 9110 §10.1.1): the client
    /// holds its body back until it is granted. `None` without the header.
    expects: Option<bool>,
    /// Whether `Transfer-Encoding` says the body is chunked, the one coding
    /// either tier's server reads.
    chunked: bool,
    /// The `Content-Length`, `None` without the header.
    content_length: Option<usize>,
    /// Whether these headers leave open where the body ends: a length that is
    /// no number, two that differ, another coding, or a length beside one. A
    /// proxy in front may read such a request differently, so it is refused.
    refused: bool,
}

impl Framing {
    /// Takes in one line of the head, `name: value`. Names match
    /// case-insensitively (RFC 7230 §3.2), and the first header of a name is
    /// the one that counts.
    #[inline]
    fn line(&mut self, name: &[u8], value: &[u8]) {
        // Only three names matter here, so a line is looked at only when its
        // name is as long as one of them.
        match name.len() {
            14 if name.eq_ignore_ascii_case(b"content-length") => {
                let length = std::str::from_utf8(value.trim_ascii())
                    .ok()
                    .filter(|text| text.bytes().all(|b| b.is_ascii_digit()))
                    .and_then(|text| text.parse().ok());
                self.refused |= length.is_none()
                    || self.chunked
                    || self
                        .content_length
                        .is_some_and(|other| Some(other) != length);
                self.content_length = length;
            }
            17 if name.eq_ignore_ascii_case(b"transfer-encoding") => {
                self.refused |= self.chunked
                    || self.content_length.is_some()
                    || !value.trim_ascii().eq_ignore_ascii_case(b"chunked");
                self.chunked = true;
            }
            6 if self.expects.is_none() && name.eq_ignore_ascii_case(b"expect") => {
                self.expects = Some(value.trim_ascii().eq_ignore_ascii_case(b"100-continue"));
            }
            _ => {}
        }
    }
}

/// What a request says about its connection.
///
/// HTTP/1.1 keeps a connection open unless the request says otherwise and
/// HTTP/1.0 ends it unless the request asks to keep it, so a client that
/// wrote `Connection: close` is answered on a connection that closes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Persistence {
    http_1_0: bool,
    close: bool,
    keep: bool,
}

impl Persistence {
    /// Takes in a header. The last `Connection` header decides, and it holds a
    /// comma-separated list, so a token is matched rather than the whole value.
    #[inline]
    fn header(&mut self, name: &[u8], value: &[u8]) {
        if name.len() != 10 || !name.eq_ignore_ascii_case(b"connection") {
            return;
        }
        (self.close, self.keep) = (false, value.eq_ignore_ascii_case(b"keep-alive"));
        if self.keep {
            return;
        }
        for token in value.split(|b| *b == b',') {
            let token = token.trim_ascii();
            self.close |= token.eq_ignore_ascii_case(b"close");
            self.keep |= token.eq_ignore_ascii_case(b"keep-alive");
        }
    }

    /// Whether the connection ends with this request's response.
    fn ends(self) -> bool {
        self.close || (self.http_1_0 && !self.keep)
    }
}

/// What the server itself reads from a request's head.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Head {
    framing: Framing,
    connection: Persistence,
}

impl Head {
    /// Whether this head, ending at `header_end`, and a body within `limits`
    /// are exactly the `read` bytes that arrived, with nothing to grant first.
    fn whole_request(&self, header_end: usize, read: usize, limits: &ServerLimits) -> bool {
        let framing = &self.framing;
        let body = framing.content_length.unwrap_or(0);
        !framing.chunked
            && framing.expects != Some(true)
            && body <= limits.max_body_bytes
            && header_end.checked_add(body) == Some(read)
    }
}

/// The positions of every `:` and `\n` in a request head, in order. They come
/// out of two compares for each sixteen bytes, so the bytes between them cost
/// next to nothing.
struct Delimiters<'a> {
    bytes: &'a [u8],
    /// Start of the chunk after the one `mask` is for.
    next: usize,
    /// The delimiters of the last chunk not answered yet, one bit each.
    mask: u32,
    /// Whether a chunk so far holds a byte that is not ASCII.
    wide: bool,
}

impl<'a> Delimiters<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            next: 0,
            mask: 0,
            wide: false,
        }
    }
}

impl Iterator for Delimiters<'_> {
    type Item = usize;

    #[inline]
    fn next(&mut self) -> Option<usize> {
        while self.mask == 0 {
            let rest = self
                .bytes
                .get(self.next..)
                .filter(|rest| !rest.is_empty())?;
            let (mask, wide) = if let Some(chunk) = rest.first_chunk::<16>() {
                delimiter_mask(chunk)
            } else {
                let mut chunk = [0; 16];
                chunk[..rest.len()].copy_from_slice(rest);
                delimiter_mask(&chunk)
            };
            self.mask = mask;
            self.wide |= wide;
            self.next += 16;
        }
        let at = self.next - 16 + self.mask.trailing_zeros() as usize;
        self.mask &= self.mask - 1;
        Some(at)
    }
}

/// The positions of `:` and `\n` in a sixteen-byte chunk, one bit each, and
/// whether the chunk holds a byte that is not ASCII.
#[cfg(target_arch = "x86_64")]
fn delimiter_mask(chunk: &[u8; 16]) -> (u32, bool) {
    use std::arch::x86_64::{
        _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_or_si128, _mm_set1_epi8,
    };
    // SAFETY: SSE2 is part of the x86_64 baseline, and `chunk` holds the
    // sixteen bytes the unaligned load reads.
    unsafe {
        let v = _mm_loadu_si128(chunk.as_ptr().cast());
        let hits = _mm_or_si128(
            _mm_cmpeq_epi8(v, _mm_set1_epi8(b':' as i8)),
            _mm_cmpeq_epi8(v, _mm_set1_epi8(b'\n' as i8)),
        );
        (_mm_movemask_epi8(hits) as u32, _mm_movemask_epi8(v) != 0)
    }
}

/// The positions of `:` and `\n` in a sixteen-byte chunk, one bit each, and
/// whether the chunk holds a byte that is not ASCII.
#[cfg(not(target_arch = "x86_64"))]
fn delimiter_mask(chunk: &[u8; 16]) -> (u32, bool) {
    let mask = chunk
        .iter()
        .enumerate()
        .filter(|(_, b)| matches!(b, b':' | b'\n'))
        .fold(0, |mask, (i, _)| mask | 1 << i);
    (mask, !chunk.is_ascii())
}

/// A request whose head has arrived and whose body may still be arriving.
struct PendingRequest {
    /// One past the blank line that ends the head.
    header_end: usize,
    head: Head,
    /// The body decoded so far, for a chunked request.
    chunked: Option<ChunkedBody>,
}

impl PendingRequest {
    fn new(head: Head, header_end: usize) -> Self {
        Self {
            header_end,
            chunked: head.framing.chunked.then(|| ChunkedBody::new(header_end)),
            head,
        }
    }
}

/// Connection wrapper that bridges a non-blocking [`TcpStream`] to
/// the global netpoller. Reads and writes that would block register
/// interest with [`crate::sched_global`] and park the calling
/// goroutine on a Condvar; the netpoller wakes the waker when the
/// kernel reports readiness.
#[cfg(test)]
pub(crate) struct HttpConn {
    stream: TcpStream,
    mio_stream: mio::net::TcpStream,
}

#[cfg(test)]
impl HttpConn {
    pub(crate) fn wrap(stream: TcpStream) -> Option<Self> {
        // The std handle drives I/O while a clone is registered with mio.
        // Non-blocking mode is shared by both handles on supported socket
        // platforms, so a WouldBlock parks only this goroutine.
        if stream.set_nonblocking(true).is_err() {
            return None;
        }
        let cloned = stream.try_clone().ok()?;
        Some(Self {
            mio_stream: mio::net::TcpStream::from_std(cloned),
            stream,
        })
    }

    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let deadline = http_read_timeout_ms()
            .map(|ms| crate::platform::Instant::now() + std::time::Duration::from_millis(ms));
        loop {
            match std::io::Read::read(&mut self.stream, buf) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if let Some(deadline) = deadline {
                        if !self.wait_until(crate::sched::Interest::Readable, deadline)? {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "HTTP connection read timed out",
                            ));
                        }
                    } else {
                        self.wait(crate::sched::Interest::Readable)?;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    fn write_all(&mut self, mut buf: &[u8]) -> std::io::Result<()> {
        let deadline = http_write_timeout_ms()
            .map(|ms| crate::platform::Instant::now() + std::time::Duration::from_millis(ms));
        while !buf.is_empty() {
            match std::io::Write::write(&mut self.stream, buf) {
                Ok(0) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "wrote zero bytes",
                    ));
                }
                Ok(n) => buf = &buf[n..],
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if let Some(deadline) = deadline {
                        if !self.wait_until(crate::sched::Interest::Writable, deadline)? {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "HTTP connection write timed out",
                            ));
                        }
                    } else {
                        self.wait(crate::sched::Interest::Writable)?;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn wait(&mut self, interest: crate::sched::Interest) -> std::io::Result<()> {
        // Goroutine-aware wait: park the calling coroutine on the
        // netpoller's readiness signal. The worker thread is freed
        // to run other goroutines while we wait. When called from
        // a non-goroutine OS thread (e.g. tooling code), the helper
        // falls back to a brief OS-thread sleep.
        crate::sched_global::wait_io(&mut self.mio_stream, interest)
    }

    fn wait_until(
        &mut self,
        interest: crate::sched::Interest,
        deadline: crate::platform::Instant,
    ) -> std::io::Result<bool> {
        crate::sched_global::wait_io_until(&mut self.mio_stream, interest, deadline)
    }
}

// `rustls::StreamOwned` and the WebSocket framing crate intentionally depend
// only on the standard `Read` / `Write` traits. Implementing those traits on
// the scheduler-aware adapter lets both protocols use the same non-blocking
// socket and park only their goroutine when a peer is slow.
#[cfg(test)]
impl std::io::Read for HttpConn {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        Self::read(self, buf)
    }
}

#[cfg(test)]
impl std::io::Write for HttpConn {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        Self::write_all(self, buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Gives back the share of the `http::Response` a handler's `Result`
/// carries, once the server has written it. A null pointer or an `Err`
/// result is a no-op.
///
/// # Safety
///
/// The `Ok` payload of `result` is null or a live `http::Response` handle, and
/// its `Err` payload null or a live `errors::Error`; this call releases the
/// share of either that the carrier holds.
pub(crate) unsafe fn drop_handler_result(result: i128) {
    let payload = super::result::gos_rt_result_payload(result);
    if super::result::gos_rt_result_disc(result) == 0 {
        // SAFETY: `payload` is the `Ok` payload, null or a live response this call reclaims
        // (this `unsafe fn`'s contract).
        unsafe {
            crate::c_abi::http_client::gos_rt_http_response_free(payload as *mut GosHttpResponse);
        };
    } else if payload != 0 {
        // An error a handler built inside a request arena goes with the arena, which the
        // release leaves alone; one built outside it is the carrier's to release.
        // SAFETY: `payload` is the `Err` payload, a live error cell (this `unsafe fn`'s contract).
        unsafe { crate::c_abi::rc::gos_rt_rc_release(payload as *mut u8) };
    }
}

/// A fully decoded inbound chunked request, ready for dispatch.
struct ChunkedRequest {
    /// One past the final CRLF of the chunked frame in the
    /// accumulator - everything beyond it is the next pipelined
    /// request and must stay in the accumulator.
    raw_end: usize,
    body: Vec<u8>,
    /// The headers that followed the body, which join the request's own
    /// (RFC 7230 §4.1.2).
    trailers: Vec<(String, String)>,
}

impl ChunkedRequest {
    /// Adds the trailers to the headers of `request`, whose head is `head`.
    fn join_trailers(&self, head: &mut Head, request: &mut GosHttpRequest) {
        for (name, value) in &self.trailers {
            head.connection.header(name.as_bytes(), value.as_bytes());
            request.headers.arrive(name, value);
        }
    }
}

/// Outcome of scanning the accumulator for a complete chunked frame.
enum ChunkedAssembly {
    /// The frame has not terminated yet - read more bytes.
    Incomplete,
    /// Protocol violation or cap breach: write these response
    /// bytes and close the connection.
    Reject(&'static [u8]),
    /// Frame complete and decoded.
    Ready(ChunkedRequest),
}

/// Finds the `\r\n` terminating a line that starts at `from`,
/// scanning at most `cap` bytes of line content. Returns the
/// absolute index of the `\r`, or `None` when no CRLF lies within
/// the window (more data needed, or the line is over `cap`).
fn find_crlf(buf: &[u8], from: usize, cap: usize) -> Option<usize> {
    let end = buf.len().min(from.saturating_add(cap).saturating_add(2));
    buf.get(from..end)?
        .windows(2)
        .position(|w| w == b"\r\n")
        .map(|p| from + p)
}

/// A chunked body being decoded (RFC 7230 §4.1) as its bytes arrive: hex size
/// lines with optional ignored chunk extensions, CRLF-framed data, terminal
/// 0-chunk, then a trailer block up to a blank line.
/// Each chunk is decoded once, when it has fully arrived, so the number of
/// reads does not matter.
struct ChunkedBody {
    /// Where the next undecoded size line starts in the accumulator.
    next: usize,
    decoded: Vec<u8>,
}

impl ChunkedBody {
    /// Starts decoding a body at `header_end`.
    fn new(header_end: usize) -> Self {
        Self {
            next: header_end,
            decoded: Vec::new(),
        }
    }

    /// Decodes what has arrived since the last call. `accum` holds the request
    /// from its first byte and its head ends at `header_end`.
    ///
    /// The decoded body is capped at `max_body` - declared chunk sizes count
    /// against the cap the moment the size line is parsed, so a hostile
    /// declaration is rejected before its data arrives. The still-encoded frame
    /// is capped at [`ServerLimits::max_chunked_raw_bytes`] while incomplete.
    fn advance(
        &mut self,
        accum: &[u8],
        header_end: usize,
        limits: &ServerLimits,
    ) -> ChunkedAssembly {
        let max_body = limits.max_body_bytes;
        let max_raw = limits.max_chunked_raw_bytes();
        let incomplete = || {
            if accum.len() - header_end > max_raw {
                ChunkedAssembly::Reject(RESPONSE_413_BYTES)
            } else {
                ChunkedAssembly::Incomplete
            }
        };
        loop {
            let mut pos = self.next;
            let Some(line_end) = find_crlf(accum, pos, MAX_CHUNK_SIZE_LINE_BYTES) else {
                return if accum.len() - pos > MAX_CHUNK_SIZE_LINE_BYTES {
                    ChunkedAssembly::Reject(RESPONSE_400_BYTES)
                } else {
                    incomplete()
                };
            };
            let line = &accum[pos..line_end];
            // Chunk extensions (after `;`) are ignored, as in the
            // interp decoder.
            let size_part = line
                .split(|&b| b == b';')
                .next()
                .unwrap_or(line)
                .trim_ascii();
            // 16 hex digits mirrors the interp decoder's
            // `max_size_digits`; anything longer is malformed.
            if size_part.is_empty() || size_part.len() > 16 {
                return ChunkedAssembly::Reject(RESPONSE_400_BYTES);
            }
            let Some(size) = std::str::from_utf8(size_part)
                .ok()
                .and_then(|s| u64::from_str_radix(s, 16).ok())
            else {
                return ChunkedAssembly::Reject(RESPONSE_400_BYTES);
            };
            // u128 arithmetic: `size` can be up to 2^64-1 from a
            // hostile declaration; the sum must not wrap before the
            // cap comparison.
            if self.decoded.len() as u128 + u128::from(size) > max_body as u128 {
                return ChunkedAssembly::Reject(RESPONSE_413_BYTES);
            }
            let size = size as usize;
            pos = line_end + 2;
            if size == 0 {
                let trailer_start = pos;
                let mut trailers: Vec<(String, String)> = Vec::new();
                loop {
                    let Some(line_end) = find_crlf(accum, pos, MAX_TRAILER_BYTES) else {
                        return if accum.len() - trailer_start > MAX_TRAILER_BYTES {
                            ChunkedAssembly::Reject(RESPONSE_400_BYTES)
                        } else {
                            incomplete()
                        };
                    };
                    if line_end + 2 - trailer_start > MAX_TRAILER_BYTES {
                        return ChunkedAssembly::Reject(RESPONSE_400_BYTES);
                    }
                    if line_end == pos {
                        let raw_end = line_end + 2;
                        return ChunkedAssembly::Ready(ChunkedRequest {
                            raw_end,
                            body: std::mem::take(&mut self.decoded),
                            trailers,
                        });
                    }
                    // Trailer lines without a colon are ignored -
                    // interp `read_trailers_block` parity.
                    if let Ok(text) = std::str::from_utf8(&accum[pos..line_end])
                        && let Some((name, value)) = text.split_once(':')
                    {
                        trailers.push((name.trim().to_string(), value.trim().to_string()));
                    }
                    pos = line_end + 2;
                }
            }
            let data_end = pos + size;
            if accum.len() < data_end + 2 {
                return incomplete();
            }
            if &accum[data_end..data_end + 2] != b"\r\n" {
                return ChunkedAssembly::Reject(RESPONSE_400_BYTES);
            }
            self.decoded.extend_from_slice(&accum[pos..data_end]);
            self.next = data_end + 2;
        }
    }
}

/// What the bytes a connection has read hold of its next request's head.
enum HeadParse {
    /// A whole head and where it ends.
    Ready(Head, usize),
    /// Its last line has not arrived.
    Incomplete,
    /// A whole head no request can be read from.
    Refused,
}

/// Parses the head `buf` starts with into `request`, whose method, target and
/// headers are empty.
///
/// `request.headers` reads like the interp server's `Headers` map (lowercase
/// names, trimmed values, the last of equal names, sorted by name). The header
/// section must be UTF-8; the body may be arbitrary binary.
#[inline]
fn parse_head(buf: &[u8], request: &mut GosHttpRequest) -> HeadParse {
    let mut read = Head::default();
    let mut refused = false;
    let mut request_line = None;
    // A line ends at `\r\n`; a bare `\n` stays inside its line, so a line
    // start and its colon carry over past one. The framing headers are looked
    // for after a bare `\n` too, so no line can hide a body length from this
    // server that another one on the way would see.
    let (mut line_start, mut line_colon) = (0, None);
    let (mut piece_start, mut piece_colon) = (0, None);
    let mut delimiters = Delimiters::new(buf);
    while let Some(at) = delimiters.next() {
        if buf[at] == b':' {
            piece_colon = piece_colon.or(Some(at));
            continue;
        }
        if let Some(c) = piece_colon {
            let name = &buf[piece_start..c];
            let name = if piece_start == line_start {
                name
            } else {
                name.trim_ascii()
            };
            read.framing.line(name, &buf[c + 1..at]);
        }
        line_colon = line_colon.or(piece_colon);
        (piece_start, piece_colon) = (at + 1, None);
        if at == line_start || buf[at - 1] != b'\r' {
            continue;
        }
        let stop = at - 1;
        if stop == line_start && at > 1 {
            let end = at + 1;
            let head = &buf[..end];
            let text = if delimiters.wide {
                cold_path();
                std::str::from_utf8(head).ok()
            } else {
                // SAFETY: every chunk up to the end of the head is ASCII.
                Some(unsafe { std::str::from_utf8_unchecked(head) })
            };
            let (Some(line), Some(text)) = (request_line, text) else {
                return HeadParse::Refused;
            };
            if refused || read.framing.refused {
                return HeadParse::Refused;
            }
            let RequestLine { method, target } = line;
            request.method.push_str(&text[method.0..method.1]);
            request.url.push_str(&text[target.0..target.1]);
            request.headers.arrived(text);
            return HeadParse::Ready(read, end);
        }
        if line_start == 0 {
            request_line = RequestLine::read(&buf[..stop]);
            read.connection.http_1_0 = is_http_1_0(&buf[..stop]);
        } else if let Some(c) = line_colon
            && c > line_start
            && !is_blank(buf[line_start])
            && !is_blank(buf[c - 1])
        {
            let (name, value) = request.headers.arrive_line(buf, line_start, c, stop);
            read.connection.header(name, value);
        } else {
            // A folded line, one without a name, and a blank before the colon
            // can each hide a header from this server that a proxy reads.
            refused = true;
        }
        (line_start, line_colon) = (at + 1, None);
    }
    request.headers.clear();
    HeadParse::Incomplete
}

/// Whether `b` is whitespace that HTTP allows inside a line.
fn is_blank(b: u8) -> bool {
    matches!(b, b' ' | b'\t')
}

/// The length of `bytes` up to its first blank, or all of it without one.
fn run_before_blank(bytes: &[u8]) -> usize {
    // Eight bytes at a time: subtracting 0x21 sets the high bit of every ASCII
    // byte below it, which the blanks are. The lowest marked byte is always
    // such a byte; ones above it may be marked by its borrow.
    const LOW: u64 = 0x0101_0101_0101_0101;
    let mut at = 0;
    while let Some(chunk) = bytes[at..].first_chunk::<8>() {
        let word = u64::from_le_bytes(*chunk);
        let hits = word.wrapping_sub(LOW * 0x21) & !word & (LOW * 0x80);
        if hits != 0 {
            let hit = at + (hits.trailing_zeros() / 8) as usize;
            if is_blank(bytes[hit]) {
                return hit;
            }
            at = hit + 1;
        } else {
            at += 8;
        }
    }
    bytes[at..]
        .iter()
        .position(|b| is_blank(*b))
        .map_or(bytes.len(), |len| at + len)
}

/// Where a request line holds its method and its target.
#[derive(Clone, Copy)]
struct RequestLine {
    method: (usize, usize),
    target: (usize, usize),
}

impl RequestLine {
    /// Reads `METHOD SP TARGET SP VERSION`, whose parts are the runs between
    /// blanks. Answers `None` when the line has fewer than two parts.
    fn read(line: &[u8]) -> Option<Self> {
        let part = |from: usize| {
            let start = from + line[from..].iter().position(|b| !is_blank(*b))?;
            Some((start, start + run_before_blank(&line[start..])))
        };
        let method = part(0)?;
        let target = part(method.1)?;
        Some(Self { method, target })
    }
}

/// A header value is safe to write only if it carries no CR, LF, or
/// NUL - the bytes that would terminate the line and split the
/// response. Mirrors the interpreter server's gate.
fn is_valid_header_value(value: &str) -> bool {
    !value.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
}

/// A header name is safe only if it is a non-empty token with no
/// CR/LF/NUL and no framing characters (`:`, space).
fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && !name
            .bytes()
            .any(|b| b == b'\r' || b == b'\n' || b == 0 || b == b':' || b == b' ')
}

/// Default `Server` identity on every tier. It names the software and not its
/// version, which every client would otherwise be told.
pub const SERVER_HEADER: &str = "gossamer";

// The rendered `date` and `server` header lines and the second they name, per
// thread. An HTTP-date has one-second resolution, so every response inside a
// second carries the same one and the civil-time conversion runs once for all
// of them rather than once each.
thread_local! {
    static IDENTITY_HEADERS: std::cell::RefCell<(i64, String)> =
        const { std::cell::RefCell::new((i64::MIN, String::new())) };
}

/// The length of an HTTP-date's header line, which starts the identity headers.
const DATE_LINE_BYTES: usize = "date: Sun, 06 Nov 1994 08:49:37 GMT\r\n".len();

/// Appends the `date` and `server` header lines to `out`, or the one of them
/// that is asked for.
#[inline]
fn append_identity_headers(out: &mut Vec<u8>, date: bool, server: bool) {
    let secs = crate::platform::coarse_unix_secs();
    IDENTITY_HEADERS.with_borrow_mut(|(cached_secs, lines)| {
        if *cached_secs != secs {
            cold_path();
            *lines = format!(
                "date: {}\r\nserver: {SERVER_HEADER}\r\n",
                render_http_date(secs)
            );
            *cached_secs = secs;
        }
        let start = if date { 0 } else { DATE_LINE_BYTES };
        let end = if server { lines.len() } else { DATE_LINE_BYTES };
        if start < end {
            out.extend_from_slice(&lines.as_bytes()[start..end]);
        }
    });
}

/// A Unix second as an RFC 1123 / RFC 9110 HTTP-date
/// (`Sun, 06 Nov 1994 08:49:37 GMT`). Uses the same civil-time conversion as
/// `gos_rt_time_format_rfc3339`, so the rendering matches the interp tier's
/// `time::format_rfc1123_gmt` byte for byte.
fn render_http_date(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let is_leap = |yr: i64| (yr % 4 == 0 && yr % 100 != 0) || yr % 400 == 0;
    let year_days = |yr: i64| if is_leap(yr) { 366 } else { 365 };
    let mut year = 1970_i64;
    let mut remain = days;
    while remain >= year_days(year) {
        remain -= year_days(year);
        year += 1;
    }
    let dim = |m: i64, yr: i64| -> i64 {
        match m {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if is_leap(yr) => 29,
            2 => 28,
            _ => 30,
        }
    };
    let mut month = 1_i64;
    while remain >= dim(month, year) {
        remain -= dim(month, year);
        month += 1;
    }
    let day = remain + 1;
    let tod = secs.rem_euclid(86_400);
    let dow =
        ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"][((days + 4).rem_euclid(7)) as usize];
    let mo = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ][(month - 1) as usize];
    format!(
        "{dow}, {day:02} {mo} {year:04} {h:02}:{mi:02}:{s:02} GMT",
        h = tod / 3600,
        mi = (tod % 3600) / 60,
        s = tod % 60,
    )
}

/// Whether a request line names HTTP/1.0, whose connection persists only
/// when a response says so.
#[inline]
fn is_http_1_0(request_line: &[u8]) -> bool {
    const VERSION: &[u8] = b"HTTP/1.0";
    if request_line.ends_with(b"HTTP/1.1") {
        return false;
    }
    let line = request_line.trim_ascii_end();
    line.len() >= VERSION.len() && line[line.len() - VERSION.len()..].eq_ignore_ascii_case(VERSION)
}

/// Appends the status line of a response with `status`.
#[inline]
fn append_status_line(out: &mut Vec<u8>, status: i64) {
    if status == 200 {
        out.extend_from_slice(b"HTTP/1.1 200 OK\r\n");
        return;
    }
    out.extend_from_slice(b"HTTP/1.1 ");
    out.extend_from_slice(itoa::Buffer::new().format(status).as_bytes());
    out.extend_from_slice(b" ");
    out.extend_from_slice(status_reason(status).as_bytes());
    out.extend_from_slice(b"\r\n");
}

/// The headers a handler set itself, which the server then leaves to it.
#[derive(Default)]
struct GivenHeaders(u8);

impl GivenHeaders {
    const CONTENT_LENGTH: u8 = 1;
    const CONTENT_TYPE: u8 = 1 << 1;
    const DATE: u8 = 1 << 2;
    const SERVER: u8 = 1 << 3;
    const CONNECTION: u8 = 1 << 4;

    fn add(&mut self, header: u8) {
        self.0 |= header;
    }

    fn has(&self, header: u8) -> bool {
        self.0 & header != 0
    }
}

/// Appends the headers a handler set on its response, `bodiless` when the
/// response's status allows it no content, and says which of the server's own
/// they replace.
fn append_handler_headers(
    headers: &[(String, String)],
    bodiless: bool,
    out: &mut Vec<u8>,
    keep_alive: &mut bool,
) -> GivenHeaders {
    let mut given = GivenHeaders::default();
    for (k, v) in headers {
        // Never emit a header whose name or value carries a CR, LF, or
        // NUL - those bytes would split the response and let an attacker
        // inject headers or a body (HTTP response splitting). Drop the
        // malformed header rather than write it, matching the interp
        // server so untrusted input reflected into a header or cookie
        // cannot smuggle a new line onto the wire.
        if !is_valid_header_name(k) || !is_valid_header_value(v) {
            continue;
        }
        if bodiless
            && (k.eq_ignore_ascii_case("content-length") || k.eq_ignore_ascii_case("content-type"))
        {
            continue;
        }
        if k.eq_ignore_ascii_case("content-length") {
            given.add(GivenHeaders::CONTENT_LENGTH);
        }
        if k.eq_ignore_ascii_case("content-type") {
            given.add(GivenHeaders::CONTENT_TYPE);
        }
        if k.eq_ignore_ascii_case("date") {
            given.add(GivenHeaders::DATE);
        }
        if k.eq_ignore_ascii_case("server") {
            given.add(GivenHeaders::SERVER);
        }
        // A handler naming the connection decides it: the response carries
        // its header alone, and the connection ends with it when it says so.
        if k.eq_ignore_ascii_case("connection") {
            given.add(GivenHeaders::CONNECTION);
            *keep_alive &= !v.split(',').any(|t| t.trim().eq_ignore_ascii_case("close"));
        }
        // Canonical wire casing is lowercase on every tier: the
        // interp server writes through the lowercase-keyed
        // `Headers` map, so handler-given names normalize here.
        out.extend(k.as_bytes().iter().map(u8::to_ascii_lowercase));
        out.extend_from_slice(b": ");
        out.extend_from_slice(v.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    given
}

/// Writes `result`'s response payload (status + headers +
/// body) into `out` as raw HTTP/1.1 bytes. Returns false if
/// `result` doesn't carry a valid OK response.
///
/// # Safety
///
/// The `Ok` payload of `result` is null or a live `http::Response` handle.
#[inline]
pub(crate) unsafe fn extract_response_into(
    result: i128,
    out: &mut Vec<u8>,
    keep_alive: &mut bool,
    http_1_0: bool,
) -> bool {
    if super::result::gos_rt_result_disc(result) != 0 {
        return false;
    }
    let response_ptr = super::result::gos_rt_result_payload(result) as *const GosHttpResponse;
    if response_ptr.is_null() {
        return false;
    }
    // SAFETY: `response_ptr` is non-null (checked above), a live response per this `unsafe fn`'s
    // contract.
    let response = unsafe { &*response_ptr };
    // Streamed responses are handled by the h1 server's chunked
    // drain before this function is reached. Callers that buffer
    // (the h2c bridge) serve the empty `body` instead - release the
    // pending reader here so the upstream connection closes rather
    // than leaking in the registry, matching the interp tier.
    if response.stream_handle >= 0 {
        drop(super::http_client::stream_take_for_serve(
            response.stream_handle,
        ));
    }
    // Prefer the exact byte body when present: `body_bytes` is set
    // for byte-array bodies (`gos_rt_http_response_set_body_bytes`)
    // and client-lifted responses, and may legally contain NUL bytes
    // that the c-string `body` mirror truncates at.
    let body_bytes: &[u8] = match &response.body_bytes {
        Some(bytes) => bytes.as_slice(),
        None if response.body.is_null() => b"",
        // SAFETY: a live response's non-null `body` is the string it owns.
        None => unsafe { crate::c_abi::gos_str_arg_bytes(response.body.as_ptr()) },
    };
    // RFC 9110 §6.4.1: a 1xx or 204 response ends at its header section, so
    // it carries no Content-Length (§8.6) and no content to type.
    let bodiless = response.status < 200 || response.status == 204;
    let body_bytes = if bodiless { b"".as_slice() } else { body_bytes };
    append_status_line(out, response.status);
    let given = if response.headers.is_empty() {
        GivenHeaders::default()
    } else {
        append_handler_headers(&response.headers, bodiless, out, keep_alive)
    };
    // RFC 9110 origin-server headers, matching the interp tier: a Date
    // (unless the handler set one) and a Server identity.
    append_identity_headers(
        out,
        !given.has(GivenHeaders::DATE),
        !given.has(GivenHeaders::SERVER),
    );
    if !given.has(GivenHeaders::CONTENT_TYPE) && !bodiless {
        // Precedence: explicit header (above) > constructor-recorded
        // content type > the interp tier's default of text/plain.
        out.extend_from_slice(b"content-type: ");
        if response.content_type.is_empty() {
            out.extend_from_slice(b"text/plain; charset=utf-8");
        } else {
            out.extend_from_slice(response.content_type.as_bytes());
        }
        out.extend_from_slice(b"\r\n");
    }
    if !given.has(GivenHeaders::CONTENT_LENGTH) && !bodiless {
        out.extend_from_slice(b"content-length: ");
        out.extend_from_slice(itoa::Buffer::new().format(body_bytes.len()).as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    // An HTTP/1.1 connection persists by default, so only a close is
    // announced there; an HTTP/1.0 one persists only when the response says so.
    if !given.has(GivenHeaders::CONNECTION) {
        if !*keep_alive {
            out.extend_from_slice(b"connection: close\r\n");
        } else if http_1_0 {
            out.extend_from_slice(b"connection: keep-alive\r\n");
        }
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(body_bytes);
    true
}

/// Whether `result` holds a response that is written whole.
///
/// # Safety
///
/// `result` is a compiled handler's answer.
unsafe fn answers_plainly(result: i128) -> bool {
    super::result::gos_rt_result_disc(result) == 0
        && super::result::gos_rt_result_payload(result) != 0
        // SAFETY: this function's contract is the one the callee states.
        && unsafe { streamed_ok_handle(result) }.is_none()
}

/// Returns the stream-registry handle when `result` is an Ok
/// response built by `gos_rt_http_response_stream_new`
/// (`stream_handle >= 0`); `None` for buffered responses and errors.
///
/// # Safety
///
/// The `Ok` payload of `result` is null or a live `http::Response` handle.
unsafe fn streamed_ok_handle(result: i128) -> Option<i64> {
    if super::result::gos_rt_result_disc(result) != 0 {
        return None;
    }
    let response_ptr = super::result::gos_rt_result_payload(result) as *const GosHttpResponse;
    if response_ptr.is_null() {
        return None;
    }
    // SAFETY: `response_ptr` is non-null (checked above), a live response per this `unsafe fn`'s
    // contract.
    let handle = unsafe { (*response_ptr).stream_handle };
    (handle >= 0).then_some(handle)
}

/// Writes the head of a streamed response (status line + headers +
/// `Transfer-Encoding: chunked` + keep-alive) into `out`. Handler
/// headers are honored with the same content-type precedence as
/// `extract_response_into`; any handler-set `Content-Length` or
/// `Transfer-Encoding` is dropped - chunked framing is unconditional
/// and RFC 7230 §3.3.3 forbids carrying both.
///
/// # Safety
///
/// The `Ok` payload of `result` is null or a live `http::Response` handle.
unsafe fn extract_stream_head_into(result: i128, out: &mut Vec<u8>) {
    let response_ptr = super::result::gos_rt_result_payload(result) as *const GosHttpResponse;
    // SAFETY: the `Ok` payload is null or a live response (this `unsafe fn`'s contract).
    let Some(response) = (unsafe { response_ptr.as_ref() }) else {
        return;
    };
    append_status_line(out, response.status);
    let mut has_content_type = false;
    let mut has_date = false;
    let mut has_server = false;
    for (k, v) in &response.headers {
        // Drop CR/LF/NUL-bearing headers - see `extract_response_into`.
        if !is_valid_header_name(k) || !is_valid_header_value(v) {
            continue;
        }
        if k.eq_ignore_ascii_case("content-length") || k.eq_ignore_ascii_case("transfer-encoding") {
            continue;
        }
        if k.eq_ignore_ascii_case("content-type") {
            has_content_type = true;
        }
        if k.eq_ignore_ascii_case("date") {
            has_date = true;
        }
        if k.eq_ignore_ascii_case("server") {
            has_server = true;
        }
        // Lowercase wire casing - same rule as `extract_response_into`.
        out.extend(k.as_bytes().iter().map(u8::to_ascii_lowercase));
        out.extend_from_slice(b": ");
        out.extend_from_slice(v.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    append_identity_headers(out, !has_date, !has_server);
    if !has_content_type {
        out.extend_from_slice(b"content-type: ");
        if response.content_type.is_empty() {
            out.extend_from_slice(b"text/plain; charset=utf-8");
        } else {
            out.extend_from_slice(response.content_type.as_bytes());
        }
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"transfer-encoding: chunked\r\n\r\n");
}

/// Drains the pending stream for `handle` to `conn` as chunked
/// frames of at most 8 KiB (`{len:x}\r\n{bytes}\r\n`), ending with
/// the `0\r\n\r\n` terminal frame on clean EOF. Returns `false` on
/// any failure - the caller closes the connection without the
/// terminal frame so the client sees the truncation. A handle that
/// was already served (or never registered) drains as an empty
/// chunked body, matching the interp tier.
// Must not be inlined: the caller's frame stays on the stack for as long as a
// handler runs, and would hold this buffer for every request.
#[inline(never)]
fn drain_stream_chunked<C: HttpIo>(conn: &mut C, handle: i64) -> bool {
    let Some(arc) = super::http_client::stream_take_for_serve(handle) else {
        return conn.write_all(b"0\r\n\r\n").is_ok();
    };
    let mut reader = arc.lock();
    let mut buf = [0u8; 8192];
    loop {
        match std::io::Read::read(&mut *reader, &mut buf) {
            Ok(0) => return conn.write_all(b"0\r\n\r\n").is_ok(),
            Ok(n) => {
                let mut frame = Vec::with_capacity(n + 16);
                frame.extend_from_slice(format!("{n:x}\r\n").as_bytes());
                frame.extend_from_slice(&buf[..n]);
                frame.extend_from_slice(b"\r\n");
                if conn.write_all(&frame).is_err() {
                    return false;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
}

/// Reason phrase for the status line: the registered one, or empty for a
/// code with none, which RFC 9112 permits.
fn status_reason(status: i64) -> &'static str {
    u16::try_from(status)
        .ok()
        .and_then(crate::http_status::reason_phrase)
        .unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;

    #[cfg(not(tsan))]
    fn scheduler_wait_timeout() -> std::time::Duration {
        std::time::Duration::from_secs(2)
    }

    #[cfg(tsan)]
    fn scheduler_wait_timeout() -> std::time::Duration {
        // TSan instrumentation substantially slows the scheduler and netpoll
        // wake paths these tests exercise.
        std::time::Duration::from_secs(20)
    }

    /// In-memory `HttpIo` for driving `handle_http_conn` in tests:
    /// serves `input` to `read`, records every `write_all` in `written`.
    struct MockConn {
        input: std::io::Cursor<Vec<u8>>,
        written: Vec<u8>,
    }

    impl HttpIo for MockConn {
        fn read_into(&mut self, into: &mut Vec<u8>) -> std::io::Result<usize> {
            append_read(&mut self.input, into)
        }
        fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
            self.written.extend_from_slice(buf);
            Ok(())
        }
    }

    /// Appends one read of at most 8 KiB to `into`.
    fn append_read(from: &mut impl std::io::Read, into: &mut Vec<u8>) -> std::io::Result<usize> {
        let mut buf = [0u8; 8192];
        let n = from.read(&mut buf)?;
        into.extend_from_slice(&buf[..n]);
        Ok(n)
    }

    struct DisconnectingConn {
        input: std::io::Cursor<Vec<u8>>,
    }

    impl HttpIo for DisconnectingConn {
        fn read_into(&mut self, into: &mut Vec<u8>) -> std::io::Result<usize> {
            append_read(&mut self.input, into)
        }
        fn write_all(&mut self, _buf: &[u8]) -> std::io::Result<()> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "peer closed connection",
            ))
        }
    }

    unsafe extern "C-unwind" fn unbalanced_arena_handler(
        _env: *mut u8,
        _req: *mut GosHttpRequest,
    ) -> i128 {
        crate::c_abi::rc::gos_rt_arena_push();
        let ptr = crate::c_abi::gc::gos_rt_gc_alloc(64);
        assert!(ptr.is_null() || crate::c_abi::rc::in_region_arena(ptr));
        let response =
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe { gos_rt_http_response_text_new(200, crate::c_abi::string::test_gos_str("ok")) };
        super::super::result::pack_result(0, response as i64)
    }

    unsafe extern "C-unwind" fn suspended_arena_handler(
        env: *mut u8,
        _req: *mut GosHttpRequest,
    ) -> i128 {
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let resumed = unsafe { &*(env.cast::<std::sync::atomic::AtomicUsize>()) };
        crate::c_abi::rc::gos_rt_arena_push();
        let ptr = crate::c_abi::gc::gos_rt_gc_alloc(64);
        if !ptr.is_null() {
            assert!(crate::c_abi::rc::in_region_arena(ptr));
        }
        resumed.store(1, Ordering::Release);
        crate::sched_global::sleep_until(
            crate::platform::Instant::now() + std::time::Duration::from_millis(5),
        );
        resumed.store(
            usize::from(crate::c_abi::rc::region_is_active()) + 1,
            Ordering::Release,
        );
        let response =
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe { gos_rt_http_response_text_new(200, crate::c_abi::string::test_gos_str("ok")) };
        super::super::result::pack_result(0, response as i64)
    }

    #[test]
    #[cfg_attr(miri, ignore)] // arena uses mmap with non-RW protections; Miri can't model it
    fn disconnect_after_handler_cleans_unbalanced_request_arena() {
        let mut conn = DisconnectingConn {
            input: std::io::Cursor::new(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n".to_vec()),
        };
        // SAFETY: the handler is a Rust fn of the handler signature and
        // reads no environment.
        unsafe {
            handle_http_conn(
                &mut conn,
                0,
                (unbalanced_arena_handler as HandlerFn) as usize,
            );
        }
        assert!(
            !crate::c_abi::rc::region_is_active(),
            "connection shutdown must release a handler-owned arena"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore)] // scheduler goroutines use mmap-backed stacks
    fn suspended_handler_retains_its_arena_until_response_completion() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;
        use std::sync::mpsc;

        let resumed = Arc::new(AtomicUsize::new(0));
        let env = Arc::as_ptr(&resumed) as usize;
        let (done_tx, done_rx) = mpsc::channel();
        assert!(
            crate::sched_global::try_spawn(Box::new(move || {
                let mut conn = MockConn {
                    input: std::io::Cursor::new(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n".to_vec()),
                    written: Vec::new(),
                };
                // SAFETY: the handler is a Rust fn of the handler signature,
                // and `env` is the live environment made for it above.
                unsafe {
                    handle_http_conn(
                        &mut conn,
                        env,
                        (suspended_arena_handler as HandlerFn) as usize,
                    );
                }
                done_tx.send(()).expect("test receiver remains live");
            }))
            .is_some()
        );
        done_rx
            .recv_timeout(scheduler_wait_timeout())
            .expect("suspended handler must resume and finish");
        assert_eq!(
            resumed.load(Ordering::Acquire),
            2,
            "the handler arena must survive its scheduler suspension"
        );
    }

    #[test]
    fn oversized_request_head_is_rejected_with_431() {
        // A request line followed by 16 KiB of header bytes with no
        // terminating CRLFCRLF: the head cap must fire and reply 431
        // before the accumulator can grow without limit. The request
        // never completes, so the (null) handler address is never used.
        let mut raw = b"GET / HTTP/1.1\r\n".to_vec();
        raw.extend(std::iter::repeat_n(b'X', 16 * 1024));
        let mut conn = MockConn {
            input: std::io::Cursor::new(raw),
            written: Vec::new(),
        };
        // SAFETY: the oversized header is refused before dispatch, so no
        // handler is reached.
        unsafe { handle_http_conn(&mut conn, 0, 0) };
        let resp = String::from_utf8_lossy(&conn.written);
        assert!(
            resp.starts_with("HTTP/1.1 431"),
            "expected 431 for oversized head, got: {resp}"
        );
    }

    fn rendered(result: i128) -> String {
        let mut out = Vec::new();
        // SAFETY: every caller passes a carrier around a live response.
        assert!(unsafe { extract_response_into(result, &mut out, &mut true, false) });
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { drop_handler_result(result) };
        String::from_utf8_lossy(&out).to_ascii_lowercase()
    }

    #[test]
    fn text_response_renders_text_plain_content_type() {
        let resp =
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe { gos_rt_http_response_text_new(200, crate::c_abi::string::test_gos_str("ok")) };
        let result = super::super::result::pack_result(0, resp as i64);
        let bytes = rendered(result);
        assert!(
            bytes.contains("content-type: text/plain; charset=utf-8"),
            "rendered response: {bytes}"
        );
        assert!(bytes.ends_with("ok"), "rendered response: {bytes}");
    }

    #[test]
    fn nul_embedded_byte_body_serves_full_bytes_with_correct_length() {
        // A byte-array body may contain NUL bytes; the writer must
        // serve `body_bytes` in full instead of the c-string mirror
        // (which stops at the first NUL).
        let resp =
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe { gos_rt_http_response_text_new(200, crate::c_abi::string::test_gos_str("A")) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { (*resp).body_bytes = Some(vec![0x41, 0x00, 0x42, 0x00, 0x43]) };
        let result = super::super::result::pack_result(0, resp as i64);
        let mut out = Vec::new();
        // SAFETY: `result` carries the live response built above.
        assert!(unsafe { extract_response_into(result, &mut out, &mut true, false) });
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { drop_handler_result(result) };
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(
            text.contains("content-length: 5"),
            "rendered response: {text:?}"
        );
        assert!(
            out.ends_with(&[0x41, 0x00, 0x42, 0x00, 0x43]),
            "rendered response: {out:?}"
        );
    }

    #[test]
    fn handler_header_names_render_lowercase_on_the_wire() {
        // Wire casing is canonical-lowercase on every tier; a
        // handler-supplied mixed-case name must normalize.
        let resp =
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe { gos_rt_http_response_text_new(200, crate::c_abi::string::test_gos_str("ok")) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe {
            (*resp)
                .headers
                .push(("X-Mixed-Case".to_string(), "Value-Kept".to_string()));
        }
        let result = super::super::result::pack_result(0, resp as i64);
        let mut out = Vec::new();
        // SAFETY: `result` carries the live response built above.
        assert!(unsafe { extract_response_into(result, &mut out, &mut true, false) });
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { drop_handler_result(result) };
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(
            text.contains("x-mixed-case: Value-Kept"),
            "rendered response: {text:?}"
        );
        assert!(
            !text.contains("X-Mixed-Case"),
            "mixed-case name must not reach the wire: {text:?}"
        );
    }

    #[test]
    fn json_response_renders_application_json_content_type() {
        let resp =
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe { gos_rt_http_response_json_new(200, crate::c_abi::string::test_gos_str("{}")) };
        let result = super::super::result::pack_result(0, resp as i64);
        let bytes = rendered(result);
        assert!(
            bytes.contains("content-type: application/json"),
            "rendered response: {bytes}"
        );
    }

    #[test]
    fn explicit_content_type_header_wins_over_constructor_default() {
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let resp = unsafe {
            gos_rt_http_response_text_new(200, crate::c_abi::string::test_gos_str("<p>hi</p>"))
        };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe {
            (*resp)
                .headers
                .push(("Content-Type".to_string(), "text/html".to_string()));
        }
        let result = super::super::result::pack_result(0, resp as i64);
        let bytes = rendered(result);
        assert!(
            bytes.contains("content-type: text/html"),
            "rendered response: {bytes}"
        );
        assert!(
            !bytes.contains("text/plain"),
            "constructor default must not also render: {bytes}"
        );
    }

    #[test]
    fn empty_content_type_falls_back_to_text_plain() {
        let resp =
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe { gos_rt_http_response_text_new(200, crate::c_abi::string::test_gos_str("ok")) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { (*resp).content_type = std::borrow::Cow::Borrowed("") };
        let result = super::super::result::pack_result(0, resp as i64);
        let bytes = rendered(result);
        assert!(
            bytes.contains("content-type: text/plain; charset=utf-8"),
            "rendered response: {bytes}"
        );
    }

    #[test]
    fn content_length_scans_header_section_case_insensitively() {
        assert_eq!(
            content_length(b"POST / HTTP/1.1\r\ncOnTeNt-LeNgTh: 42\r\n\r\n"),
            42
        );
        assert_eq!(content_length(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n"), 0);
    }

    #[test]
    fn hostile_content_length_is_rejected_before_req_end_arithmetic() {
        let huge =
            content_length(b"POST / HTTP/1.1\r\nContent-Length: 18446744073709551615\r\n\r\n");
        assert_eq!(huge, usize::MAX);
        assert!(huge > MAX_REQUEST_BODY_BYTES);
        let modest = content_length(b"POST / HTTP/1.1\r\nContent-Length: 4096\r\n\r\n");
        assert!(modest <= MAX_REQUEST_BODY_BYTES);
    }

    #[test]
    fn raw_body_resolves_h1_lazy_buffer_past_header_section() {
        let mut raw: Vec<u8> = b"POST /upload HTTP/1.1\r\nContent-Length: 4\r\n\r\n".to_vec();
        let header_end = raw.len();
        let payload = [0x68u8, 0xFF, 0x00, 0x69];
        raw.extend_from_slice(&payload);

        let mut request = GosHttpRequest {
            method: String::new(),
            url: String::new(),
            path_text: crate::c_abi::http_client::PathText::default(),
            headers: super::super::http_headers::HeaderBag::default(),
            body: Vec::new(),
            body_offset: 0,
            params: Vec::new(),
            values: Vec::new(),
            agent: None,
            peer: String::new(),
            context_site: None,
            upgrade: None,
            context: 0,
        };
        assert!(parse_request_into(&raw, header_end, &mut request));
        assert_eq!(request.method, "POST");
        assert_eq!(request.url, "/upload");

        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let v = unsafe { gos_rt_http_request_raw_body(std::ptr::from_ref(&request)) };
        assert!(!v.is_null());
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let vec_ref = unsafe { &*v };
        assert_eq!(vec_ref.len, 4);
        assert_eq!(vec_ref.elem_bytes, 1);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let got = unsafe { std::slice::from_raw_parts(vec_ref.ptr.as_ptr(), 4) };
        assert_eq!(got, &[0x68, 0xFF, 0x00, 0x69]);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { super::super::map::gos_rt_vec_free(v) };

        // The lossy `body` accessor resolves the same region: its
        // c-string keeps the bytes up to the embedded NUL.
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let s = unsafe { gos_rt_http_request_body_str(std::ptr::from_ref(&request)) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        assert_eq!(unsafe { CStr::from_ptr(s) }.to_bytes(), &[0x68, 0xFF]);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::string::gos_rt_str_free(s) };
    }

    #[test]
    fn a_head_line_ends_at_its_crlf_and_not_at_a_bare_newline() {
        let mut request = crate::c_abi::http_client::empty_request();
        let raw = b"GET /p HTTP/1.1\r\nA: 1\nB: 2\r\nC:  3 \r\n\r\nbody";
        assert!(parse_request_into(raw, raw.len() - 4, &mut request));
        assert_eq!(request.method, "GET");
        assert_eq!(request.url, "/p");
        assert_eq!(
            request.headers.to_pairs(),
            vec![
                ("a".to_string(), "1\nB: 2".to_string()),
                ("c".to_string(), "3".to_string())
            ]
        );
        assert_eq!(request.body, b"body");
        let mut open = crate::c_abi::http_client::empty_request();
        let unfinished = b"GET / HTTP/1.1\r\nX: y";
        assert!(matches!(
            parse_head(unfinished, &mut open),
            HeadParse::Incomplete
        ));
        assert!(open.headers.is_empty());
    }

    #[test]
    fn parse_request_into_populates_normalized_headers() {
        let raw: &[u8] =
            b"GET /x HTTP/1.1\r\nHost: h\r\nX-Dup: first\r\nAccept: */*\r\nx-dup:  second \r\n\r\n";
        let header_end = raw.len();
        let mut request = GosHttpRequest {
            method: String::new(),
            url: String::new(),
            path_text: crate::c_abi::http_client::PathText::default(),
            headers: super::super::http_headers::HeaderBag::default(),
            body: Vec::new(),
            body_offset: 0,
            params: Vec::new(),
            values: Vec::new(),
            agent: None,
            peer: String::new(),
            context_site: None,
            upgrade: None,
            context: 0,
        };
        assert!(parse_request_into(raw, header_end, &mut request));
        // Interp `Headers` map view: lowercase names, trimmed
        // values, last-wins dedupe, sorted by name.
        assert_eq!(
            request.headers.to_pairs(),
            vec![
                ("accept".to_string(), "*/*".to_string()),
                ("host".to_string(), "h".to_string()),
                ("x-dup".to_string(), "second".to_string()),
            ]
        );
    }

    #[test]
    fn parse_request_into_merges_chunked_trailers_into_headers() {
        let mut raw = chunked_head();
        let header_end = raw.len();
        raw.extend_from_slice(b"3\r\nabc\r\n0\r\nX-Trailer: tval\r\n\r\n");
        let ChunkedAssembly::Ready(c) =
            assemble_chunked_request(&raw, header_end, &ServerLimits::default())
        else {
            panic!("complete frame must assemble");
        };
        let mut request = fresh_request();
        parse_chunked_into(&raw, header_end, &c, &mut request);
        assert_eq!(
            request.headers.get("x-trailer"),
            Some("tval"),
            "trailer promoted with interp lowercase semantics: {:?}",
            request.headers
        );
    }

    #[test]
    #[cfg_attr(miri, ignore)] // network round-trip: Miri has no socket syscalls
    fn streamed_response_drains_chunked_frames_to_loopback() {
        use std::io::Read;

        // > 8 KiB so the drain emits two data frames + terminal.
        let payload: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let reader: super::http_client::StreamReader =
            std::io::BufReader::new(Box::new(std::io::Cursor::new(payload.clone()))
                as Box<dyn std::io::Read + Send + Sync>);
        let handle = super::http_client::stream_registry_register(reader);
        let blob = [handle, 200i64, 0i64];
        let ct = std::ffi::CString::new("application/octet-stream").unwrap();
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let resp = unsafe {
            gos_rt_http_response_stream_new(
                201,
                crate::c_abi::string::test_gos_ptr(&ct),
                blob.as_ptr(),
            )
        };
        let result = super::super::result::pack_result(0, resp as i64);
        // SAFETY: `result` carries the live response built above.
        assert_eq!(unsafe { streamed_ok_handle(result) }, Some(handle));

        let mut head = Vec::new();
        // SAFETY: `result` carries the live response built above.
        unsafe { extract_stream_head_into(result, &mut head) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { drop_handler_result(result) };
        let head_text = String::from_utf8_lossy(&head).to_ascii_lowercase();
        assert!(head_text.starts_with("http/1.1 201"), "head: {head_text}");
        assert!(head_text.contains("transfer-encoding: chunked"));
        assert!(head_text.contains("content-type: application/octet-stream"));
        assert!(
            !head_text.contains("content-length"),
            "chunked head must not carry Content-Length: {head_text}"
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = std::thread::spawn(move || {
            let mut sock = std::net::TcpStream::connect(addr).unwrap();
            let mut raw = Vec::new();
            sock.read_to_end(&mut raw).unwrap();
            raw
        });
        let (server_side, _) = listener.accept().unwrap();
        let mut conn = HttpConn::wrap(server_side).expect("wrap");
        assert!(drain_stream_chunked(&mut conn, handle), "clean drain");
        drop(conn);

        let raw = client.join().unwrap();
        let mut expected = Vec::new();
        expected.extend_from_slice(b"2000\r\n");
        expected.extend_from_slice(&payload[..8192]);
        expected.extend_from_slice(b"\r\n");
        expected.extend_from_slice(format!("{:x}\r\n", payload.len() - 8192).as_bytes());
        expected.extend_from_slice(&payload[8192..]);
        expected.extend_from_slice(b"\r\n0\r\n\r\n");
        assert_eq!(raw, expected, "exact chunked framing with terminal frame");

        // The handle was taken at serve time - a second drain answers
        // only the terminal frame (empty chunked body).
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = std::thread::spawn(move || {
            let mut sock = std::net::TcpStream::connect(addr).unwrap();
            let mut raw = Vec::new();
            sock.read_to_end(&mut raw).unwrap();
            raw
        });
        let (server_side, _) = listener.accept().unwrap();
        let mut conn = HttpConn::wrap(server_side).expect("wrap");
        assert!(drain_stream_chunked(&mut conn, handle));
        drop(conn);
        assert_eq!(client.join().unwrap(), b"0\r\n\r\n");
    }

    /// Reader that yields one chunk and then fails, modelling an
    /// upstream connection dying mid-proxy.
    struct FailAfterFirstRead {
        first: Option<Vec<u8>>,
    }

    impl std::io::Read for FailAfterFirstRead {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            match self.first.take() {
                Some(bytes) => {
                    buf[..bytes.len()].copy_from_slice(&bytes);
                    Ok(bytes.len())
                }
                None => Err(std::io::Error::other("upstream died")),
            }
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)] // network round-trip: Miri has no socket syscalls
    fn streamed_response_mid_stream_error_closes_without_terminal_frame() {
        use std::io::Read;

        let reader: super::http_client::StreamReader =
            std::io::BufReader::new(Box::new(FailAfterFirstRead {
                first: Some(b"partial".to_vec()),
            }) as Box<dyn std::io::Read + Send + Sync>);
        let handle = super::http_client::stream_registry_register(reader);
        super::http_client::stream_consume_for_response(handle);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = std::thread::spawn(move || {
            let mut sock = std::net::TcpStream::connect(addr).unwrap();
            let mut raw = Vec::new();
            sock.read_to_end(&mut raw).unwrap();
            raw
        });
        let (server_side, _) = listener.accept().unwrap();
        let mut conn = HttpConn::wrap(server_side).expect("wrap");
        assert!(
            !drain_stream_chunked(&mut conn, handle),
            "mid-stream read error must report failure so the caller closes"
        );
        drop(conn);

        let raw = client.join().unwrap();
        assert_eq!(
            raw, b"7\r\npartial\r\n",
            "the delivered frame reaches the wire; no terminal frame follows"
        );
    }

    fn fresh_request() -> GosHttpRequest {
        GosHttpRequest {
            method: String::new(),
            url: String::new(),
            path_text: crate::c_abi::http_client::PathText::default(),
            headers: super::super::http_headers::HeaderBag::default(),
            body: Vec::new(),
            body_offset: 0,
            params: Vec::new(),
            values: Vec::new(),
            agent: None,
            peer: String::new(),
            context_site: None,
            upgrade: None,
            context: 0,
        }
    }

    fn chunked_head() -> Vec<u8> {
        b"POST /up HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec()
    }

    #[test]
    fn transfer_encoding_detection_matches_interp_semantics() {
        assert!(is_chunked(
            b"POST / HTTP/1.1\r\nTransfer-Encoding: Chunked\r\n\r\n"
        ));
        assert!(is_chunked(
            b"POST / HTTP/1.1\r\ntransfer-encoding:chunked\r\n\r\n"
        ));
        assert!(!is_chunked(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n"));
    }

    #[test]
    fn chunked_assembly_round_trips_binary_chunks() {
        let mut raw = chunked_head();
        let header_end = raw.len();
        raw.extend_from_slice(b"4\r\n");
        raw.extend_from_slice(&[0x00, 0xFF, 0x68, 0x69]);
        raw.extend_from_slice(b"\r\n2\r\n");
        raw.extend_from_slice(&[0xFE, 0x00]);
        raw.extend_from_slice(b"\r\n0\r\n\r\n");

        let ChunkedAssembly::Ready(c) =
            assemble_chunked_request(&raw, header_end, &ServerLimits::default())
        else {
            panic!("complete frame must assemble");
        };
        assert_eq!(c.raw_end, raw.len());

        let mut request = fresh_request();
        parse_chunked_into(&raw, header_end, &c, &mut request);
        assert_eq!(request.method, "POST");
        assert_eq!(request.url, "/up");
        assert_eq!(
            &request.body[request.body_offset..],
            &[0x00, 0xFF, 0x68, 0x69, 0xFE, 0x00],
            "body accessors must see the de-chunked binary payload"
        );
    }

    /// Reads `raw`, whose head ends at `header_end`, as the server does.
    fn parse_request_into(raw: &[u8], header_end: usize, request: &mut GosHttpRequest) -> bool {
        let HeadParse::Ready(_, end) = parse_head(raw, request) else {
            return false;
        };
        assert_eq!(end, header_end);
        request.body.extend_from_slice(&raw[header_end..]);
        true
    }

    /// Reads the head `raw[..header_end]` and the body and trailers of
    /// `chunked` as the server does.
    fn parse_chunked_into(
        raw: &[u8],
        header_end: usize,
        chunked: &ChunkedRequest,
        request: &mut GosHttpRequest,
    ) -> Head {
        let HeadParse::Ready(mut head, end) = parse_head(raw, request) else {
            panic!("a well-formed head");
        };
        assert_eq!(end, header_end);
        chunked.join_trailers(&mut head, request);
        request.body.extend_from_slice(&chunked.body);
        head
    }

    fn head_of(head: &[u8]) -> Head {
        match parse_head(head, &mut crate::c_abi::http_client::empty_request()) {
            HeadParse::Ready(read, _) => read,
            HeadParse::Incomplete | HeadParse::Refused => panic!("a well-formed head"),
        }
    }

    fn is_refused(head: &[u8]) -> bool {
        let request = &mut crate::c_abi::http_client::empty_request();
        matches!(parse_head(head, request), HeadParse::Refused)
    }

    fn content_length(head: &[u8]) -> usize {
        head_of(head).framing.content_length.unwrap_or(0)
    }

    fn is_chunked(head: &[u8]) -> bool {
        head_of(head).framing.chunked
    }

    /// The outcome of decoding a chunked frame all of whose bytes are in `raw`.
    fn assemble_chunked_request(
        raw: &[u8],
        header_end: usize,
        limits: &ServerLimits,
    ) -> ChunkedAssembly {
        ChunkedBody::new(header_end).advance(raw, header_end, limits)
    }

    #[test]
    fn a_chunked_body_decodes_the_same_however_it_arrives() {
        let head = b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n";
        let mut raw = head.to_vec();
        let mut body = Vec::new();
        for (index, size) in [1usize, 700, 16, 3000].into_iter().enumerate() {
            let data = vec![b'a' + index as u8; size];
            raw.extend_from_slice(format!("{size:x};ext=1\r\n").as_bytes());
            raw.extend_from_slice(&data);
            raw.extend_from_slice(b"\r\n");
            body.extend_from_slice(&data);
        }
        raw.extend_from_slice(b"0\r\nX-Sum: 7\r\n\r\n");
        let frame_end = raw.len();
        raw.extend_from_slice(b"GET / HTTP/1.1\r\n");
        for step in [1, 7, 512, raw.len()] {
            let mut decoder = ChunkedBody::new(head.len());
            let mut arrived = head.len();
            let decoded = loop {
                arrived = (arrived + step).min(raw.len());
                match decoder.advance(&raw[..arrived], head.len(), &ServerLimits::default()) {
                    ChunkedAssembly::Incomplete => assert!(arrived < frame_end),
                    ChunkedAssembly::Ready(decoded) => break decoded,
                    ChunkedAssembly::Reject(_) => panic!("a well-formed frame is refused"),
                }
            };
            assert_eq!(decoded.raw_end, frame_end);
            assert_eq!(decoded.body.as_slice(), body.as_slice());
        }
    }

    #[test]
    fn framing_reads_the_headers_that_describe_the_body() {
        let head = b"POST /a:b HTTP/1.1\r\nExpect: 100-Continue\r\nContent-Length: 12\r\n\
            content-length: 12\r\n\r\n";
        assert_eq!(
            head_of(head).framing,
            Framing {
                expects: Some(true),
                chunked: false,
                content_length: Some(12),
                refused: false,
            }
        );
        assert_eq!(
            head_of(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").framing,
            Framing::default()
        );
    }

    #[test]
    fn chunked_assembly_incomplete_until_terminal_then_exact_boundary() {
        let mut raw = chunked_head();
        let header_end = raw.len();
        raw.extend_from_slice(b"4\r\nWiki\r\n5\r\npedia\r\n0\r\nX-T: v\r\n\r\n");
        let frame_end = raw.len();

        for cut in header_end..frame_end {
            assert!(
                matches!(
                    assemble_chunked_request(&raw[..cut], header_end, &ServerLimits::default()),
                    ChunkedAssembly::Incomplete
                ),
                "prefix of {cut} bytes must be Incomplete"
            );
        }

        // Pipelined bytes after the frame must not move the boundary.
        raw.extend_from_slice(b"GET /next HTTP/1.1\r\nHost: x\r\n\r\n");
        let ChunkedAssembly::Ready(c) =
            assemble_chunked_request(&raw, header_end, &ServerLimits::default())
        else {
            panic!("complete frame must assemble");
        };
        assert_eq!(
            c.raw_end, frame_end,
            "raw_end must stop at the frame boundary"
        );
    }

    #[test]
    fn trailers_join_the_headers_of_a_chunked_request() {
        let mut raw = chunked_head();
        let header_end = raw.len();
        raw.extend_from_slice(
            b"3\r\nabc\r\n0\r\nX-Trailer: tval\r\nbogus-no-colon\r\nConnection: close\r\n\r\n",
        );

        let ChunkedAssembly::Ready(c) =
            assemble_chunked_request(&raw, header_end, &ServerLimits::default())
        else {
            panic!("complete frame must assemble");
        };
        let mut request = fresh_request();
        let head = parse_chunked_into(&raw, header_end, &c, &mut request);
        assert_eq!(request.headers.get("x-trailer"), Some("tval"));
        assert_eq!(request.headers.get("transfer-encoding"), Some("chunked"));
        assert_eq!(request.body, b"abc");
        assert!(head.connection.ends());
    }

    #[test]
    fn the_last_connection_header_and_the_version_decide_persistence() {
        let ends = |head: &[u8]| head_of(head).connection.ends();
        assert!(!ends(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n"));
        assert!(ends(
            b"GET / HTTP/1.1\r\nCONNECTION: Upgrade, Close\r\n\r\n"
        ));
        assert!(!ends(
            b"GET / HTTP/1.1\r\nConnection: close\r\nconnection: keep-alive\r\n\r\n"
        ));
        assert!(ends(b"GET / HTTP/1.0\r\nHost: x\r\n\r\n"));
        assert!(!ends(b"GET / HTTP/1.0\r\nConnection: Keep-Alive\r\n\r\n"));
    }

    #[test]
    fn a_body_length_after_a_bare_newline_still_counts() {
        let head = b"POST / HTTP/1.1\r\nX: a\nContent-Length: 5\r\n\r\n";
        assert_eq!(content_length(head), 5);
    }

    #[test]
    fn chunked_assembly_rejects_malformed_size_line() {
        let mut raw = chunked_head();
        let header_end = raw.len();
        raw.extend_from_slice(b"zz\r\nWiki\r\n0\r\n\r\n");
        let ChunkedAssembly::Reject(resp) =
            assemble_chunked_request(&raw, header_end, &ServerLimits::default())
        else {
            panic!("bad hex size must be rejected");
        };
        assert_eq!(resp, RESPONSE_400_BYTES);

        // Missing CRLF after the chunk data is framing corruption.
        let mut raw = chunked_head();
        let header_end = raw.len();
        raw.extend_from_slice(b"4\r\nWikiXX0\r\n\r\n");
        let ChunkedAssembly::Reject(resp) =
            assemble_chunked_request(&raw, header_end, &ServerLimits::default())
        else {
            panic!("missing data CRLF must be rejected");
        };
        assert_eq!(resp, RESPONSE_400_BYTES);
    }

    #[test]
    fn chunked_assembly_rejects_declared_oversize_before_data_arrives() {
        let mut raw = chunked_head();
        let header_end = raw.len();
        raw.extend_from_slice(format!("{:x}\r\n", MAX_REQUEST_BODY_BYTES + 1).as_bytes());
        let ChunkedAssembly::Reject(resp) =
            assemble_chunked_request(&raw, header_end, &ServerLimits::default())
        else {
            panic!("hostile declared size must be rejected from the size line alone");
        };
        assert_eq!(resp, RESPONSE_413_BYTES);
    }

    #[test]
    fn chunked_assembly_rejects_cumulative_body_over_cap() {
        let mut raw = chunked_head();
        let header_end = raw.len();
        let chunk = vec![b'a'; 64 * 1024];
        for _ in 0..17 {
            raw.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
            raw.extend_from_slice(&chunk);
            raw.extend_from_slice(b"\r\n");
        }
        raw.extend_from_slice(b"0\r\n\r\n");
        assert!(17 * chunk.len() > MAX_REQUEST_BODY_BYTES);
        let ChunkedAssembly::Reject(resp) =
            assemble_chunked_request(&raw, header_end, &ServerLimits::default())
        else {
            panic!("cumulative de-chunked size past the cap must be rejected");
        };
        assert_eq!(resp, RESPONSE_413_BYTES);
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "2 MiB raw-framing stress is prohibitively slow under the MIR interpreter; native and ASan run it"
    )]
    fn chunked_assembly_rejects_runaway_raw_framing() {
        // Endless 1-byte chunks with no terminal frame: the decoded
        // size stays under the cap, but the raw frame keeps growing
        // - the raw cap must stop it while still Incomplete.
        let mut raw = chunked_head();
        let header_end = raw.len();
        while raw.len() - header_end <= ServerLimits::default().max_chunked_raw_bytes() {
            raw.extend_from_slice(b"1\r\nA\r\n");
        }
        let ChunkedAssembly::Reject(resp) =
            assemble_chunked_request(&raw, header_end, &ServerLimits::default())
        else {
            panic!("unterminated chunk stream past the raw cap must be rejected");
        };
        assert_eq!(resp, RESPONSE_413_BYTES);
    }

    /// Echo handler used by the loopback tests: renders the body
    /// length, the body text, and the `X-Trailer` header value so
    /// assertions can see exactly what the handler observed.
    unsafe extern "C-unwind" fn echo_handler(_env: *mut u8, req: *mut GosHttpRequest) -> i128 {
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let request = unsafe { &*req };
        let body = &request.body[request.body_offset.min(request.body.len())..];
        let trailer = request.headers.get("x-trailer").unwrap_or_default();
        let text = format!(
            "len={};body={};trailer={}",
            body.len(),
            String::from_utf8_lossy(body),
            trailer
        );
        let c = std::ffi::CString::new(text).unwrap();
        let resp =
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe { gos_rt_http_response_text_new(200, crate::c_abi::string::test_gos_ptr(&c)) };
        super::super::result::pack_result(0, resp as i64)
    }

    /// Handler that raises the fault a Gossamer `panic!` raises, so the
    /// connection core is exercised on the path a panicking handler takes.
    unsafe extern "C-unwind" fn panicking_handler(
        _env: *mut u8,
        _req: *mut GosHttpRequest,
    ) -> i128 {
        crate::c_abi::panic::panic_text("handler exploded");
    }

    #[test]
    fn panicking_handler_answers_500_and_keeps_serving() {
        let addr = (panicking_handler as HandlerFn) as usize;
        let raw = roundtrip_raw_bytes(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n", addr);
        let text = String::from_utf8_lossy(&raw);
        assert!(
            text.starts_with("HTTP/1.1 500"),
            "a panicking handler must answer 500, got: {text}"
        );
    }

    /// One connection's bytes held in memory: the client's request bytes
    /// are read out in `read`-sized pieces and then EOF, and everything the
    /// server writes back accumulates in `written`. The framing core is
    /// written against [`HttpIo`], so a request/response exchange needs a
    /// transport, not a socket - a `peer_socket` of `None` is exactly the
    /// "no peer to peek at" case the trait documents.
    struct MemoryConn {
        inbound: Vec<u8>,
        read_cursor: usize,
        written: Vec<u8>,
    }

    impl MemoryConn {
        fn new(client_bytes: &[u8]) -> Self {
            Self {
                inbound: client_bytes.to_vec(),
                read_cursor: 0,
                written: Vec::new(),
            }
        }
    }

    impl HttpIo for MemoryConn {
        fn read_into(&mut self, into: &mut Vec<u8>) -> std::io::Result<usize> {
            let n = append_read(&mut &self.inbound[self.read_cursor..], into)?;
            self.read_cursor += n;
            Ok(n)
        }
        fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
            self.written.extend_from_slice(buf);
            Ok(())
        }
    }

    /// Runs the HTTP framing core over one connection's worth of client
    /// bytes and returns everything the server wrote back. Non-blocking
    /// transport behaviour is covered by its dedicated netpoll tests.
    fn roundtrip_raw_bytes(client_bytes: &[u8], fn_addr: usize) -> Vec<u8> {
        let _faults = crate::c_abi::panic::IsolatedFaults::enter();
        let mut conn = MemoryConn::new(client_bytes);
        // SAFETY: every caller passes a Rust fn of the handler signature
        // that reads no environment.
        unsafe { handle_http_conn(&mut conn, 0, fn_addr) };
        conn.written
    }

    /// A connection on a real socket that counts its writes.
    struct CountingConn {
        socket: TcpStream,
        writes: usize,
    }

    impl HttpIo for CountingConn {
        fn read_into(&mut self, into: &mut Vec<u8>) -> std::io::Result<usize> {
            append_read(&mut self.socket, into)
        }
        fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
            self.writes += 1;
            std::io::Write::write_all(&mut self.socket, buf)
        }
        fn peer_socket(&self) -> Option<RawPeerSocket> {
            Some(raw_peer_socket(&self.socket))
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)] // Miri has no loopback sockets.
    fn responses_to_requests_that_arrived_together_go_out_in_one_write() {
        use std::io::{Read, Write};
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let mut client = TcpStream::connect(listener.local_addr().expect("addr")).expect("connect");
        let (socket, _) = listener.accept().expect("accept");
        client
            .write_all(&b"GET / HTTP/1.1\r\nHost: x\r\n\r\n".repeat(16))
            .expect("send the pipeline");
        client.shutdown(Shutdown::Write).expect("end the pipeline");
        let mut conn = CountingConn { socket, writes: 0 };
        // SAFETY: the handler reads no environment.
        unsafe { handle_http_conn(&mut conn, 0, echo_fn_addr()) };
        assert_eq!(conn.writes, 1);
        drop(conn);
        let mut answered = String::new();
        client.read_to_string(&mut answered).expect("read");
        assert_eq!(answered.matches("HTTP/1.1 200").count(), 16, "{answered}");
    }

    #[test]
    fn a_server_limits_its_connections_only_when_asked_to() {
        assert_eq!(ServerLimits::default().max_connections, None);
    }

    fn echo_fn_addr() -> usize {
        (echo_handler as HandlerFn) as usize
    }

    #[test]
    #[cfg_attr(miri, ignore)] // scheduler goroutines use mmap-backed stacks
    fn nonblocking_connection_parks_then_resumes_on_netpoll_readiness() {
        use std::io::{Read, Write};
        use std::sync::mpsc;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = std::thread::spawn(move || {
            let mut sock = TcpStream::connect(addr).unwrap();
            // The server must reach its non-blocking wait before this arrives.
            crate::platform::sleep(Duration::from_millis(20));
            sock.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
                .unwrap();
            let _ = sock.shutdown(std::net::Shutdown::Write);
            let mut response = String::new();
            sock.read_to_string(&mut response).unwrap();
            response
        });
        let (stream, _) = listener.accept().unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        let fn_addr = echo_fn_addr();
        assert!(
            crate::sched_global::try_spawn(Box::new(move || {
                let mut conn = HttpConn::wrap(stream).expect("wrap non-blocking socket");
                // SAFETY: `echo_handler` is a Rust fn of the handler signature
                // that reads no environment.
                unsafe { handle_http_conn(&mut conn, 0, fn_addr) };
                done_tx.send(()).unwrap();
            }))
            .is_some()
        );
        done_rx
            .recv_timeout(scheduler_wait_timeout())
            .expect("connection goroutine must resume from netpoll readiness");
        let response = client.join().unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
    }

    #[test]
    #[cfg_attr(miri, ignore)] // scheduler goroutines use mmap-backed stacks
    fn nonblocking_connection_deadline_wakes_without_socket_timeout() {
        use crate::platform::Instant;
        use std::sync::mpsc;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _client = TcpStream::connect(addr).unwrap();
        let (stream, _) = listener.accept().unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        let started = Instant::now();
        assert!(
            crate::sched_global::try_spawn(Box::new(move || {
                let mut conn = HttpConn::wrap(stream).expect("wrap non-blocking socket");
                let ready = conn
                    .wait_until(
                        crate::sched::Interest::Readable,
                        Instant::now() + Duration::from_millis(25),
                    )
                    .expect("register deadline wait");
                done_tx.send(ready).unwrap();
            }))
            .is_some()
        );
        assert!(
            !done_rx
                .recv_timeout(scheduler_wait_timeout())
                .expect("deadline must wake connection goroutine"),
            "an idle socket must report a deadline rather than false readiness"
        );
        assert!(
            started.elapsed() >= Duration::from_millis(15),
            "deadline fired implausibly early"
        );
    }

    #[test]
    fn chunked_request_dechunks_for_handler_and_preserves_pipelined_boundary() {
        let mut wire: Vec<u8> =
            b"POST /up HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        wire.extend_from_slice(b"4\r\nWiki\r\n5\r\npedia\r\n0\r\nX-Trailer: tval\r\n\r\n");
        wire.extend_from_slice(b"GET /next HTTP/1.1\r\nHost: x\r\n\r\n");

        let raw = roundtrip_raw_bytes(&wire, echo_fn_addr());
        let text = String::from_utf8_lossy(&raw).into_owned();
        let responses = text.matches("HTTP/1.1 ").count();
        assert_eq!(
            responses, 2,
            "one response per request - chunked body must not be misparsed as a pipelined request: {text}"
        );
        assert!(
            text.contains("len=9;body=Wikipedia;trailer=tval"),
            "handler must see the de-chunked body and the promoted trailer: {text}"
        );
        assert!(
            text.contains("len=0;body=;trailer="),
            "pipelined GET after the chunked frame must parse cleanly: {text}"
        );
        assert!(
            !text.contains("400"),
            "no request in this exchange is malformed: {text}"
        );
    }

    #[test]
    fn a_head_that_hides_where_its_body_ends_is_refused() {
        for lines in [
            "Content-Length: nope",
            "Content-Length: +5",
            "Content-Length:",
            "Content-Length: 5, 5",
            "Content-Length: 5\r\nContent-Length: 6",
            "Content-Length : 5",
            "Content-Length: 5\r\nTransfer-Encoding: chunked",
            "Transfer-Encoding: chunked\r\nContent-Length: 5",
            "Transfer-Encoding: gzip, chunked",
            "Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked",
            "X: a\nContent-Length : 5\r\nContent-Length: 6",
            "X: a\r\n Content-Length: 5",
            "no colon",
            ": no name",
        ] {
            let head = format!("POST / HTTP/1.1\r\nHost: x\r\n{lines}\r\n\r\nhello");
            assert!(is_refused(head.as_bytes()), "{lines:?}");
        }
        assert!(is_refused(b"\r\n\r\n"));
        assert!(is_refused(b"\r\nGET / HTTP/1.1\r\n\r\n"));
        assert!(is_refused(b"GET / HTTP/1.1\r\nX: \xFF\r\n\r\n"));
    }

    #[test]
    fn a_run_ends_at_its_first_blank_wherever_it_is() {
        for len in 0..40 {
            let plain = vec![b'\x01'; len];
            assert_eq!(run_before_blank(&plain), len);
            for at in 0..len {
                for (fill, blank) in [(b'/', b' '), (0xE9, b'\t'), (0x1F, b' '), (b'!', b'\t')] {
                    let mut bytes = vec![fill; len];
                    bytes[at] = blank;
                    bytes[len - 1] = blank;
                    assert_eq!(run_before_blank(&bytes), at, "{fill:#x} {len}");
                }
            }
        }
    }

    #[test]
    fn a_head_is_complete_at_its_blank_line_and_no_sooner() {
        let head = "GET /caf\u{e9}?a=1:2 HTTP/1.1\r\nHost: h:80\r\nX: \u{2713}\r\n\r\n";
        let wire = [head.as_bytes(), b"\xFF\xFEnext: x\r\n\r\n"].concat();
        for cut in 0..head.len() {
            let mut request = crate::c_abi::http_client::empty_request();
            assert!(
                matches!(
                    parse_head(&wire[..cut], &mut request),
                    HeadParse::Incomplete
                ),
                "{cut} bytes"
            );
        }
        for stop in head.len()..=wire.len() {
            let mut request = crate::c_abi::http_client::empty_request();
            let HeadParse::Ready(_, end) = parse_head(&wire[..stop], &mut request) else {
                panic!("a whole head in {stop} bytes");
            };
            assert_eq!(end, head.len());
            assert_eq!(request.url, "/caf\u{e9}?a=1:2");
            assert_eq!(request.headers.get("host"), Some("h:80"));
            assert_eq!(request.headers.get("x"), Some("\u{2713}"));
        }
    }

    #[test]
    fn a_body_with_an_unreadable_length_is_not_the_next_request() {
        let wire = b"POST /up HTTP/1.1\r\nHost: x\r\nContent-Length: 5x\r\n\r\n\
            GET /hidden HTTP/1.1\r\nHost: x\r\n\r\n";
        let raw = roundtrip_raw_bytes(wire, echo_fn_addr());
        let text = String::from_utf8_lossy(&raw).into_owned();
        assert!(text.starts_with("HTTP/1.1 400 "), "{text}");
        assert_eq!(text.matches("HTTP/1.1 ").count(), 1, "{text}");
    }

    #[test]
    fn chunked_with_content_length_rejected_400_on_wire() {
        let wire = b"POST /up HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nContent-Length: 4\r\n\r\n4\r\nWiki\r\n0\r\n\r\n";
        let raw = roundtrip_raw_bytes(wire, echo_fn_addr());
        let text = String::from_utf8_lossy(&raw).into_owned();
        assert!(
            text.starts_with("HTTP/1.1 400 "),
            "smuggling-shaped request must get 400 and close: {text}"
        );
        assert_eq!(text.matches("HTTP/1.1 ").count(), 1);
    }

    #[test]
    fn content_length_over_cap_rejected_413_on_wire() {
        let wire = format!(
            "POST /up HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n",
            MAX_REQUEST_BODY_BYTES + 1
        );
        let raw = roundtrip_raw_bytes(wire.as_bytes(), echo_fn_addr());
        let text = String::from_utf8_lossy(&raw).into_owned();
        assert!(
            text.starts_with("HTTP/1.1 413 "),
            "declared Content-Length past the cap must get 413: {text}"
        );
    }

    #[test]
    fn declared_chunk_over_cap_rejected_413_mid_stream() {
        // The hostile size line alone triggers the reject - the
        // server must not wait for (or buffer) the declared body.
        let mut wire = chunked_head();
        wire.extend_from_slice(format!("{:x}\r\nAA", MAX_REQUEST_BODY_BYTES + 1).as_bytes());
        let raw = roundtrip_raw_bytes(&wire, echo_fn_addr());
        let text = String::from_utf8_lossy(&raw).into_owned();
        assert!(
            text.starts_with("HTTP/1.1 413 "),
            "oversize chunk declaration must get 413 mid-stream: {text}"
        );
    }

    #[test]
    fn parse_request_into_accepts_binary_body_after_utf8_headers() {
        let mut raw: Vec<u8> = b"POST / HTTP/1.1\r\nContent-Length: 2\r\n\r\n".to_vec();
        let header_end = raw.len();
        raw.extend_from_slice(&[0xFE, 0xFD]);
        let mut request = GosHttpRequest {
            method: String::new(),
            url: String::new(),
            path_text: crate::c_abi::http_client::PathText::default(),
            headers: super::super::http_headers::HeaderBag::default(),
            body: Vec::new(),
            body_offset: 0,
            params: Vec::new(),
            values: Vec::new(),
            agent: None,
            peer: String::new(),
            context_site: None,
            upgrade: None,
            context: 0,
        };
        assert!(parse_request_into(&raw, header_end, &mut request));
        assert_eq!(request.body_offset, 0);
        assert_eq!(&request.body[request.body_offset..], &[0xFE, 0xFD]);
    }

    #[test]
    fn handler_header_names_write_lowercase_on_the_wire() {
        let resp =
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe { gos_rt_http_response_text_new(200, crate::c_abi::string::test_gos_str("ok")) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe {
            super::http_client::gos_rt_http_response_set_header(
                resp,
                crate::c_abi::string::test_gos_str("X-Custom-Thing"),
                crate::c_abi::string::test_gos_str("v"),
            );
        }
        let result = super::super::result::pack_result(0, resp as i64);
        let mut out = Vec::new();
        // SAFETY: `result` carries the live response built above.
        assert!(unsafe { extract_response_into(result, &mut out, &mut true, false) });
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { drop_handler_result(result) };
        // Raw bytes - no case folding before the assertions.
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(text.contains("x-custom-thing: v\r\n"), "wire: {text}");
        assert!(!text.contains("X-Custom-Thing"), "wire: {text}");
        assert!(text.contains("content-type: text/plain; charset=utf-8\r\n"));
        assert!(
            !text.contains("connection:"),
            "HTTP/1.1 persists by default: {text}"
        );
        assert!(text.contains("content-length: 2\r\n"));
    }

    #[test]
    fn a_response_announces_only_what_the_request_version_does_not_imply() {
        let head_for = |keep_alive: bool, http_1_0: bool| {
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            let resp = unsafe {
                gos_rt_http_response_text_new(200, crate::c_abi::string::test_gos_str("ok"))
            };
            let result = super::super::result::pack_result(0, resp as i64);
            let mut out = Vec::new();
            let mut keep = keep_alive;
            // SAFETY: `result` carries the live response built above.
            assert!(unsafe { extract_response_into(result, &mut out, &mut keep, http_1_0) });
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe { drop_handler_result(result) };
            String::from_utf8_lossy(&out).into_owned()
        };
        assert!(!head_for(true, false).contains("connection:"));
        assert!(head_for(false, false).contains("connection: close\r\n"));
        assert!(head_for(true, true).contains("connection: keep-alive\r\n"));
        assert!(head_for(false, true).contains("connection: close\r\n"));
    }

    #[test]
    fn stream_head_header_names_write_lowercase_on_the_wire() {
        let reader: super::http_client::StreamReader = std::io::BufReader::new(Box::new(
            std::io::Cursor::new(Vec::new()),
        )
            as Box<dyn std::io::Read + Send + Sync>);
        let handle = super::http_client::stream_registry_register(reader);
        let blob = [handle, 200i64, 0i64];
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let resp = unsafe {
            gos_rt_http_response_stream_new(
                200,
                crate::c_abi::string::test_gos_str("text/csv"),
                blob.as_ptr(),
            )
        };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe {
            super::http_client::gos_rt_http_response_set_header(
                resp,
                crate::c_abi::string::test_gos_str("X-MiXeD"),
                crate::c_abi::string::test_gos_str("v"),
            );
        }
        let result = super::super::result::pack_result(0, resp as i64);
        let mut head = Vec::new();
        // SAFETY: `result` carries the live response built above.
        unsafe { extract_stream_head_into(result, &mut head) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { drop_handler_result(result) };
        drop(super::http_client::stream_take_for_serve(handle));
        let text = String::from_utf8_lossy(&head).into_owned();
        assert!(text.contains("x-mixed: v\r\n"), "head: {text}");
        assert!(!text.contains("X-MiXeD"), "head: {text}");
        assert!(
            text.contains("transfer-encoding: chunked\r\n\r\n"),
            "head: {text}"
        );
        assert!(text.contains("content-type: text/csv\r\n"));
    }

    /// A shutdown reaches an acceptor parked inside `accept()` only as a
    /// connection: the wake is what carries it, so it must arrive on every
    /// platform the server runs on.
    #[test]
    #[cfg_attr(miri, ignore)] // a real accept()/connect() pair: Miri has no socket syscalls
    fn the_wake_releases_a_thread_parked_in_accept() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let _registered = register_http_shutdown_wake_addr(addr);
        let (tx, rx) = std::sync::mpsc::channel();
        let parked = std::thread::spawn(move || {
            let _ = tx.send(listener.accept().is_ok());
        });

        wake_http_acceptors();

        let accepted = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the parked accept returns once the wake connects");
        assert!(accepted, "the wake connection is the one `accept` answers");
        parked.join().expect("parked thread ends");
    }

    /// The server's own accept loop ends on the same pair - its shutdown
    /// flag plus the wake that delivers it - and stops holding the port.
    #[test]
    #[cfg_attr(miri, ignore)] // a real accept()/connect() pair: Miri has no socket syscalls
    fn the_accept_loop_ends_on_a_flagged_wake() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let shutdown = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let acceptor = {
            let shutdown = std::sync::Arc::clone(&shutdown);
            std::thread::spawn(move || {
                super::super::http_accept::accept_until_shutdown(
                    listener,
                    super::super::http_accept::Admission {
                        home: ConnHome::Goroutine,
                        shutdown: Some(shutdown),
                        max_connections: None,
                        serve: Arc::new(|_, _| Served::Ended),
                    },
                );
                let _ = tx.send(());
            })
        };

        // Serving one connection puts the loop back at `accept()`, which is
        // where a shutdown has to be able to find it.
        let served = std::net::TcpStream::connect(addr).expect("connect");
        drop(served);

        shutdown.store(true, Ordering::Release);
        wake_http_acceptors();

        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("the woken loop leaves instead of holding the port");
        acceptor.join().expect("acceptor thread ends");
    }

    /// Serves `handler` on a loopback port, as a configured server does, until
    /// `stop`.
    struct TestServer {
        addr: SocketAddr,
        shutdown: Arc<std::sync::atomic::AtomicBool>,
        conns: Arc<OpenConns>,
        accepting: std::thread::JoinHandle<bool>,
        /// Keeps the port until the wake is sent, which would otherwise reach
        /// whatever listens there next.
        _port: std::net::TcpListener,
    }

    impl TestServer {
        fn start(handler: HandlerFn, env: usize, limits: ServerLimits) -> Self {
            let listener = crate::listen::bind_tcp("127.0.0.1:0").expect("bind");
            let addr = listener.local_addr().expect("addr");
            let port = listener.try_clone().expect("a second descriptor");
            let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let conns = Arc::new(OpenConns::default());
            let gate = RequestGate {
                shutdown: Arc::clone(&shutdown),
                conns: Arc::clone(&conns),
            };
            let site = Arc::new(Site::configured(env, handler as usize, limits, gate));
            let accepting = std::thread::spawn(move || serve_listener(listener, site, None));
            Self {
                addr,
                shutdown,
                conns,
                accepting,
                _port: port,
            }
        }

        /// Connects `count` clients, each once the one before has been
        /// answered: the system bounds how many wait to be accepted.
        fn answered_clients(&self, count: usize) -> Vec<TcpStream> {
            (0..count)
                .map(|_| {
                    let client = self.client();
                    send(&client, "/");
                    assert!(answered(&client));
                    client
                })
                .collect()
        }

        fn client(&self) -> TcpStream {
            let client = TcpStream::connect(self.addr).expect("connect");
            client
                .set_read_timeout(Some(scheduler_wait_timeout()))
                .expect("read timeout");
            client
        }

        /// Shuts down as `http::Server::shutdown` does, returning once every
        /// connection has ended.
        fn stop(self) {
            self.shutdown.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect(self.addr).expect("the port is held");
            assert!(self.accepting.join().expect("the accept loop ends"));
            self.conns.close_idle();
            self.conns.wait_drained();
        }
    }

    fn send(mut client: &TcpStream, target: &str) {
        use std::io::Write;
        client
            .write_all(format!("GET {target} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
            .expect("send");
    }

    /// Reads one response and answers whether it was a 200.
    fn answered(mut client: &TcpStream) -> bool {
        use std::io::Read;
        let mut got = Vec::new();
        let mut byte = [0u8; 1];
        while !got.ends_with(b"\r\n\r\nok") {
            match client.read(&mut byte) {
                Ok(1) => got.push(byte[0]),
                _ => return false,
            }
        }
        got.starts_with(b"HTTP/1.1 200")
    }

    /// Whether the server ended the connection without sending anything. One
    /// it never accepted is reset.
    fn closed(mut client: &TcpStream) -> bool {
        use std::io::{ErrorKind, Read};
        match client.read(&mut [0u8; 1]) {
            Ok(n) => n == 0,
            Err(e) => matches!(
                e.kind(),
                ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
            ),
        }
    }

    fn ok_result() -> i128 {
        let response =
            // SAFETY: the argument is a live string made for the call.
            unsafe { gos_rt_http_response_text_new(200, crate::c_abi::string::test_gos_str("ok")) };
        super::super::result::pack_result(0, response as i64)
    }

    unsafe extern "C-unwind" fn plain_ok_handler(_env: *mut u8, _req: *mut GosHttpRequest) -> i128 {
        ok_result()
    }

    #[test]
    #[cfg_attr(miri, ignore)] // opens sockets, which Miri does not model
    fn a_connection_between_requests_holds_no_goroutine() {
        let server = TestServer::start(plain_ok_handler, 0, ServerLimits::default());
        let clients = server.answered_clients(200);
        for _ in 0..2 {
            for client in &clients {
                send(client, "/");
                assert!(answered(client));
            }
            // A connection rests just after its response is sent.
            let until = std::time::Instant::now() + scheduler_wait_timeout();
            while crate::netpoll::resting_connections() < clients.len() {
                assert!(std::time::Instant::now() < until, "the connections rest");
                std::thread::yield_now();
            }
        }
        drop(clients);
        server.stop();
    }

    #[test]
    #[cfg_attr(miri, ignore)] // opens sockets, which Miri does not model
    fn a_waiting_handler_holds_up_no_other_connection() {
        use std::sync::atomic::AtomicBool;
        unsafe extern "C-unwind" fn wait_for_release(
            env: *mut u8,
            req: *mut GosHttpRequest,
        ) -> i128 {
            // SAFETY: the test passes a live flag as the environment, and the
            // server a live request.
            let (released, req) = unsafe { (&*env.cast::<AtomicBool>(), &*req) };
            if req.url_path_only() == "/release" {
                released.store(true, Ordering::Release);
            }
            while !released.load(Ordering::Acquire) {
                let soon = crate::platform::Instant::now() + std::time::Duration::from_millis(1);
                assert!(crate::netpoll::sleep_until(soon));
            }
            ok_result()
        }
        let released = AtomicBool::new(true);
        let server = TestServer::start(
            wait_for_release,
            (&raw const released).expose_provenance(),
            ServerLimits::default(),
        );
        // More than one connection waits on every worker.
        let clients = server.answered_clients(300);
        released.store(false, Ordering::Release);
        let (last, waiting) = clients.split_last().expect("clients");
        for client in waiting {
            send(client, "/wait");
        }
        send(last, "/release");
        assert!(clients.iter().all(answered));
        drop(clients);
        server.stop();
    }

    #[test]
    #[cfg_attr(miri, ignore)] // opens sockets, which Miri does not model
    fn a_connection_between_requests_is_closed_at_its_idle_limit() {
        let limits = ServerLimits {
            idle_timeout_ms: 50,
            ..ServerLimits::default()
        };
        let server = TestServer::start(plain_ok_handler, 0, limits);
        let client = server.client();
        send(&client, "/");
        assert!(answered(&client));
        assert!(closed(&client));
        server.stop();
    }

    #[test]
    #[cfg_attr(miri, ignore)] // opens sockets, which Miri does not model
    fn a_shutdown_closes_connections_between_requests() {
        let server = TestServer::start(plain_ok_handler, 0, ServerLimits::default());
        let clients: Vec<_> = (0..20).map(|_| server.client()).collect();
        for client in &clients[..10] {
            send(client, "/");
            assert!(answered(client));
        }
        // The other ten never sent a request.
        server.stop();
        assert!(clients.iter().all(closed));
    }

    #[test]
    #[cfg_attr(miri, ignore)] // opens sockets, which Miri does not model
    fn a_request_arriving_in_pieces_after_a_rest_is_answered() {
        use std::io::Write;
        let server = TestServer::start(plain_ok_handler, 0, ServerLimits::default());
        let mut client = server.client();
        client.set_nodelay(true).expect("nodelay");
        for _ in 0..3 {
            for piece in ["GET / HT", "TP/1.1\r\nHost: x\r", "\n\r\n"] {
                client.write_all(piece.as_bytes()).expect("send");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert!(answered(&client));
        }
        drop(client);
        server.stop();
    }

    #[test]
    fn a_finished_connection_leaves_nothing_of_its_request() {
        let mut scratch = ConnScratch::new();
        let watch = PeerWatch::begin(None);
        scratch.renew_request(&watch.0, "");
        let pair = || vec![("id".to_string(), "42".to_string())];
        scratch.request.params = pair();
        scratch.request.values = pair();
        scratch.request.body = b"body".to_vec();
        let kept = scratch.request.as_ptr();
        // SAFETY: `kept` is the live request the scratch holds a share of.
        unsafe { crate::c_abi::rc::gos_rt_rc_retain(kept.cast()) };
        scratch.release_request();
        // The handler that kept the request still has all of it.
        assert_ne!(scratch.request.as_ptr(), kept);
        // SAFETY: the share taken above keeps the request live.
        let (params, values) = unsafe { (&(*kept).params, &(*kept).values) };
        assert_eq!((params, values), (&pair(), &pair()));
        // SAFETY: gives back the share taken above.
        unsafe { crate::c_abi::rc::gos_rt_rc_release(kept.cast()) };

        scratch.renew_request(&watch.0, "");
        scratch.request.params = pair();
        scratch.request.values = pair();
        scratch.request.body = b"body".to_vec();
        scratch.release_request();
        let request = &scratch.request;
        assert!(request.params.is_empty() && request.values.is_empty());
        assert!(request.body.is_empty() && request.context_site.is_none());
    }

    /// A handler that keeps its request.
    unsafe extern "C-unwind" fn keeping_handler(
        env: *mut u8,
        request: *mut GosHttpRequest,
    ) -> i128 {
        // SAFETY: the server passes a live request and the environment this
        // handler was registered with.
        unsafe {
            crate::c_abi::rc::gos_rt_rc_retain(request.cast());
            plain_ok_handler(env, request)
        }
    }

    #[test]
    fn only_a_kept_request_holds_the_watch_of_its_connection() {
        let handlers: [(HandlerFn, usize); 2] = [(plain_ok_handler, 1), (keeping_handler, 2)];
        for (handler, holders) in handlers {
            let mut scratch = ConnScratch::new();
            let watch = PeerWatch::begin(None);
            let count = Arc::clone(&watch.0);
            scratch.renew_request(&watch.0, "");
            let request = scratch.request.as_ptr();
            assert_eq!(Arc::strong_count(&count), 2);
            let call = HandlerCall {
                fn_addr: handler as *const () as usize,
                env_addr: 0,
                request,
                persistence: Persistence::default(),
                watch: 0,
                poll_entry: 0,
            };
            // SAFETY: `watch` and `scratch` stand for the open connection and
            // the kit, both live, and the handlers take no environment.
            let answer = unsafe { call.run() }.expect("the handler answers");
            // SAFETY: nothing reads the answer after this.
            unsafe { drop_handler_result(answer) };
            assert_eq!(Arc::strong_count(&count), 1 + holders);
            scratch.release_request();
            drop(watch);
            assert_eq!(Arc::strong_count(&count), holders);
            if holders == 2 {
                // SAFETY: gives back the share the handler kept.
                unsafe { crate::c_abi::rc::gos_rt_rc_release(request.cast()) };
            }
            assert_eq!(Arc::strong_count(&count), 1);
        }
    }

    #[test]
    fn a_kept_request_offers_no_later_connection() {
        let mut scratch = ConnScratch::new();
        let first = PeerWatch::begin(None);
        scratch.renew_request(&first.0, "");
        let kept = scratch.request.as_ptr();
        // SAFETY: `kept` is the live request the scratch holds a share of.
        unsafe { crate::c_abi::rc::gos_rt_rc_retain(kept.cast()) };
        let second = PeerWatch::begin(None);
        scratch.renew_request(&second.0, "");
        assert_ne!(scratch.request.as_ptr(), kept);
        // SAFETY: the share taken above keeps the request live.
        let slot = unsafe { (*kept).upgrade.clone() }.expect("a served request has a slot");
        slot.offer(Box::new(|_| {}));
        assert!(scratch.upgrade.take().is_none());
        // SAFETY: gives back the share taken above.
        unsafe { crate::c_abi::rc::gos_rt_rc_release(kept.cast()) };
    }
}
