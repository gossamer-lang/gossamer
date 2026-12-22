//! C-ABI dispatch shims for the bidirectional `std::http::websocket`
//! surface: `serve` / `connect` plus the handle ops `send_text` /
//! `send_binary` / `recv` / `close`. Mirrors the bytecode-VM builtins in
//! `gossamer-interp/src/stdlib_builtins/http_ws.rs` so the compiled
//! (Cranelift / LLVM) tier drives the same RFC 6455 framing engine
//! (`gossamer_ws::WebSocket`) natively instead of failing to link.
//!
//! Handle model - a process-global registry keyed by an `i64` handle,
//! the same shape `net_tcp.rs` uses for sockets. A handle is a plain
//! integer at the Gossamer level, so it crosses goroutine boundaries
//! freely. Each `WebSocket` is held behind `Arc<Mutex<_>>` so a blocking
//! `recv` releases the registry lock before parking on the socket: each
//! op clones the `Arc` under the registry lock, releases it, then locks
//! the connection for the (possibly blocking) frame read / write. The
//! send/recv loop on one connection is request/response-serialised, so
//! the per-connection lock never contends with itself.
//!
//! A connection runs over a [`Transport`]: the client's or the WebSocket
//! server's own TCP stream, or a connection an HTTP server handed over at
//! `websocket::upgrade`, TLS included. `connect` rejects a `wss://` URL with
//! an explicit error rather than silently downgrading.

#![allow(clippy::missing_safety_doc)]
#![allow(missing_docs)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::cast_lossless)]
#![allow(clippy::doc_markdown)]
#![allow(clippy::wildcard_imports)]

use std::collections::HashMap;
use std::net::TcpStream;
use std::os::raw::c_char;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use parking_lot::Mutex;

use gossamer_ws::{Message, WebSocket};

use crate::ws_upgrade::Transport;

type WsStream = Transport;

/// One registered connection. `Arc<Mutex<_>>` so a blocking `recv`
/// releases the registry lock before parking on the socket.
type WsConn = Arc<Mutex<WebSocket<WsStream>>>;

/// Process-global handle registry shared with every linked copy of the
/// runtime. `Option` so the `Mutex::new(None)` initialiser is const.
static WS_CONNS: Mutex<Option<HashMap<i64, WsConn>>> = Mutex::new(None);
static NEXT_WS_HANDLE: AtomicI64 = AtomicI64::new(1);

fn next_handle() -> i64 {
    NEXT_WS_HANDLE.fetch_add(1, Ordering::Relaxed)
}

/// # Safety
///
/// `p` is null or a live string body.
unsafe fn cstr_to_str(p: *const c_char) -> String {
    // SAFETY: this function's contract is the one the reader states for `p`.
    unsafe { crate::c_abi::gos_str_arg_string(p) }
}

/// Packs `Err(errors::Error)` as the runtime's `i128` Result.
fn ws_err(msg: &str) -> i128 {
    let err = crate::c_abi::errors::error_new_from_bytes(msg.as_bytes());
    super::result::gos_rt_result_new(1, err as i64)
}

fn conn_clone(h: i64) -> Option<WsConn> {
    let id = super::registry_key::key_id(h);
    WS_CONNS.lock().as_ref().and_then(|m| m.get(&id).cloned())
}

/// Removes the connection registered under `id`; its socket closes once no
/// call is still working on it.
fn retire_conn(id: i64) {
    if let Some(m) = WS_CONNS.lock().as_mut() {
        m.remove(&id);
    }
}

/// Registers `ws` and answers a handle owning the entry.
fn register_conn(ws: WebSocket<WsStream>) -> i64 {
    let id = next_handle();
    WS_CONNS
        .lock()
        .get_or_insert_with(HashMap::new)
        .insert(id, Arc::new(Mutex::new(ws)));
    super::registry_key::key_handle(id, retire_conn)
}

/// Wraps an accepted socket: completes the server handshake, registers
/// the connection, and dispatches the user handler `handler(env, handle)`
/// (a `fn handle(&self, ws: websocket::Conn)` Gossamer method), which
/// borrows the handle. The handler drives the blocking recv/send loop and
/// returns; the serve loop then gives back its share, closing the connection
/// unless the handler kept the handle. A handshake failure drops the socket
/// without invoking the handler.
///
/// # Safety
///
/// `env_addr` is a live handler environment and `fn_addr` the entry address of
/// its compiled `fn(env, ws)` method.
unsafe fn serve_ws_conn(mut stream: TcpStream, env_addr: usize, fn_addr: usize) {
    if gossamer_ws::server_accept(&mut stream).is_err() {
        return;
    }
    let handle = register_conn(WebSocket::server(Transport::fresh(Box::new(stream))));
    // `fn_addr` came from `gos_fn_addr("T::handle")` at the user's
    // `websocket::serve(addr, app)` call site; `env_addr` is the `&app`
    // pointer passed alongside. A `fn handle(&self, ws: websocket::Conn)`
    // Gossamer method lowers to a `void(ptr, i64)` C-ABI function.
    type WsHandlerFn = unsafe extern "C-unwind" fn(env: *mut u8, ws: i64);
    // SAFETY: this function's contract makes `fn_addr` a compiled
    // `fn(env, ws)` method.
    let handler: WsHandlerFn = unsafe { std::mem::transmute::<usize, WsHandlerFn>(fn_addr) };
    // SAFETY: this function's contract keeps `env_addr` live for the call.
    unsafe { handler(env_addr as *mut u8, handle) };
    if handle != 0 {
        // SAFETY: `register_conn` gave this loop the handle's one share.
        unsafe {
            super::rc::gos_rt_rc_release(std::ptr::with_exposed_provenance_mut(handle as usize));
        }
    }
}

/// `websocket::serve(addr, handler) -> Result<(), Error>`. Binds a TCP
/// listener, upgrades each connection to a WebSocket, and hands the connected
/// handle to the user handler on a bounded per-connection thread. It reuses
/// the HTTP server's admission and deadline configuration.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_ws_serve(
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
            Err(e) => return ws_err(&format!("websocket::serve: {e}")),
        };
        let env_addr = handler_env as usize;
        let fn_addr = handler_fn as usize;
        // SAFETY: the caller passes the live environment its handler takes (C-ABI contract).
        let _serving = unsafe { super::http_server::begin_serving(env_addr, fn_addr, false) };
        super::http_accept::accept_until_shutdown(
            listener,
            super::http_accept::Admission {
                home: super::http_server::ConnHome::Thread,
                shutdown: None,
                max_connections: None,
                serve: std::sync::Arc::new(move |accepted, _kit| {
                    // Frames are small and go out as they are sent.
                    let _ = accepted.stream.set_nodelay(true);
                    // SAFETY: the caller keeps the handler environment live while
                    // the server runs, and `handler_fn` is its compiled method.
                    unsafe { serve_ws_conn(accepted.stream, env_addr, fn_addr) };
                    super::http_conns::Served::Ended
                }),
            },
        );
    }
    super::result::gos_rt_result_new(0, 0)
}

/// `websocket::connect(url) -> Result<i64, Error>`. Connects to a
/// `ws://host:port/path` endpoint, performs the client-side upgrade, and
/// returns the connected handle. `wss://` (TLS) is rejected explicitly -
/// the plaintext registry does not yet carry a TLS transport.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_ws_serve_connect(url: *const c_char) -> i128 {
    ffi_entry!({
        // SAFETY: `url` is this shim's argument, as `cstr_to_str` requires (C-ABI contract).
        let url = unsafe { cstr_to_str(url) };
        match ws_client_connect(&url) {
            Ok(handle) => super::result::gos_rt_result_new(0, handle),
            Err(e) => ws_err(&format!("websocket::connect: {e}")),
        }
    })
}

/// Performs the client TCP connect + RFC 6455 upgrade against `url`.
fn ws_client_connect(url: &str) -> Result<i64, String> {
    let (authority, path) = gossamer_ws::parse_ws_url(url).map_err(|e| format!("{e}"))?;
    let mut stream =
        TcpStream::connect(&authority).map_err(|e| format!("connect {authority}: {e}"))?;
    gossamer_ws::client_handshake(&mut stream, &authority, &path).map_err(|e| format!("{e}"))?;
    Ok(register_conn(WebSocket::client(Transport::fresh(
        Box::new(stream),
    ))))
}

/// A share of a handler environment, given back when the handler is done
/// with it or will never run.
struct EnvShare(usize);

impl EnvShare {
    /// Takes a share of the environment at `env`.
    ///
    /// # Safety
    ///
    /// `env` is null or a live handler environment.
    unsafe fn retain(env: *mut u8) -> Self {
        // SAFETY: this function's contract makes `env` null or live.
        unsafe { super::rc::gos_rt_rc_retain(env) };
        Self(env.expose_provenance())
    }

    fn as_ptr(&self) -> *mut u8 {
        std::ptr::with_exposed_provenance_mut(self.0)
    }
}

impl Drop for EnvShare {
    fn drop(&mut self) {
        // SAFETY: `retain` took this share.
        unsafe { super::rc::gos_rt_rc_release(self.as_ptr()) };
    }
}

/// `websocket::upgrade(request, handler) -> Result<http::Response, Error>`.
/// Validates the request's WebSocket handshake and answers the `101
/// Switching Protocols` response; once the server writes it, the connection
/// the request arrived on becomes a WebSocket and `handler(env, ws)` runs with
/// it on the connection's goroutine. A request no server can hand over (one
/// built in memory, or one that arrived over HTTP/2) answers `Err`.
///
/// # Safety
///
/// `req` is null or a live request, `handler_env` null or a live handler
/// environment, and `handler_fn` the entry address of its compiled
/// `fn(env, ws)` method.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_ws_upgrade(
    req: *const super::http_client::GosHttpRequest,
    handler_env: *mut u8,
    handler_fn: i64,
) -> i128 {
    // SAFETY: this function's contract makes `req` null or a live request.
    let accepted = unsafe { super::http_ws_accept::gos_rt_ws_accept(req) };
    if super::result::gos_rt_result_disc(accepted) != 0 {
        return accepted;
    }
    // SAFETY: `req` is non-null, or `gos_rt_ws_accept` answered `Err` above.
    let Some(slot) = (unsafe { &*req }).upgrade.clone() else {
        // SAFETY: `accepted` is the `Ok` response `gos_rt_ws_accept` built.
        unsafe { super::http_server::drop_handler_result(accepted) };
        return ws_err(
            "websocket::upgrade: the request did not arrive on an HTTP/1.1 connection a server can hand over",
        );
    };
    // SAFETY: this function's contract makes `handler_env` null or live.
    let env = unsafe { EnvShare::retain(handler_env) };
    let fn_addr = handler_fn as usize;
    slot.offer(Box::new(move |transport: Transport| {
        type WsHandlerFn = unsafe extern "C-unwind" fn(env: *mut u8, ws: i64);
        // SAFETY: this function's contract makes `handler_fn` a compiled
        // `fn(env, ws)` method.
        let handler: WsHandlerFn = unsafe {
            std::mem::transmute::<*const (), WsHandlerFn>(std::ptr::with_exposed_provenance(
                fn_addr,
            ))
        };
        let handle = register_conn(WebSocket::server(transport));
        // The handler's panic ends this connection, as it ends a goroutine,
        // and the panic hook has already reported it.
        // SAFETY: `env` holds a share of the handler's environment, live for
        // the call, and `handle` is the connection this takeover registered.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            handler(env.as_ptr(), handle);
        }));
        drop(env);
        if handle != 0 {
            // SAFETY: `register_conn` gave this takeover the handle's one share.
            unsafe {
                super::rc::gos_rt_rc_release(std::ptr::with_exposed_provenance_mut(
                    handle as usize,
                ));
            }
        }
    }));
    accepted
}

/// `websocket::send_text(ws, s) -> Result<(), Error>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_ws_send_text(h: i64, s: *const c_char) -> i128 {
    ffi_entry!({
        let Some(conn) = conn_clone(h) else {
            return ws_err("send_text: stale handle");
        };
        // SAFETY: `s` is this shim's argument, as `cstr_to_str` requires (C-ABI contract).
        let text = unsafe { cstr_to_str(s) };
        let mut ws = conn.lock();
        match ws.send_text(&text) {
            Ok(()) => super::result::gos_rt_result_new(0, 0),
            Err(e) => ws_err(&format!("{e}")),
        }
    })
}

/// `websocket::send_binary(ws, data: [u8]) -> Result<(), Error>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_ws_send_binary(h: i64, data: *const super::vec::GosVec) -> i128 {
    ffi_entry!({
        let Some(conn) = conn_clone(h) else {
            return ws_err("send_binary: stale handle");
        };
        // SAFETY: `data` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `vec_bytes` accepts.
        let bytes = unsafe { crate::c_abi::vec::vec_bytes(data) };
        let mut ws = conn.lock();
        match ws.send_binary(&bytes) {
            Ok(()) => super::result::gos_rt_result_new(0, 0),
            Err(e) => ws_err(&format!("{e}")),
        }
    })
}

/// `websocket::recv(ws) -> Result<String, Error>`. Returns the next text
/// message (binary frames are surfaced UTF-8-lossy); transparently
/// answers ping/pong control frames. A peer close or an I/O error is an
/// `Err` - the loop's exit signal.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_ws_recv(h: i64) -> i128 {
    ffi_entry!({
        let Some(conn) = conn_clone(h) else {
            return ws_err("recv: stale handle");
        };
        let mut ws = conn.lock();
        loop {
            match ws.receive() {
                Ok(Message::Text(s)) => {
                    return super::result::gos_rt_result_new(
                        0,
                        super::string::alloc_cstring(s.as_bytes()) as i64,
                    );
                }
                Ok(Message::Binary(b)) => {
                    let s = String::from_utf8_lossy(&b);
                    return super::result::gos_rt_result_new(
                        0,
                        super::string::alloc_cstring(s.as_bytes()) as i64,
                    );
                }
                Ok(Message::Ping(_) | Message::Pong(_)) => {}
                Ok(Message::Close { code, reason }) => {
                    return ws_err(&format!("ws closed: {code} {reason}"));
                }
                Err(e) => return ws_err(&format!("{e}")),
            }
        }
    })
}

/// `websocket::close(ws) -> Result<(), Error>`. Sends a normal close
/// frame (best effort) and unregisters the handle.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_ws_close(h: i64) -> i128 {
    ffi_entry!({
        if let Some(conn) = conn_clone(h) {
            let _ = conn.lock().send_close(1000, "");
        }
        retire_conn(super::registry_key::key_id(h));
        super::result::gos_rt_result_new(0, 0)
    })
}
