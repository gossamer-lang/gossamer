//! C-ABI dispatch shims for `std::net::TcpListener` / `TcpStream`.
//! Mirrors the bytecode-VM builtins in
//! `gossamer-interp/src/stdlib_builtins/net.rs` so the compiled
//! (Cranelift / LLVM) tier resolves the same calls natively instead of
//! failing to link.
//!
//! Handle model - process-global registries keyed by an `i64` handle,
//! the same shape the SQL handle registry uses (`c_abi/sql.rs`). A
//! handle is a plain integer at the Gossamer level, so it crosses
//! goroutine boundaries freely; the underlying `std::net` sockets are
//! `Send + Sync`. Sockets are stored behind `Arc` so a blocking call
//! never holds the registry lock: each op clones the `Arc` under the
//! lock, releases it, then performs the (possibly blocking) `accept` /
//! `read` / `write` on the shared handle outside the lock. This is
//! deadlock-free under the goroutine scheduler - a server parked in
//! `accept()` does not block a peer goroutine from registering its
//! `connect()`ed stream. `close` drops the registry's `Arc`; any
//! in-flight clone keeps the socket alive until it too drops (no
//! use-after-free on a concurrent close).
//!
//! All reads/writes go through `&TcpStream` (`std` implements
//! `Read`/`Write` for `&TcpStream`), and `TcpListener::accept` /
//! `local_addr` take `&self`, so no `&mut` ownership is needed past the
//! `Arc` - the registry never hands out exclusive access.
//!
//! A goroutine never runs its blocking `accept` / `read` / `write` on its
//! scheduler worker: goroutines are pinned to the worker they start on, so
//! one held in a system call would strand every goroutine placed behind it.
//! The call runs on the blocking pool while the goroutine parks, after a
//! Unix transfer has first taken whatever the socket can move without
//! waiting.
//!
//! Cross-platform: built on `std::net` (Linux / macOS / Windows). `std`
//! performs `WSAStartup` lazily on Windows.
//!
//! Result shapes (packed `i128` via `gos_rt_result_new`):
//! - `bind` / `connect`  -> `Result<TcpListener|TcpStream, Error>` (Ok payload = i64 handle)
//! - `accept`            -> `Result<(TcpStream, String), Error>` (Ok payload = *Pair{handle, addr})
//! - `local_addr`        -> `Result<String, Error>`
//! - `read`              -> `Result<[u8], Error>`
//! - `read_to_string`    -> `Result<String, Error>`
//! - `write`             -> `Result<i64, Error>` (bytes written)
//! - `close`             -> () (Void)

#![allow(clippy::missing_safety_doc)]
#![allow(missing_docs)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::cast_lossless)]
#![allow(clippy::doc_markdown)]
#![allow(clippy::wildcard_imports)]

use std::io::{ErrorKind, Read, Write};
use std::mem::MaybeUninit;
use std::net::{TcpListener, TcpStream};
use std::os::raw::c_char;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use parking_lot::Mutex;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    ClientConnection, DigitallySignedStruct, RootCertStore, SignatureScheme, StreamOwned,
};

use super::vec::GosVec;

// Process-global handle registries shared with every linked copy of the
// runtime. `Option` so the `Mutex::new(None)` initialiser is const.
use super::registry_key::{Shards, key_handle, key_id};

/// Layout of an accepted `(TcpStream, String)` pair: the blob owns a share
/// of the stream handle and the peer address.
pub(crate) static ACCEPTED_PAIR_META: [i64; 6] = [
    gossamer_abi::rc::RC_KIND_STRUCT,
    1,
    0,
    2,
    gossamer_abi::rc::RC_CHILD_RC << gossamer_abi::rc::RC_CHILD_KIND_SHIFT,
    (gossamer_abi::rc::RC_CHILD_RC << gossamer_abi::rc::RC_CHILD_KIND_SHIFT) | 1,
];

/// A listening socket and its netpoller registration. On Unix it is
/// non-blocking, and an accept waits in the netpoller.
pub(crate) struct Listener {
    // Deregistered before the socket closes: fields drop in order.
    #[cfg(unix)]
    waits: super::net_wait::SocketWaits,
    listener: TcpListener,
}

impl Listener {
    fn new(listener: TcpListener) -> std::io::Result<Self> {
        #[cfg(unix)]
        listener.set_nonblocking(true)?;
        Ok(Self {
            #[cfg(unix)]
            waits: super::net_wait::SocketWaits::new(std::os::fd::AsRawFd::as_raw_fd(&listener)),
            listener,
        })
    }
}

impl std::ops::Deref for Listener {
    type Target = TcpListener;
    fn deref(&self) -> &TcpListener {
        &self.listener
    }
}

/// A connected socket, its netpoller registration, and the timeouts it was
/// given.
pub(crate) struct Stream {
    // Deregistered before the socket closes: fields drop in order.
    #[cfg(unix)]
    waits: super::net_wait::SocketWaits,
    timeouts: Timeouts,
    socket: TcpStream,
}

impl Stream {
    fn new(stream: TcpStream) -> Self {
        Self {
            #[cfg(unix)]
            waits: super::net_wait::SocketWaits::new(std::os::fd::AsRawFd::as_raw_fd(&stream)),
            timeouts: Timeouts::default(),
            socket: stream,
        }
    }

    /// Sets the socket's read timeout and keeps it for the transfers that wait
    /// in the netpoller.
    fn set_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.socket.set_read_timeout(timeout)?;
        Timeouts::store(&self.timeouts.read_nanos, timeout);
        Ok(())
    }

    /// Sets the socket's write timeout and keeps it for the transfers that
    /// wait in the netpoller.
    fn set_write_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.socket.set_write_timeout(timeout)?;
        Timeouts::store(&self.timeouts.write_nanos, timeout);
        Ok(())
    }
}

/// The read and write timeouts of a stream, kept beside the socket so a
/// transfer reads them without asking the kernel; zero is none.
#[derive(Debug, Default)]
struct Timeouts {
    read_nanos: std::sync::atomic::AtomicU64,
    write_nanos: std::sync::atomic::AtomicU64,
}

impl Timeouts {
    // Only the unix netpoller waits with the kept timeouts.
    #[cfg(unix)]
    fn load(cell: &std::sync::atomic::AtomicU64) -> Option<Duration> {
        match cell.load(Ordering::Relaxed) {
            0 => None,
            nanos => Some(Duration::from_nanos(nanos)),
        }
    }

    fn store(cell: &std::sync::atomic::AtomicU64, timeout: Option<Duration>) {
        // A zero timeout is refused by the socket, so every kept one is at
        // least a nanosecond.
        let nanos = timeout.map_or(0, |t| {
            u64::try_from(t.as_nanos()).unwrap_or(u64::MAX).max(1)
        });
        cell.store(nanos, Ordering::Relaxed);
    }

    #[cfg(unix)]
    fn read(&self) -> Option<Duration> {
        Self::load(&self.read_nanos)
    }

    #[cfg(unix)]
    fn write(&self) -> Option<Duration> {
        Self::load(&self.write_nanos)
    }
}

impl std::ops::Deref for Stream {
    type Target = TcpStream;
    fn deref(&self) -> &TcpStream {
        &self.socket
    }
}

static TCP_LISTENERS: Shards<Arc<Listener>> = Shards::new();
static TCP_STREAMS: Shards<Arc<Stream>> = Shards::new();
static NEXT_TCP_HANDLE: AtomicI64 = AtomicI64::new(1);

fn next_handle() -> i64 {
    NEXT_TCP_HANDLE.fetch_add(1, Ordering::Relaxed)
}

/// # Safety
///
/// `p` is null or a live string body.
unsafe fn cstr_to_str(p: *const c_char) -> String {
    // SAFETY: this function's contract is the one the reader states for `p`.
    unsafe { crate::c_abi::gos_str_arg_string(p) }
}

/// Packs `Err(errors::Error)` as the runtime's `i128` Result.
fn tcp_err(msg: &str) -> i128 {
    let err = crate::c_abi::errors::error_new_from_bytes(msg.as_bytes());
    super::result::gos_rt_result_new(1, err as i64)
}

/// The text a socket failure reads as, matching the interp tier's
/// `IoError` rendering so one failure reads the same on every tier.
fn socket_error(err: &std::io::Error, context: &str) -> String {
    crate::c_abi::fs::classify_io_error(err, context)
}

/// The text a transfer failure reads as. The sockets behind these shims
/// are blocking, so `WouldBlock` is the deadline the caller set coming
/// due, which reads as the wait that ended rather than as the kernel's
/// code for it.
fn transfer_error(err: &std::io::Error, context: &str, timed_out: &str) -> String {
    match err.kind() {
        ErrorKind::WouldBlock | ErrorKind::TimedOut => format!("io: {context}: {timed_out}"),
        _ => socket_error(err, context),
    }
}

/// Runs `transfer`, which may block on `stream`, where it cannot hold a
/// scheduler worker: inline off the scheduler, on the blocking pool from a
/// goroutine.
fn off_worker<T: Send + 'static>(
    label: &'static str,
    transfer: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    crate::sched_global::run_blocking(label, transfer).map_err(std::io::Error::other)?
}

/// Reads one chunk from `stream` into `buf` without holding a scheduler
/// worker while it waits. `Ok(n)` initialised the first `n` bytes of `buf`.
fn read_stream(stream: Arc<Stream>, buf: &mut [MaybeUninit<u8>]) -> std::io::Result<usize> {
    if crate::sched_global::current_gid().is_none() {
        return (&stream.socket).read(zeroed(buf));
    }
    #[cfg(unix)]
    {
        let fd = std::os::fd::AsRawFd::as_raw_fd(&stream.socket);
        if let super::net_wait::Waited::Done(read) =
            super::net_wait::read(fd, &stream.waits, buf, stream.timeouts.read())
        {
            return read;
        }
    }
    let window = buf.len();
    let bytes = off_worker("tcp-stream-read", move || {
        let mut owned = vec![0u8; window];
        (&stream.socket).read(&mut owned).map(|n| {
            owned.truncate(n);
            owned
        })
    })?;
    for (slot, byte) in buf.iter_mut().zip(&bytes) {
        slot.write(*byte);
    }
    Ok(bytes.len())
}

/// Reads one chunk of at most `max` bytes from `stream` into a new byte
/// vector, without holding a scheduler worker while it waits.
fn read_stream_vec(stream: Arc<Stream>, max: usize) -> std::io::Result<*mut GosVec> {
    #[cfg(unix)]
    if crate::sched_global::current_gid().is_some() {
        let fd = std::os::fd::AsRawFd::as_raw_fd(&stream.socket);
        if let super::net_wait::Waited::Done(read) = super::net_wait::read_bytes(
            fd,
            &stream.waits,
            max,
            stream.timeouts.read(),
            super::encoding::bytes_to_gosvec,
        ) {
            return read;
        }
    }
    let mut buf = Vec::with_capacity(max);
    let n = read_stream(stream, &mut buf.spare_capacity_mut()[..max])?;
    // SAFETY: the read initialised the first `n` bytes of the spare room.
    unsafe { buf.set_len(n) };
    Ok(super::encoding::bytes_to_gosvec(&buf))
}

/// `buf` zeroed, for a read through `std`, which takes initialised room.
fn zeroed(buf: &mut [MaybeUninit<u8>]) -> &mut [u8] {
    buf.fill(MaybeUninit::new(0));
    // SAFETY: every byte was just initialised.
    unsafe { &mut *(std::ptr::from_mut(buf) as *mut [u8]) }
}

/// Writes all of `bytes` to `stream` without holding a scheduler worker
/// while the peer's window is full.
fn write_stream(stream: Arc<Stream>, bytes: Vec<u8>) -> std::io::Result<()> {
    if crate::sched_global::current_gid().is_none() {
        return (&stream.socket).write_all(&bytes);
    }
    #[cfg(unix)]
    {
        let fd = std::os::fd::AsRawFd::as_raw_fd(&stream.socket);
        if let super::net_wait::Waited::Done(written) =
            super::net_wait::write_all(fd, &stream.waits, &bytes, stream.timeouts.write())
        {
            return written;
        }
    }
    off_worker("tcp-stream-write", move || {
        (&stream.socket).write_all(&bytes)
    })
}

/// Accepts one connection on `listener`, waiting for one without holding a
/// scheduler worker.
fn accept_stream(listener: Arc<Listener>) -> std::io::Result<(TcpStream, std::net::SocketAddr)> {
    #[cfg(unix)]
    loop {
        match listener.listener.accept() {
            Ok((stream, peer)) => {
                // The BSDs hand an accepted socket the listener's
                // non-blocking flag; a stream's own calls wait.
                stream.set_nonblocking(false)?;
                return Ok((stream, peer));
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                let parked = if crate::sched_global::current_gid().is_some() {
                    super::net_wait::park(&listener.waits, false)
                } else {
                    None
                };
                if parked.is_none() {
                    let fd = i64::from(std::os::fd::AsRawFd::as_raw_fd(&listener.listener));
                    super::fd::wait(fd, false, -1, || false).map_err(std::io::Error::other)?;
                }
            }
            Err(e) => return Err(e),
        }
    }
    #[cfg(not(unix))]
    off_worker("tcp-accept", move || listener.listener.accept())
}

fn listener_clone(h: i64) -> Option<Arc<Listener>> {
    TCP_LISTENERS.get(key_id(h))
}

fn stream_clone(h: i64) -> Option<Arc<Stream>> {
    TCP_STREAMS.get(key_id(h))
}

/// Removes the listener registered under `id`; the socket closes once no
/// call is still accepting on it.
fn retire_listener(id: i64) {
    TCP_LISTENERS.remove(id);
}

/// Removes the plain or TLS stream registered under `id`; the socket closes
/// once no call is still working on it.
fn retire_stream(id: i64) {
    TCP_STREAMS.remove(id);
    TLS_STREAMS.remove(id);
}

/// Registers `s` and answers a handle owning the entry.
fn insert_stream(s: TcpStream) -> i64 {
    let id = next_handle();
    TCP_STREAMS.insert(id, Arc::new(Stream::new(s)));
    key_handle(id, retire_stream)
}

// --- TLS upgrade --------------------------------------------------
//
// `start_tls` wraps an already-connected plaintext stream in a rustls
// client session and registers it under a fresh handle in the SAME
// integer namespace as plain streams. `read` / `write` / `close`
// consult `TLS_STREAMS` first, so the existing `net::TcpStream` method
// surface transparently drives either an encrypted or a plaintext
// socket - no separate language-level type is needed.
//
// rustls' `StreamOwned` mutates its session state on every I/O, so the
// stream is held behind `Arc<Mutex<_>>` (unlike the `Arc<TcpStream>`
// plaintext path, where `&TcpStream` is `Read`/`Write`). One PostgreSQL
// connection is request/response-serialised, so the per-op lock never
// contends.
type TlsStream = StreamOwned<ClientConnection, TcpStream>;

static TLS_STREAMS: Shards<Arc<Mutex<TlsStream>>> = Shards::new();

fn tls_clone(h: i64) -> Option<Arc<Mutex<TlsStream>>> {
    TLS_STREAMS.get(key_id(h))
}

/// Shared TLS client config: ring provider, webpki roots, verification
/// always on - the same trust anchors as the HTTP client so an upgraded
/// stream validates certificates identically on every tier.
static TLS_CLIENT_CONFIG: LazyLock<Arc<rustls::ClientConfig>> = LazyLock::new(|| {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = crate::tls_provider::client_builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Arc::new(config)
});

/// `net::TcpStream::start_tls(h, host) -> Result<TcpStream, Error>`.
/// Upgrades an already-connected plaintext stream to TLS in place once
/// the caller has finished any plaintext pre-handshake (e.g.
/// PostgreSQL's `SSLRequest`). Returns a fresh handle for the encrypted
/// stream; the plaintext handle `h` is consumed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_tcp_start_tls(h: i64, host: *const c_char) -> i128 {
    ffi_entry!({
        // SAFETY: `host` is this shim's argument, null or a live string body (C-ABI contract).
        unsafe { start_tls_with(h, host, Arc::clone(&TLS_CLIENT_CONFIG)) }
    })
}

/// `net::TcpStream::start_tls_insecure(h, host) -> Result<TcpStream, Error>`.
/// Encrypts the connection without authenticating the peer certificate
/// (PostgreSQL `sslmode=require`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_tcp_start_tls_insecure(h: i64, host: *const c_char) -> i128 {
    ffi_entry!({
        // SAFETY: `host` is this shim's argument, null or a live string body (C-ABI contract).
        unsafe { start_tls_with(h, host, Arc::clone(&TLS_CLIENT_CONFIG_INSECURE)) }
    })
}

/// `net::TcpStream::start_tls_ca(h, host, ca_pem) -> Result<TcpStream, Error>`.
/// Verifies the server certificate chain and hostname against the
/// PEM-encoded CA bundle in `ca_pem` (PostgreSQL `sslmode=verify-full`
/// against a private CA).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_tcp_start_tls_ca(
    h: i64,
    host: *const c_char,
    ca_pem: *const c_char,
) -> i128 {
    ffi_entry!({
        // SAFETY: `ca_pem` is this shim's argument, as `cstr_to_str` requires (C-ABI contract).
        let ca = unsafe { cstr_to_str(ca_pem) };
        let config = match tls_config_ca(ca.as_bytes()) {
            Ok(c) => c,
            Err(e) => return tcp_err(&format!("io: start_tls_ca: {e}")),
        };
        // SAFETY: `host` is this shim's argument, null or a live string body (C-ABI contract).
        unsafe { start_tls_with(h, host, config) }
    })
}

/// `net::TcpStream::peer_certificate(h) -> Vec<u8>` - the DER bytes of the
/// end-entity certificate the peer presented, empty when the stream is not
/// TLS or the peer sent none.
///
/// This is what SCRAM's `tls-server-end-point` channel binding hashes, so a
/// client can prove its authentication exchange and its TLS connection are
/// the same one. The bytes are handed over unhashed: which digest the
/// binding calls for is the caller's rule, not the socket's.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_tcp_tls_peer_cert(h: i64) -> *mut super::vec::GosVec {
    ffi_entry!({
        let Some(stream) = tls_clone(h) else {
            return crate::c_abi::encoding::bytes_to_gosvec(&[]);
        };
        let mut guard = stream.lock();
        // rustls hands the certificate over only once the handshake it was
        // presented in has finished, and a session opens without any I/O.
        while guard.conn.is_handshaking() {
            let stream = &mut *guard;
            if stream.conn.complete_io(&mut stream.sock).is_err() {
                break;
            }
        }
        let der = guard
            .conn
            .peer_certificates()
            .and_then(|chain| chain.first())
            .map(|cert| cert.as_ref().to_vec())
            .unwrap_or_default();
        drop(guard);
        crate::c_abi::encoding::bytes_to_gosvec(&der)
    })
}

/// Shared TLS upgrade: duplicate the connected socket, drop the
/// plaintext handle so no caller reads cleartext on it, and register a
/// rustls client session built from `config` under a fresh handle.
///
/// # Safety
///
/// `host` is null or a live string body.
unsafe fn start_tls_with(h: i64, host: *const c_char, config: Arc<rustls::ClientConfig>) -> i128 {
    let Some(stream) = stream_clone(h) else {
        return tcp_err("TcpStream::start_tls: stale handle");
    };
    // SAFETY: this function's contract covers `host`, as `cstr_to_str` requires.
    let host = unsafe { cstr_to_str(host) };
    let sock = match stream.try_clone() {
        Ok(s) => s,
        Err(e) => return tcp_err(&socket_error(&e, "start_tls")),
    };
    TCP_STREAMS.remove(key_id(h));
    let Ok(name) = ServerName::try_from(host.clone()) else {
        return tcp_err(&format!("io: start_tls: invalid server name `{host}`"));
    };
    let conn = match ClientConnection::new(config, name) {
        Ok(c) => c,
        Err(e) => return tcp_err(&format!("io: start_tls: {e}")),
    };
    let nh = next_handle();
    TLS_STREAMS.insert(nh, Arc::new(Mutex::new(StreamOwned::new(conn, sock))));
    super::result::gos_rt_result_new(0, key_handle(nh, retire_stream))
}

/// Client config that accepts any server certificate (PostgreSQL
/// `sslmode=require`); handshake signatures are still checked against
/// the presented key, only chain and hostname verification are skipped.
static TLS_CLIENT_CONFIG_INSECURE: LazyLock<Arc<rustls::ClientConfig>> = LazyLock::new(|| {
    let provider = crate::tls_provider::provider();
    let config = crate::tls_provider::client_builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoCertVerify(provider)))
        .with_no_client_auth();
    Arc::new(config)
});

/// Builds a client config that validates the server certificate chain
/// and hostname against `ca_pem` rather than the bundled public roots.
/// `net::TcpStream::start_tls_identity(h, host, ca_pem, cert_pem, key_pem)
/// -> Result<TcpStream, Error>`: verifies the server against `ca_pem`, as
/// [`gos_rt_tcp_start_tls_ca`] does, and presents the client certificate
/// `cert_pem` signed with `key_pem` to a server that asks for one (mutual
/// TLS).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_tcp_start_tls_identity(
    h: i64,
    host: *const c_char,
    ca_pem: *const c_char,
    cert_pem: *const c_char,
    key_pem: *const c_char,
) -> i128 {
    ffi_entry!({
        // SAFETY: the three PEM strings are this shim's arguments, as
        // `cstr_to_str` requires (C-ABI contract).
        let (ca, cert, key) = unsafe {
            (
                cstr_to_str(ca_pem),
                cstr_to_str(cert_pem),
                cstr_to_str(key_pem),
            )
        };
        let config = match tls_config_identity(ca.as_bytes(), cert.as_bytes(), key.as_bytes()) {
            Ok(c) => c,
            Err(e) => return tcp_err(&format!("io: start_tls_identity: {e}")),
        };
        // SAFETY: `host` is this shim's argument, null or a live string body (C-ABI contract).
        unsafe { start_tls_with(h, host, config) }
    })
}

/// A client config trusting `ca_pem` and presenting `cert_pem` / `key_pem`.
fn tls_config_identity(
    ca_pem: &[u8],
    cert_pem: &[u8],
    key_pem: &[u8],
) -> Result<Arc<rustls::ClientConfig>, String> {
    use rustls::pki_types::PrivateKeyDer;
    let roots = ca_roots(ca_pem)?;
    let certs = CertificateDer::pem_slice_iter(cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("parse client certificate: {e}"))?;
    if certs.is_empty() {
        return Err("no certificate in client certificate PEM".to_string());
    }
    let key =
        PrivateKeyDer::from_pem_slice(key_pem).map_err(|e| format!("parse client key: {e}"))?;
    let config = crate::tls_provider::client_builder()
        .with_root_certificates(roots)
        .with_client_auth_cert(certs, key)
        .map_err(|e| format!("client identity: {e}"))?;
    Ok(Arc::new(config))
}

/// The trust roots a PEM bundle holds, refusing one with none.
fn ca_roots(ca_pem: &[u8]) -> Result<RootCertStore, String> {
    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(ca_pem) {
        let cert = cert.map_err(|e| format!("parse CA: {e}"))?;
        roots.add(cert).map_err(|e| format!("add CA: {e}"))?;
    }
    if roots.is_empty() {
        return Err("no certificates in CA PEM".to_string());
    }
    Ok(roots)
}

fn tls_config_ca(ca_pem: &[u8]) -> Result<Arc<rustls::ClientConfig>, String> {
    let roots = ca_roots(ca_pem)?;
    let config = crate::tls_provider::client_builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Server-certificate verifier that accepts any presented chain. Mirror
/// of the interp-tier verifier in `gossamer-std/src/net.rs` so an
/// insecure upgrade behaves identically on every execution tier.
#[derive(Debug)]
struct NoCertVerify(Arc<rustls::crypto::CryptoProvider>);

impl ServerCertVerifier for NoCertVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// `net::TcpListener::bind(addr) -> Result<TcpListener, Error>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_tcp_listener_bind(addr: *const c_char) -> i128 {
    ffi_entry!({
        // SAFETY: `addr` is this shim's argument, as `cstr_to_str` requires (C-ABI contract).
        let a = unsafe { cstr_to_str(addr) };
        match crate::listen::bind_tcp(&a) {
            Ok(l) => match Listener::new(l) {
                Ok(listener) => {
                    let id = next_handle();
                    TCP_LISTENERS.insert(id, Arc::new(listener));
                    super::result::gos_rt_result_new(0, key_handle(id, retire_listener))
                }
                Err(e) => tcp_err(&socket_error(&e, &a)),
            },
            Err(e) => tcp_err(&socket_error(&e, &a)),
        }
    })
}

/// `net::TcpListener::accept(handle) -> Result<(TcpStream, String), Error>`.
/// The Ok payload is a heap `#[repr(C)] Pair { stream: i64, addr: i64 }` -
/// the 2-slot tuple `(TcpStream-handle, peer-address-string)` exactly
/// as `gos_rt_regex_find_opt` packs its triple.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_tcp_listener_accept(h: i64) -> i128 {
    ffi_entry!({
        let Some(listener) = listener_clone(h) else {
            return tcp_err("TcpListener::accept: stale handle");
        };
        match accept_stream(listener) {
            Ok((stream, peer)) => {
                // Nagle off, as Go leaves a `TCPConn`: a request/response
                // protocol writes a reply as a few small writes, and holding
                // the later ones until the peer acknowledges the first pairs
                // with the peer's delayed acknowledgement to cost a ~40 ms
                // stall per exchange. `set_nodelay` turns it back on.
                let _ = stream.set_nodelay(true);
                let sh = insert_stream(stream);
                let addr_cs = super::string::alloc_cstring(peer.to_string().as_bytes());
                let pair = super::rc::counted_words(&[sh, addr_cs as i64], &ACCEPTED_PAIR_META);
                if pair.is_null() {
                    return tcp_err("TcpListener::accept: allocation failed");
                }
                super::result::gos_rt_result_new(0, pair as i64)
            }
            Err(e) => tcp_err(&socket_error(&e, "accept")),
        }
    })
}

/// `net::TcpListener::local_addr(handle) -> Result<String, Error>`.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_tcp_listener_local_addr(h: i64) -> i128 {
    ffi_entry!({
        let Some(listener) = listener_clone(h) else {
            return tcp_err("TcpListener::local_addr: stale handle");
        };
        match listener.local_addr() {
            Ok(a) => super::result::gos_rt_result_new(
                0,
                super::string::alloc_cstring(a.to_string().as_bytes()) as i64,
            ),
            Err(e) => tcp_err(&socket_error(&e, "local_addr")),
        }
    })
}

/// `net::TcpListener::close(handle)`.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_tcp_listener_close(h: i64) {
    ffi_entry!({
        retire_listener(key_id(h));
    });
}

/// `net::TcpStream::connect(addr) -> Result<TcpStream, Error>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_tcp_stream_connect(addr: *const c_char) -> i128 {
    ffi_entry!({
        // SAFETY: `addr` is this shim's argument, as `cstr_to_str` requires (C-ABI contract).
        let a = unsafe { cstr_to_str(addr) };
        let dialed = a.clone();
        match crate::sched_global::run_blocking("tcp-connect", move || TcpStream::connect(&a)) {
            Ok(Ok(s)) => {
                // Nagle off by default, matching an accepted stream and Go's
                // own `TCPConn`; see `gos_rt_tcp_listener_accept`.
                let _ = s.set_nodelay(true);
                super::result::gos_rt_result_new(0, insert_stream(s))
            }
            Ok(Err(e)) => tcp_err(&socket_error(&e, &dialed)),
            Err(e) => tcp_err(&e),
        }
    })
}

/// `net::TcpStream::read(handle, max) -> Result<[u8], Error>`. One read,
/// up to `max` bytes (clamped to a 16 MiB ceiling, matching the VM).
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_tcp_stream_read(h: i64, max: i64) -> i128 {
    ffi_entry!({
        let cap = max.clamp(1, 1 << 24) as usize;
        let buf = if let Some(tls) = tls_clone(h) {
            match crate::sched_global::run_blocking("tls-stream-read", move || {
                let mut buf = vec![0u8; cap];
                let mut guard = tls.lock();
                guard.read(&mut buf).map(|n| {
                    buf.truncate(n);
                    buf
                })
            }) {
                Ok(Ok(buf)) => buf,
                Ok(Err(e)) => return tcp_err(&socket_error(&e, "TlsStream::read")),
                Err(e) => return tcp_err(&e),
            }
        } else if let Some(stream) = stream_clone(h) {
            return match read_stream_vec(stream, cap) {
                Ok(v) => super::result::gos_rt_result_new(0, v as i64),
                Err(e) => tcp_err(&transfer_error(&e, "TcpStream::read", "read timed out")),
            };
        } else {
            return tcp_err("TcpStream::read: stale handle");
        };
        super::result::gos_rt_result_new(0, super::encoding::bytes_to_gosvec(&buf) as i64)
    })
}

/// `net::TcpStream::read_into(handle, buf, max) -> Result<i64, Error>`.
///
/// Reads one chunk of at most `max` bytes into the buffer's own storage and
/// sets its length to the byte count, so a connection loop reuses one buffer
/// instead of paying an allocation per chunk. `Ok(0)` is the peer's clean
/// close. The buffer grows only when it cannot already hold `max`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_tcp_stream_read_into(h: i64, buf: *mut GosVec, max: i64) -> i128 {
    ffi_entry!({
        // SAFETY: `buf` is this shim's vector, null or live, which it writes.
        unsafe { crate::c_abi::vec::vec_unshare(buf) };
        if buf.is_null() {
            return tcp_err("TcpStream::read_into: null buffer");
        }
        if max <= 0 {
            return tcp_err("TcpStream::read_into: size must be positive");
        }
        // The read fills one byte per element, which is the packed layout a
        // `Vec<u8>` has; a buffer whose slots are wider names a different
        // element type than this read can fill.
        // SAFETY: `buf` is a handle from compiled code, checked non-null above and live for the whole call.
        if unsafe { (*buf).elem_bytes } != 1 {
            return tcp_err("TcpStream::read_into: buffer must be a Vec<u8>");
        }
        let cap = max.min(1 << 24);
        // SAFETY: `buf` is non-null (checked above), live for the call and read by nothing else
        // meanwhile (C-ABI contract).
        unsafe { super::vec::gos_rt_vec_reserve_at_least(buf, cap) };
        // SAFETY: `buf` is a handle from compiled code, checked non-null above and live for the whole call.
        let dst = unsafe { (*buf).ptr.as_ptr() };
        if dst.is_null() {
            return tcp_err("TcpStream::read_into: buffer has no storage");
        }
        // SAFETY: the reserve left room for `cap` bytes at `dst`, which nothing else reaches during
        // the call; the view reads none of them before a read fills them.
        let slot =
            unsafe { std::slice::from_raw_parts_mut(dst.cast::<MaybeUninit<u8>>(), cap as usize) };
        let read = if let Some(tls) = tls_clone(h) {
            let window = cap as usize;
            match crate::sched_global::run_blocking("tls-stream-read-into", move || {
                let mut owned = vec![0u8; window];
                let mut guard = tls.lock();
                guard.read(&mut owned).map(|n| {
                    owned.truncate(n);
                    owned
                })
            }) {
                Ok(Ok(bytes)) => {
                    for (dst, byte) in slot.iter_mut().zip(&bytes) {
                        dst.write(*byte);
                    }
                    bytes.len()
                }
                Ok(Err(e)) => return tcp_err(&socket_error(&e, "TlsStream::read_into")),
                Err(e) => return tcp_err(&e),
            }
        } else if let Some(stream) = stream_clone(h) {
            match read_stream(stream, slot) {
                Ok(n) => n,
                Err(e) => {
                    return tcp_err(&transfer_error(
                        &e,
                        "TcpStream::read_into",
                        "read timed out",
                    ));
                }
            }
        } else {
            return tcp_err("TcpStream::read_into: stale handle");
        };
        // SAFETY: `buf` is a handle from compiled code, checked non-null above and live for the whole call.
        unsafe {
            (*buf).len = read as i64;
            crate::c_abi::vec::bump_vec_mutation_generation(&mut *buf);
        }
        super::result::gos_rt_result_new(0, read as i64)
    })
}

/// `net::TcpStream::read_to_string(handle) -> Result<String, Error>`.
/// Reads until the peer closes (EOF); UTF-8-lossy, matching the VM.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_tcp_stream_read_to_string(h: i64) -> i128 {
    ffi_entry!({
        let mut out = Vec::new();
        let mut chunk = [0u8; 4096];
        if let Some(tls) = tls_clone(h) {
            let result = crate::sched_global::run_blocking("tls-stream-read-string", move || {
                let mut guard = tls.lock();
                loop {
                    match guard.read(&mut chunk) {
                        Ok(0) => break Ok(out),
                        Ok(n) => out.extend_from_slice(&chunk[..n]),
                        Err(e) => break Err(e),
                    }
                }
            });
            match result {
                Ok(Ok(bytes)) => out = bytes,
                Ok(Err(e)) => return tcp_err(&socket_error(&e, "TlsStream::read")),
                Err(e) => return tcp_err(&e),
            }
        } else if let Some(stream) = stream_clone(h) {
            let mut chunk: Vec<u8> = Vec::with_capacity(64 * 1024);
            loop {
                match read_stream(Arc::clone(&stream), chunk.spare_capacity_mut()) {
                    Ok(0) => break,
                    Ok(n) => {
                        // SAFETY: the read initialised the first `n` bytes of the spare room.
                        unsafe { chunk.set_len(n) };
                        out.extend_from_slice(&chunk);
                        chunk.clear();
                    }
                    Err(e) => {
                        return tcp_err(&transfer_error(&e, "TcpStream::read", "read timed out"));
                    }
                }
            }
        } else {
            return tcp_err("TcpStream::read_to_string: stale handle");
        }
        let s = String::from_utf8_lossy(&out);
        super::result::gos_rt_result_new(0, super::string::alloc_cstring(s.as_bytes()) as i64)
    })
}

/// `net::TcpStream::write(handle, data: [u8]) -> Result<i64, Error>`.
/// `write_all`s the byte vector and returns the byte count. The MIR
/// dispatch coerces a `String` / byte-array-literal argument to the
/// `Vec<u8>` ABI before the call (see the delta report).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_tcp_stream_write(h: i64, data: *const super::vec::GosVec) -> i128 {
    ffi_entry!({
        // SAFETY: `data` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `vec_bytes` accepts.
        let bytes = unsafe { crate::c_abi::vec::vec_bytes(data) };
        let bytes_len = bytes.len() as i64;
        if let Some(tls) = tls_clone(h) {
            // rustls buffers plaintext until flushed; flush so the
            // encrypted record reaches the peer before the call returns.
            match crate::sched_global::run_blocking("tls-stream-write", move || {
                let mut guard = tls.lock();
                guard
                    .write_all(&bytes)
                    .map_err(|e| socket_error(&e, "TlsStream::write"))
                    .and_then(|()| {
                        guard
                            .flush()
                            .map_err(|e| socket_error(&e, "TlsStream::flush"))
                    })
            }) {
                Ok(Ok(())) => super::result::gos_rt_result_new(0, bytes_len),
                Ok(Err(msg)) => tcp_err(&msg),
                Err(e) => tcp_err(&e),
            }
        } else if let Some(stream) = stream_clone(h) {
            match write_stream(stream, bytes) {
                Ok(()) => super::result::gos_rt_result_new(0, bytes_len),
                Err(e) => tcp_err(&transfer_error(
                    &e,
                    "TcpStream::write_all",
                    "write timed out",
                )),
            }
        } else {
            tcp_err("TcpStream::write: stale handle")
        }
    })
}

fn timeout_duration(ms: i64) -> Option<Duration> {
    if ms <= 0 {
        None
    } else {
        Some(Duration::from_millis(ms as u64))
    }
}

/// `net::TcpStream::set_read_timeout_ms(handle, ms) -> Result<(), Error>`.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_tcp_stream_set_read_timeout_ms(h: i64, ms: i64) -> i128 {
    ffi_entry!({
        let timeout = timeout_duration(ms);
        if let Some(tls) = tls_clone(h) {
            match tls.lock().sock.set_read_timeout(timeout) {
                Ok(()) => super::result::gos_rt_result_new(0, 0),
                Err(e) => tcp_err(&socket_error(&e, "TlsStream::set_read_timeout")),
            }
        } else if let Some(stream) = stream_clone(h) {
            match stream.set_read_timeout(timeout) {
                Ok(()) => super::result::gos_rt_result_new(0, 0),
                Err(e) => tcp_err(&socket_error(&e, "TcpStream::set_read_timeout")),
            }
        } else {
            tcp_err("TcpStream::set_read_timeout_ms: stale handle")
        }
    })
}

/// `net::TcpStream::set_write_timeout_ms(handle, ms) -> Result<(), Error>`.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_tcp_stream_set_write_timeout_ms(h: i64, ms: i64) -> i128 {
    ffi_entry!({
        let timeout = timeout_duration(ms);
        if let Some(tls) = tls_clone(h) {
            match tls.lock().sock.set_write_timeout(timeout) {
                Ok(()) => super::result::gos_rt_result_new(0, 0),
                Err(e) => tcp_err(&socket_error(&e, "TlsStream::set_write_timeout")),
            }
        } else if let Some(stream) = stream_clone(h) {
            match stream.set_write_timeout(timeout) {
                Ok(()) => super::result::gos_rt_result_new(0, 0),
                Err(e) => tcp_err(&socket_error(&e, "TcpStream::set_write_timeout")),
            }
        } else {
            tcp_err("TcpStream::set_write_timeout_ms: stale handle")
        }
    })
}

/// `net::TcpStream::set_nodelay(handle, on) -> Result<(), Error>`.
///
/// A stream arrives with Nagle already off, so this is for the caller that
/// wants it back on: a bulk writer sending many small pieces of one payload,
/// where coalescing them costs nothing and saves packets.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_tcp_stream_set_nodelay(h: i64, on: i64) -> i128 {
    ffi_entry!({
        let on = on != 0;
        if let Some(tls) = tls_clone(h) {
            match tls.lock().sock.set_nodelay(on) {
                Ok(()) => super::result::gos_rt_result_new(0, 0),
                Err(e) => tcp_err(&socket_error(&e, "TlsStream::set_nodelay")),
            }
        } else if let Some(stream) = stream_clone(h) {
            match stream.set_nodelay(on) {
                Ok(()) => super::result::gos_rt_result_new(0, 0),
                Err(e) => tcp_err(&socket_error(&e, "TcpStream::set_nodelay")),
            }
        } else {
            tcp_err("TcpStream::set_nodelay: stale handle")
        }
    })
}

/// `net::TcpStream::clear_read_timeout(handle) -> Result<(), Error>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_tcp_stream_clear_read_timeout(h: i64) -> i128 {
    gos_rt_tcp_stream_set_read_timeout_ms(h, 0)
}

/// `net::TcpStream::clear_write_timeout(handle) -> Result<(), Error>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_tcp_stream_clear_write_timeout(h: i64) -> i128 {
    gos_rt_tcp_stream_set_write_timeout_ms(h, 0)
}

/// `net::TcpStream::close(handle)`.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_tcp_stream_close(h: i64) {
    ffi_entry!({
        retire_stream(key_id(h));
    });
}
