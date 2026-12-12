//! C-ABI dispatch shims for `std::net::UnixListener` / `UnixStream`
//! (AF_UNIX stream sockets). Mirrors the `net_tcp.rs` handle model and
//! the bytecode-VM builtins so the compiled (Cranelift / LLVM) tier
//! resolves the same calls natively.
//!
//! Platform: Unix-domain sockets are a POSIX feature. The real
//! implementation is `#[cfg(unix)]` over `std::os::unix::net`; on
//! non-unix targets every entry point is a stub that returns an
//! `Err(errors::Error)` (or a no-op `close`), so a program that does not
//! exercise Unix sockets still links and runs on Windows.
//!
//! Result shapes match the TCP shims (`gos_rt_result_new`):
//! - `bind` / `connect`  -> `Result<UnixListener|UnixStream, Error>` (Ok = i64 handle)
//! - `accept`            -> `Result<(UnixStream, String), Error>` (Ok = *Pair{stream, addr})
//! - `read`              -> `Result<[u8], Error>`
//! - `read_to_string`    -> `Result<String, Error>`
//! - `write`             -> `Result<i64, Error>` (bytes written)
//! - `close`             -> ()

#![allow(clippy::missing_safety_doc)]
#![allow(missing_docs)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::cast_lossless)]
#![allow(clippy::wildcard_imports)]

use std::os::raw::c_char;

/// # Safety
///
/// `p` is null or a live string body.
#[cfg(unix)]
unsafe fn cstr_to_str(p: *const c_char) -> String {
    // SAFETY: this function's contract is the one the reader states for `p`.
    unsafe { crate::c_abi::gos_str_arg_string(p) }
}

/// Packs `Err(errors::Error)` as the runtime's `i128` Result.
fn unix_err(msg: &str) -> i128 {
    let err = crate::c_abi::errors::error_new_from_bytes(msg.as_bytes());
    super::result::gos_rt_result_new(1, err as i64)
}

#[cfg(unix)]
mod imp {
    use super::cstr_to_str;
    use std::io::{ErrorKind, Read};
    use std::mem::MaybeUninit;
    use std::os::fd::AsRawFd;
    use std::os::raw::c_char;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::{Arc, LazyLock};

    use super::super::net_wait::{self, SocketWaits, Waited};
    use super::super::registry_key::{Shards, key_handle, key_id};
    use super::super::vec::GosVec;

    /// A listening socket, non-blocking, and its netpoller registration.
    struct Listener {
        // Deregistered before the socket closes: fields drop in order.
        waits: SocketWaits,
        listener: UnixListener,
    }

    /// A connected socket and its netpoller registration.
    struct Stream {
        // Deregistered before the socket closes: fields drop in order.
        waits: SocketWaits,
        stream: UnixStream,
    }

    static UNIX_LISTENERS: Shards<Arc<Listener>> = Shards::new();
    static UNIX_STREAMS: Shards<Arc<Stream>> = Shards::new();
    static NEXT_UNIX_HANDLE: AtomicI64 = AtomicI64::new(1);
    // Keep the handle namespace disjoint from TCP's so a stray cross-type
    // call surfaces as a stale handle rather than touching a live socket.
    static UNIX_BASE: LazyLock<i64> = LazyLock::new(|| 1 << 40);

    fn next_handle() -> i64 {
        *UNIX_BASE + NEXT_UNIX_HANDLE.fetch_add(1, Ordering::Relaxed)
    }

    fn listener_clone(h: i64) -> Option<Arc<Listener>> {
        UNIX_LISTENERS.get(key_id(h))
    }

    fn stream_clone(h: i64) -> Option<Arc<Stream>> {
        UNIX_STREAMS.get(key_id(h))
    }

    /// Removes the listener registered under `id`; it closes once no call is
    /// still accepting on it.
    fn retire_listener(id: i64) {
        UNIX_LISTENERS.remove(id);
    }

    /// Removes the stream registered under `id`; it closes once no call is
    /// still working on it.
    fn retire_stream(id: i64) {
        UNIX_STREAMS.remove(id);
    }

    /// Registers `s` and answers a handle owning the entry.
    fn insert_stream(stream: UnixStream) -> i64 {
        let id = next_handle();
        let waits = SocketWaits::new(stream.as_raw_fd());
        UNIX_STREAMS.insert(id, Arc::new(Stream { waits, stream }));
        key_handle(id, retire_stream)
    }

    /// Runs `transfer`, which may block, on the blocking pool: the wait of a
    /// socket the netpoller does not take.
    fn off_worker<T: Send + 'static>(
        label: &'static str,
        transfer: impl FnOnce() -> std::io::Result<T> + Send + 'static,
    ) -> std::io::Result<T> {
        crate::sched_global::run_blocking(label, transfer).map_err(std::io::Error::other)?
    }

    /// Reads one chunk into `buf`, waiting without holding a scheduler worker.
    /// `Ok(n)` initialised the first `n` bytes of `buf`. A Unix stream takes
    /// no timeout, so a read waits until data or the peer's close.
    fn read_chunk(sock: &Arc<Stream>, buf: &mut [MaybeUninit<u8>]) -> std::io::Result<usize> {
        if crate::sched_global::current_gid().is_none() {
            buf.fill(MaybeUninit::new(0));
            // SAFETY: every byte was just initialised.
            let init = unsafe { &mut *(std::ptr::from_mut(buf) as *mut [u8]) };
            return (&sock.stream).read(init);
        }
        match net_wait::read(sock.stream.as_raw_fd(), &sock.waits, buf, None) {
            Waited::Done(read) => read,
            Waited::Unpolled => {
                let sock = Arc::clone(sock);
                let window = buf.len();
                let bytes = off_worker("unix-stream-read", move || {
                    let mut owned = vec![0u8; window];
                    (&sock.stream).read(&mut owned).map(|n| {
                        owned.truncate(n);
                        owned
                    })
                })?;
                for (slot, byte) in buf.iter_mut().zip(&bytes) {
                    slot.write(*byte);
                }
                Ok(bytes.len())
            }
        }
    }

    /// Reads one chunk of at most `max` bytes into a new byte vector, waiting
    /// without holding a scheduler worker.
    fn read_chunk_vec(sock: &Arc<Stream>, max: usize) -> std::io::Result<*mut GosVec> {
        if crate::sched_global::current_gid().is_some()
            && let Waited::Done(read) = net_wait::read_bytes(
                sock.stream.as_raw_fd(),
                &sock.waits,
                max,
                None,
                super::super::encoding::bytes_to_gosvec,
            )
        {
            return read;
        }
        let mut buf = Vec::with_capacity(max);
        let n = read_chunk(sock, &mut buf.spare_capacity_mut()[..max])?;
        // SAFETY: the read initialised the first `n` bytes of the spare room.
        unsafe { buf.set_len(n) };
        Ok(super::super::encoding::bytes_to_gosvec(&buf))
    }

    /// Writes all of `bytes`, waiting without holding a scheduler worker.
    fn write_all(sock: &Arc<Stream>, bytes: Vec<u8>) -> std::io::Result<()> {
        use std::io::Write;
        if crate::sched_global::current_gid().is_none() {
            return (&sock.stream).write_all(&bytes);
        }
        match net_wait::write_all(sock.stream.as_raw_fd(), &sock.waits, &bytes, None) {
            Waited::Done(written) => written,
            Waited::Unpolled => {
                let sock = Arc::clone(sock);
                off_worker("unix-stream-write", move || {
                    (&sock.stream).write_all(&bytes)
                })
            }
        }
    }

    pub(super) unsafe fn listener_bind(path: *const c_char) -> i128 {
        // SAFETY: this function's contract covers `path`, as `cstr_to_str` requires.
        let p = unsafe { cstr_to_str(path) };
        let bound = UnixListener::bind(&p).and_then(|listener| {
            // Accepting never waits in the kernel: a goroutine parks in the
            // netpoller until a connection is queued.
            listener.set_nonblocking(true)?;
            Ok(listener)
        });
        match bound {
            Ok(listener) => {
                let id = next_handle();
                let waits = SocketWaits::new(listener.as_raw_fd());
                UNIX_LISTENERS.insert(id, Arc::new(Listener { waits, listener }));
                super::super::result::gos_rt_result_new(0, key_handle(id, retire_listener))
            }
            Err(e) => super::unix_err(&format!("{e}")),
        }
    }

    /// Accepts one connection on the non-blocking `sock`, waiting for one
    /// without holding a scheduler worker.
    fn accept(sock: &Listener) -> std::io::Result<(UnixStream, std::os::unix::net::SocketAddr)> {
        loop {
            match sock.listener.accept() {
                Ok((stream, addr)) => {
                    // The BSDs hand an accepted socket the listener's
                    // non-blocking flag; a stream's own calls wait.
                    stream.set_nonblocking(false)?;
                    return Ok((stream, addr));
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    let fd = i64::from(sock.listener.as_raw_fd());
                    let parked = if crate::sched_global::current_gid().is_some() {
                        net_wait::park(&sock.waits, false)
                    } else {
                        None
                    };
                    if parked.is_none() {
                        crate::c_abi::fd::wait(fd, false, -1, || false)
                            .map_err(std::io::Error::other)?;
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub(super) fn listener_accept(h: i64) -> i128 {
        let Some(listener) = listener_clone(h) else {
            return super::unix_err("UnixListener::accept: stale handle");
        };
        match accept(&listener) {
            Ok((stream, addr)) => {
                let sh = insert_stream(stream);
                let addr_str = addr
                    .as_pathname()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let addr_cs = super::super::string::alloc_cstring(addr_str.as_bytes());
                let pair = super::super::rc::counted_words(
                    &[sh, addr_cs as i64],
                    &super::super::net_tcp::ACCEPTED_PAIR_META,
                );
                if pair.is_null() {
                    return super::unix_err("UnixListener::accept: allocation failed");
                }
                super::super::result::gos_rt_result_new(0, pair as i64)
            }
            Err(e) => super::unix_err(&format!("{e}")),
        }
    }

    pub(super) fn listener_close(h: i64) {
        retire_listener(key_id(h));
    }

    pub(super) unsafe fn stream_connect(path: *const c_char) -> i128 {
        // SAFETY: this function's contract covers `path`, as `cstr_to_str` requires.
        let p = unsafe { cstr_to_str(path) };
        match UnixStream::connect(&p) {
            Ok(s) => super::super::result::gos_rt_result_new(0, insert_stream(s)),
            Err(e) => super::unix_err(&format!("{e}")),
        }
    }

    pub(super) fn stream_read(h: i64, max: i64) -> i128 {
        let cap = max.clamp(1, 1 << 24) as usize;
        let Some(stream) = stream_clone(h) else {
            return super::unix_err("UnixStream::read: stale handle");
        };
        match read_chunk_vec(&stream, cap) {
            Ok(v) => super::super::result::gos_rt_result_new(0, v as i64),
            Err(e) => super::unix_err(&format!("{e}")),
        }
    }

    pub(super) fn stream_read_to_string(h: i64) -> i128 {
        let Some(stream) = stream_clone(h) else {
            return super::unix_err("UnixStream::read_to_string: stale handle");
        };
        let mut out = Vec::new();
        let mut chunk: Vec<u8> = Vec::with_capacity(64 * 1024);
        loop {
            match read_chunk(&stream, chunk.spare_capacity_mut()) {
                Ok(0) => break,
                Ok(n) => {
                    // SAFETY: the read initialised the first `n` bytes of the spare room.
                    unsafe { chunk.set_len(n) };
                    out.extend_from_slice(&chunk);
                    chunk.clear();
                }
                Err(e) => return super::unix_err(&format!("{e}")),
            }
        }
        let s = String::from_utf8_lossy(&out);
        super::super::result::gos_rt_result_new(
            0,
            super::super::string::alloc_cstring(s.as_bytes()) as i64,
        )
    }

    pub(super) unsafe fn stream_write(h: i64, data: *const super::super::vec::GosVec) -> i128 {
        // SAFETY: this `unsafe fn`'s caller passes `data` live or null, which `vec_bytes`
        // accepts.
        let bytes = unsafe { crate::c_abi::vec::vec_bytes(data) };
        let Some(stream) = stream_clone(h) else {
            return super::unix_err("UnixStream::write: stale handle");
        };
        let len = bytes.len() as i64;
        match write_all(&stream, bytes) {
            Ok(()) => super::super::result::gos_rt_result_new(0, len),
            Err(e) => super::unix_err(&format!("{e}")),
        }
    }

    pub(super) fn stream_close(h: i64) {
        retire_stream(key_id(h));
    }
}

#[cfg(not(unix))]
mod imp {
    use std::os::raw::c_char;

    const UNSUPPORTED_BIND: &str =
        "net::UnixListener::bind: Unix-domain sockets are not supported on this platform";
    const UNSUPPORTED_ACCEPT: &str =
        "net::UnixListener::accept: Unix-domain sockets are not supported on this platform";
    const UNSUPPORTED_CONNECT: &str =
        "net::UnixStream::connect: Unix-domain sockets are not supported on this platform";
    const UNSUPPORTED_READ: &str =
        "net::UnixStream::read: Unix-domain sockets are not supported on this platform";
    const UNSUPPORTED_READ_TO_STRING: &str =
        "net::UnixStream::read_to_string: Unix-domain sockets are not supported on this platform";
    const UNSUPPORTED_WRITE: &str =
        "net::UnixStream::write: Unix-domain sockets are not supported on this platform";

    pub(super) unsafe fn listener_bind(_path: *const c_char) -> i128 {
        super::unix_err(UNSUPPORTED_BIND)
    }
    pub(super) fn listener_accept(_h: i64) -> i128 {
        super::unix_err(UNSUPPORTED_ACCEPT)
    }
    pub(super) fn listener_close(_h: i64) {}
    pub(super) unsafe fn stream_connect(_path: *const c_char) -> i128 {
        super::unix_err(UNSUPPORTED_CONNECT)
    }
    pub(super) fn stream_read(_h: i64, _max: i64) -> i128 {
        super::unix_err(UNSUPPORTED_READ)
    }
    pub(super) fn stream_read_to_string(_h: i64) -> i128 {
        super::unix_err(UNSUPPORTED_READ_TO_STRING)
    }
    pub(super) unsafe fn stream_write(_h: i64, _data: *const super::super::vec::GosVec) -> i128 {
        super::unix_err(UNSUPPORTED_WRITE)
    }
    pub(super) fn stream_close(_h: i64) {}
}

/// `net::UnixListener::bind(path) -> Result<UnixListener, Error>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_unix_listener_bind(path: *const c_char) -> i128 {
    // SAFETY: `path` is this shim's argument, null or a live string body (C-ABI contract), which
    // `listener_bind` accepts.
    ffi_entry!({ unsafe { imp::listener_bind(path) } })
}

/// `net::UnixListener::accept(handle) -> Result<(UnixStream, String), Error>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_unix_listener_accept(h: i64) -> i128 {
    ffi_entry!({ imp::listener_accept(h) })
}

/// `net::UnixListener::close(handle)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_unix_listener_close(h: i64) {
    ffi_entry!({ imp::listener_close(h) });
}

/// `net::UnixStream::connect(path) -> Result<UnixStream, Error>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_unix_stream_connect(path: *const c_char) -> i128 {
    // SAFETY: `path` is this shim's argument, null or a live string body (C-ABI contract), which
    // `stream_connect` accepts.
    ffi_entry!({ unsafe { imp::stream_connect(path) } })
}

/// `net::UnixStream::read(handle, max) -> Result<[u8], Error>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_unix_stream_read(h: i64, max: i64) -> i128 {
    ffi_entry!({ imp::stream_read(h, max) })
}

/// `net::UnixStream::read_to_string(handle) -> Result<String, Error>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_unix_stream_read_to_string(h: i64) -> i128 {
    ffi_entry!({ imp::stream_read_to_string(h) })
}

/// `net::UnixStream::write(handle, data: [u8]) -> Result<i64, Error>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_unix_stream_write(h: i64, data: *const super::vec::GosVec) -> i128 {
    // SAFETY: `data` is this shim's argument, null or a live `Vec` (C-ABI contract), which
    // `stream_write` accepts.
    ffi_entry!({ unsafe { imp::stream_write(h, data) } })
}

/// `net::UnixStream::close(handle)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_unix_stream_close(h: i64) {
    ffi_entry!({ imp::stream_close(h) });
}
