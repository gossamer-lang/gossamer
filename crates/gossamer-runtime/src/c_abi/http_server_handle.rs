#![allow(clippy::missing_safety_doc)]
#![allow(missing_docs)]

//! `std::http::Server` - the configurable server object.
//!
//! `http::serve(addr, handler)` is the one-line shape and keeps every
//! default. A deployment that needs a header deadline, a body budget
//! larger than the default, its bound address read back, or a shutdown it
//! can drive builds a `Server` instead:
//!
//! ```text
//! let s = http::Server::new()
//!     .read_header_timeout_ms(5000)
//!     .max_body_bytes(20 * 1024 * 1024)
//! s.listen("127.0.0.1:0")?
//! println!("listening on {}", s.addr())
//! s.serve(app)?
//! ```
//!
//! `listen` binds before `serve` blocks, so the address is readable
//! immediately - which is what lets a test bind port 0 and still know
//! where to send its request.

use std::os::raw::c_char;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::Mutex;

use super::http_server::ServerLimits;

/// One configured server: its limits, its bound listener, and the state a
/// shutdown drains against.
pub struct GosHttpServer {
    limits: Mutex<ServerLimits>,
    listener: Mutex<Option<std::net::TcpListener>>,
    /// The TLS listeners `listen_tls` bound: each listener, its live
    /// configuration's registry id, and its bound address.
    tls: Mutex<Vec<(std::net::TcpListener, i64, String)>>,
    /// The addresses of the TLS listeners `serve` accepts on, which a
    /// shutdown wakes.
    tls_bound: Mutex<Vec<String>>,
    bound_addr: Mutex<String>,
    shutdown: Arc<AtomicBool>,
    conns: Arc<super::http_server::OpenConns>,
}

impl GosHttpServer {
    fn new() -> Self {
        Self {
            limits: Mutex::new(ServerLimits::default()),
            listener: Mutex::new(None),
            tls: Mutex::new(Vec::new()),
            tls_bound: Mutex::new(Vec::new()),
            bound_addr: Mutex::new(String::new()),
            shutdown: Arc::new(AtomicBool::new(false)),
            conns: Arc::default(),
        }
    }
}

/// Live servers by handle. A handle is an index, never a pointer, so a
/// stale one is refused rather than dereferenced.
fn registry() -> &'static Mutex<Vec<Arc<GosHttpServer>>> {
    static REGISTRY: std::sync::OnceLock<Mutex<Vec<Arc<GosHttpServer>>>> =
        std::sync::OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Vec::new()))
}

fn server_at(handle: i64) -> Option<Arc<GosHttpServer>> {
    let index = usize::try_from(handle).ok()?;
    registry().lock().get(index).map(Arc::clone)
}

fn err_result(message: &str) -> i128 {
    let err = crate::c_abi::errors::error_new_from_bytes(message.as_bytes());
    crate::c_abi::result::pack_result(1, err as i64)
}

/// `http::Server::new() -> Server` - a server carrying every default.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_http_server_new() -> i64 {
    ffi_entry!({
        let mut servers = registry().lock();
        servers.push(Arc::new(GosHttpServer::new()));
        i64::try_from(servers.len() - 1).unwrap_or(-1)
    })
}

/// Sets one integer limit and answers the server, so the setters chain.
fn set_limit(handle: i64, apply: impl FnOnce(&mut ServerLimits)) -> i64 {
    if let Some(server) = server_at(handle) {
        apply(&mut server.limits.lock());
    }
    handle
}

/// Milliseconds, clamped at zero. A negative budget is not a shorter one.
fn millis(value: i64) -> u64 {
    u64::try_from(value.max(0)).unwrap_or(0)
}

/// A byte or connection budget, clamped at zero.
fn budget(value: i64) -> usize {
    usize::try_from(value.max(0)).unwrap_or(usize::MAX)
}

/// `server.read_header_timeout_ms(ms)` - how long the request line plus
/// header block has to arrive. Zero disables it. This is the slowloris
/// bound: a socket idle timeout does not stop a client that trickles one
/// header every 25 seconds.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_http_server_read_header_timeout_ms(handle: i64, ms: i64) -> i64 {
    ffi_entry!({ set_limit(handle, |l| l.read_header_timeout_ms = millis(ms)) })
}

/// `server.read_body_timeout_ms(ms)` - how long the body has to arrive
/// after the headers. Kept separate so a long upload does not have to buy
/// a long header window.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_http_server_read_body_timeout_ms(handle: i64, ms: i64) -> i64 {
    ffi_entry!({ set_limit(handle, |l| l.read_body_timeout_ms = millis(ms)) })
}

/// `server.write_timeout_ms(ms)` - how long a response has to reach a peer
/// that stopped reading.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_http_server_write_timeout_ms(handle: i64, ms: i64) -> i64 {
    ffi_entry!({ set_limit(handle, |l| l.write_timeout_ms = millis(ms)) })
}

/// `server.idle_timeout_ms(ms)` - how long a keep-alive connection may sit
/// between requests.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_http_server_idle_timeout_ms(handle: i64, ms: i64) -> i64 {
    ffi_entry!({ set_limit(handle, |l| l.idle_timeout_ms = millis(ms)) })
}

/// `server.max_header_bytes(n)` - largest accepted header block; past it
/// the answer is 431.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_http_server_max_header_bytes(handle: i64, n: i64) -> i64 {
    ffi_entry!({ set_limit(handle, |l| l.max_header_bytes = budget(n)) })
}

/// `server.max_body_bytes(n)` - largest accepted body; past it the answer
/// is 413. The default is 1 MiB, which an application accepting a photo, a
/// PDF, or a CSV import raises here.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_http_server_max_body_bytes(handle: i64, n: i64) -> i64 {
    ffi_entry!({ set_limit(handle, |l| l.max_body_bytes = budget(n)) })
}

/// `server.max_connections(n)` - largest number of live connections; past
/// it the answer is 503. A server that never calls this has no limit.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_http_server_max_connections(handle: i64, n: i64) -> i64 {
    ffi_entry!({ set_limit(handle, |l| l.max_connections = Some(budget(n).max(1))) })
}

/// `server.reloadable(on)`: set for a server that will be replaced while the
/// process runs, such as a development server. Its handler is then freed when
/// it stops. Otherwise the handler is kept until exit, which makes requests
/// faster.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_http_server_reloadable(handle: i64, on: i64) -> i64 {
    ffi_entry!({ set_limit(handle, |l| l.reloadable = on != 0) })
}

/// Whether the server is reloadable. Always false for -1, which means there is
/// no server object.
/// `__gos_http_server_on_panic_raw(server, hook)`, behind
/// `server.on_panic(f)`: the hook builds the response for a request whose
/// handler panicked.
/// The server keeps a reference to `env` and releases the hook it replaces.
///
/// # Safety
///
/// `env` is a live counted closure environment compiled as the server's
/// panic hook.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_server_on_panic(handle: i64, env: *mut u8) -> i64 {
    ffi_entry!({
        let Some(server) = server_at(handle) else {
            return handle;
        };
        if !env.is_null() {
            // SAFETY: `env` is a live counted environment (contract).
            unsafe { super::rc::gos_rt_rc_retain(env) };
        }
        let previous = std::mem::replace(&mut server.limits.lock().on_panic, env as usize);
        if previous != 0 {
            // SAFETY: `previous` is the environment an earlier call added a reference to.
            unsafe { super::rc::gos_rt_rc_release(previous as *mut u8) };
        }
        handle
    })
}

pub(super) fn is_reloadable(handle: i64) -> bool {
    server_at(handle).is_some_and(|server| server.limits.lock().reloadable)
}

/// `server.request_timeout_ms(ms)` - how long a request's context lives
/// before it is cancelled. Zero leaves the request uncancelled by time; it
/// still ends when the handler returns, the peer disconnects, or shutdown
/// begins.
///
/// This is a deadline the handler observes, not a kill: a handler that
/// never looks at its context runs to completion. Pass it to whatever
/// should stop with the request - a query, an outbound call, a spawned
/// worker - and those stop on time.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_http_server_request_timeout_ms(handle: i64, ms: i64) -> i64 {
    ffi_entry!({ set_limit(handle, |l| l.request_timeout_ms = millis(ms)) })
}

/// `server.server_name(name)` - the `Server` response header, or none when
/// empty.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_server_server_name(handle: i64, name: *const c_char) -> i64 {
    ffi_entry!({
        let text = if name.is_null() {
            String::new()
        } else {
            // SAFETY: `name` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(name) }
        };
        set_limit(handle, move |l| l.server_name = text)
    })
}

/// `server.listen(addr) -> Result<(), errors::Error>` - binds now, so the
/// bound address is readable before `serve` blocks.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_server_listen(handle: i64, addr: *const c_char) -> i128 {
    ffi_entry!({
        let Some(server) = server_at(handle) else {
            return err_result("http::Server::listen: stale server handle");
        };
        let addr_s = if addr.is_null() {
            "0.0.0.0:8080".to_string()
        } else {
            // SAFETY: `addr` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(addr) }
        };
        let listener = match crate::listen::bind_tcp(&addr_s) {
            Ok(l) => l,
            Err(e) => return err_result(&format!("http::Server::listen: {e}")),
        };
        let bound = listener
            .local_addr()
            .map_or_else(|_| addr_s.clone(), |a| a.to_string());
        *server.bound_addr.lock() = bound;
        *server.listener.lock() = Some(listener);
        crate::c_abi::result::pack_result(0, 0)
    })
}

/// `server.listen_tls(addr, config)`, after the front end has read the
/// configuration's registry id: binds a TLS listener now; `serve` answers it
/// with the same handler and budgets as the plain one.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_server_listen_tls(
    handle: i64,
    addr: *const c_char,
    config_id: i64,
) -> i128 {
    ffi_entry!({
        let Some(server) = server_at(handle) else {
            return err_result("http::Server::listen_tls: stale server handle");
        };
        if crate::tls_server::live(config_id).is_none() {
            return err_result("http::Server::listen_tls: the configuration was released");
        }
        let addr_s = if addr.is_null() {
            "0.0.0.0:8443".to_string()
        } else {
            // SAFETY: `addr` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(addr) }
        };
        let listener = match crate::listen::bind_tcp(&addr_s) {
            Ok(l) => l,
            Err(e) => return err_result(&format!("http::Server::listen_tls: {e}")),
        };
        let bound = listener
            .local_addr()
            .map_or_else(|_| addr_s.clone(), |a| a.to_string());
        server.tls.lock().push((listener, config_id, bound));
        crate::c_abi::result::pack_result(0, 0)
    })
}

/// `server.addr() -> String` - the address the listener bound, or `""`
/// before `listen`. Binding port 0 and reading it back is how a test
/// finds a free port without racing another test for one.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_http_server_addr(handle: i64) -> *mut c_char {
    ffi_entry!({
        let text = server_at(handle).map_or_else(String::new, |s| s.bound_addr.lock().clone());
        crate::c_abi::string::alloc_cstring(text.as_bytes())
    })
}

/// `server.serve(handler) -> Result<(), errors::Error>` - accepts until
/// shutdown. Binds `addr` first when `listen` was not called.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_server_serve(
    handle: i64,
    handler_env: *mut u8,
    handler_fn: i64,
) -> i128 {
    ffi_entry!({
        let Some(server) = server_at(handle) else {
            return err_result("http::Server::serve: stale server handle");
        };
        let listener = server.listener.lock().take();
        let tls = std::mem::take(&mut *server.tls.lock());
        if listener.is_none() && tls.is_empty() {
            return err_result("http::Server::serve: call listen(addr) first");
        }
        let limits = server.limits.lock().clone();
        let env_addr = handler_env as usize;
        let fn_addr = handler_fn as usize;
        // SAFETY: the caller passes the live environment its handler takes (C-ABI contract).
        let _serving =
            unsafe { super::http_server::begin_serving(env_addr, fn_addr, limits.reloadable) };
        let gate = std::sync::Arc::new(super::http_server::RequestGate {
            shutdown: Arc::clone(&server.shutdown),
            conns: Arc::clone(&server.conns),
        });
        // Each TLS listener accepts on a thread of its own and feeds the same
        // handler, under the same limits and request gate.
        let mut tls_loops = Vec::new();
        server
            .tls_bound
            .lock()
            .extend(tls.iter().map(|(_, _, addr)| addr.clone()));
        for (tls_listener, config_id, _) in tls {
            let Some(live) = crate::tls_server::live(config_id) else {
                return err_result("http::Server::serve: a TLS configuration was released");
            };
            let limits = limits.clone();
            let shutdown = Arc::clone(&server.shutdown);
            let gate = Arc::clone(&gate);
            tls_loops.push(std::thread::spawn(move || {
                super::http_server::accept_serve_with(
                    tls_listener,
                    &limits,
                    &shutdown,
                    move |stream, peer, limits| {
                        // SAFETY: the caller keeps the handler environment live
                        // while the server runs, and `handler_fn` is its
                        // compiled method.
                        unsafe {
                            super::http_server::serve_tls_one_connection(
                                stream,
                                peer,
                                limits,
                                &gate,
                                env_addr,
                                fn_addr,
                                live.current(),
                            );
                        }
                    },
                )
            }));
        }
        let served = match listener {
            Some(listener) => {
                let gate = Arc::clone(&gate);
                super::http_server::accept_serve_with(
                    listener,
                    &limits,
                    &server.shutdown,
                    move |stream, peer, limits| {
                        // SAFETY: the caller keeps the handler environment live
                        // while the server runs, and `handler_fn` is its
                        // compiled method.
                        unsafe {
                            super::http_server::serve_one_connection(
                                stream, peer, limits, &gate, env_addr, fn_addr,
                            );
                        }
                    },
                )
            }
            None => true,
        };
        let mut served = served;
        for tls_loop in tls_loops {
            served &= tls_loop.join().unwrap_or(false);
        }
        // The server has stopped serving: a connection waiting between
        // requests closes now and one answering a request closes after its
        // response. The handler and the hook outlive every connection.
        server.shutdown.store(true, Ordering::SeqCst);
        server.conns.close_idle();
        server.conns.wait_drained();
        // A reloadable server gives up its panic hook when it stops, as its
        // caller gives up the handler, so a replaced server keeps nothing the
        // hook captured.
        if limits.reloadable {
            let hook = std::mem::take(&mut server.limits.lock().on_panic);
            if hook != 0 {
                // SAFETY: `hook` is the environment `gos_rt_http_server_on_panic` added a reference to,
                // and no connection of this server runs any more.
                unsafe { super::rc::gos_rt_rc_release(hook as *mut u8) };
            }
        }
        if !served {
            return err_result("http::Server::serve: the listener stopped accepting");
        }
        crate::c_abi::result::pack_result(0, 0)
    })
}

/// `server.shutdown(deadline_ms) -> bool` - stops accepting, then waits
/// for in-flight requests to finish. A keep-alive connection waiting
/// between requests is not one.
///
/// Answers whether the drain completed: `false` means the deadline
/// elapsed with requests still running, which is the caller's cue to
/// report it rather than exit believing the drain was clean.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_http_server_shutdown(handle: i64, deadline_ms: i64) -> i64 {
    ffi_entry!({
        let Some(server) = server_at(handle) else {
            return 0;
        };
        // Sequentially consistent with a connection's idle check (see
        // `RequestGate::closing`).
        server.shutdown.store(true, Ordering::SeqCst);
        server.conns.close_idle();
        // The acceptor is blocked in `accept()`; a self-connect wakes it
        // so it observes the flag instead of waiting for the next client.
        let mut addrs = vec![server.bound_addr.lock().clone()];
        addrs.extend(server.tls.lock().iter().map(|(_, _, addr)| addr.clone()));
        addrs.extend(server.tls_bound.lock().iter().cloned());
        for addr in addrs {
            if let Ok(sock) = addr.parse::<std::net::SocketAddr>() {
                let _ = std::net::TcpStream::connect_timeout(
                    &sock,
                    std::time::Duration::from_millis(200),
                );
            }
        }
        let deadline = crate::platform::Instant::now()
            + std::time::Duration::from_millis(deadline_ms.max(0) as u64);
        while server.conns.busy() > 0 {
            if crate::platform::Instant::now() >= deadline {
                return 0;
            }
            crate::platform::sleep(std::time::Duration::from_millis(5));
        }
        1
    })
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    use super::*;

    /// Starts a server set up by `configure`, calls `run` with its address, then
    /// shuts it down.
    fn with_server(configure: impl FnOnce(i64), run: impl FnOnce(&str)) {
        let handle = gos_rt_http_server_new();
        configure(handle);
        let addr = crate::c_abi::string::test_gos_str("127.0.0.1:0");
        // SAFETY: `addr` is a live Gossamer string for the call.
        let listened = unsafe { gos_rt_http_server_listen(handle, addr) };
        assert_eq!(crate::c_abi::result::gos_rt_result_disc(listened), 0);
        let bound = server_at(handle)
            .expect("server is live")
            .bound_addr
            .lock()
            .clone();
        // SAFETY: a zero handler address serves the built-in static response,
        // which reads no environment.
        let serving = std::thread::spawn(move || unsafe {
            gos_rt_http_server_serve(handle, std::ptr::null_mut(), 0)
        });
        run(&bound);
        assert_eq!(gos_rt_http_server_shutdown(handle, 1000), 1);
        let served = serving.join().expect("serve returns");
        assert_eq!(crate::c_abi::result::gos_rt_result_disc(served), 0);
    }

    fn read_answer(client: &mut std::net::TcpStream) -> Vec<u8> {
        let mut answer = vec![0u8; super::super::http_server::STATIC_OK_RESPONSE.len()];
        client.read_exact(&mut answer).expect("an answer arrives");
        answer
    }

    #[test]
    #[cfg_attr(miri, ignore)] // binds a loopback socket; Miri has no socket syscalls
    fn a_connection_idle_past_its_limit_is_closed() {
        with_server(
            |server| {
                gos_rt_http_server_idle_timeout_ms(server, 50);
            },
            |addr| {
                let mut client = std::net::TcpStream::connect(addr).expect("server accepts");
                for _ in 0..2 {
                    client
                        .write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
                        .expect("a request is sent");
                    assert!(read_answer(&mut client).starts_with(b"HTTP/1.1 200"));
                }
                let mut rest = Vec::new();
                client.read_to_end(&mut rest).expect("the server closes");
                assert!(rest.is_empty());
            },
        );
    }

    // Each byte arrives in time, but the whole head does not.
    #[test]
    #[cfg_attr(miri, ignore)] // binds a loopback socket; Miri has no socket syscalls
    fn a_request_head_sent_a_byte_at_a_time_is_held_to_one_limit() {
        with_server(
            |server| {
                gos_rt_http_server_read_header_timeout_ms(server, 200);
            },
            |addr| {
                let mut client = std::net::TcpStream::connect(addr).expect("server accepts");
                let started = std::time::Instant::now();
                let refused = (0..400).any(|_| {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    client.write_all(b"G").is_err()
                });
                assert!(refused, "the server closes a head that never ends");
                assert!(started.elapsed() >= std::time::Duration::from_millis(150));
            },
        );
    }

    #[test]
    #[cfg_attr(miri, ignore)] // binds a loopback socket; Miri has no socket syscalls
    fn shutdown_closes_a_kept_alive_connection_between_requests() {
        let handle = gos_rt_http_server_new();
        let addr = crate::c_abi::string::test_gos_str("127.0.0.1:0");
        // SAFETY: `addr` is a live Gossamer string for the call.
        let listened = unsafe { gos_rt_http_server_listen(handle, addr) };
        assert_eq!(crate::c_abi::result::gos_rt_result_disc(listened), 0);
        let bound = server_at(handle)
            .expect("server is live")
            .bound_addr
            .lock()
            .clone();
        // SAFETY: a zero handler address serves the built-in static response,
        // which reads no environment.
        let serving = std::thread::spawn(move || unsafe {
            gos_rt_http_server_serve(handle, std::ptr::null_mut(), 0)
        });
        let request = b"GET / HTTP/1.1\r\nHost: x\r\n\r\n";
        let mut client = std::net::TcpStream::connect(&bound).expect("server accepts");
        client.write_all(request).expect("first request is sent");
        let mut first = vec![0u8; super::super::http_server::STATIC_OK_RESPONSE.len()];
        client
            .read_exact(&mut first)
            .expect("first response arrives");
        assert!(first.starts_with(b"HTTP/1.1 200"));

        assert_eq!(gos_rt_http_server_shutdown(handle, 1000), 1);
        let _ = client.write_all(request);
        let mut after = Vec::new();
        let _ = client.read_to_end(&mut after);
        assert!(
            after.is_empty(),
            "a request sent after shutdown must not be answered: {}",
            String::from_utf8_lossy(&after)
        );
        let served = serving.join().expect("serve returns");
        assert_eq!(crate::c_abi::result::gos_rt_result_disc(served), 0);
    }
}
