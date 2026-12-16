//! `std::http::Server` builtins - the configurable server object.
//!
//! The server's limits and its bound listener live in
//! `gossamer_runtime::c_abi::http_server_handle`, the same state the
//! compiled tiers' shims read, so a `Server` configured in Gossamer
//! applies the same budgets under `gos run` and in a native build. Only
//! the accept loop differs: the VM answers each request on a goroutine
//! through its own dispatcher, exactly as `http::serve` does.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use gossamer_std::http as http_std;

use crate::builtins::{BuiltinFnPub, as_str, err_variant, ok_variant, value_to_int};
use crate::value::{NativeDispatch, RuntimeError, RuntimeResult, Value};

/// One configured server on the VM tier, held by every copy of its
/// handle and by its accept loop while it serves.
struct VmServer {
    config: parking_lot::Mutex<http_std::server::Config>,
    /// How long one request's context lives before it is cancelled.
    request_timeout_ms: std::sync::atomic::AtomicI64,
    listener: parking_lot::Mutex<Option<std::net::TcpListener>>,
    /// The TLS listeners `listen_tls` bound, each with its configuration.
    tls: parking_lot::Mutex<Vec<(std::net::TcpListener, gossamer_std::tls::ServerConfig)>>,
    bound_addr: parking_lot::Mutex<String>,
    shutdown: Arc<AtomicBool>,
    in_flight: Arc<InFlight>,
    /// The `on_panic` hook: called with the request, the panic's message
    /// and its call stack, it returns the response sent in place of the 500.
    on_panic: parking_lot::Mutex<Option<Value>>,
    /// Whether the program replaces the server while it runs, so a stopped
    /// server keeps nothing its hook captured.
    reloadable: AtomicBool,
}

/// Requests being answered, and the signal that the last one finished.
#[derive(Default)]
struct InFlight {
    count: parking_lot::Mutex<usize>,
    drained: parking_lot::Condvar,
}

impl InFlight {
    fn enter(&self) {
        *self.count.lock() += 1;
    }

    fn leave(&self) {
        let mut count = self.count.lock();
        *count -= 1;
        if *count == 0 {
            self.drained.notify_all();
        }
    }

    /// Waits until no request is in flight or `deadline` passes, answering
    /// whether the requests drained.
    fn drain_until(&self, deadline: std::time::Instant) -> bool {
        let mut count = self.count.lock();
        while *count > 0 {
            if self.drained.wait_until(&mut count, deadline).timed_out() {
                return *count == 0;
            }
        }
        true
    }
}

const SERVER_NAME: &str = "http::Server";
const SERVER_FIELD: &str = "__server";

/// The server a `Server` value holds.
///
/// The handle is a one-field struct rather than a bare value so the VM's
/// method dispatch resolves `s.listen(..)` through the receiver's type
/// name.
fn server_of(args: &[Value]) -> Option<Arc<VmServer>> {
    crate::value::handle_state(args.first()?, SERVER_NAME, SERVER_FIELD)
}

/// The receiver itself, which a setter answers so calls chain.
fn receiver(args: &[Value]) -> Value {
    args.first().cloned().unwrap_or(Value::Unit)
}

/// Milliseconds, clamped at zero. A negative budget is not a shorter one.
fn millis(value: i64) -> Option<std::time::Duration> {
    let ms = u64::try_from(value.max(0)).unwrap_or(0);
    (ms != 0).then(|| std::time::Duration::from_millis(ms))
}

/// A byte or connection budget, clamped at zero.
fn budget(value: i64) -> usize {
    usize::try_from(value.max(0)).unwrap_or(usize::MAX)
}

/// Registers the `http::Server` builtins.
pub(crate) fn install_http_server(globals: &mut Vec<(&'static str, Value)>) {
    let methods: &[(&str, BuiltinFnPub)] = &[
        ("read_header_timeout_ms", builtin_read_header_timeout_ms),
        ("read_body_timeout_ms", builtin_read_body_timeout_ms),
        ("write_timeout_ms", builtin_write_timeout_ms),
        ("idle_timeout_ms", builtin_idle_timeout_ms),
        ("max_header_bytes", builtin_max_header_bytes),
        ("max_body_bytes", builtin_max_body_bytes),
        ("max_connections", builtin_max_connections),
        ("request_timeout_ms", builtin_request_timeout_ms),
        ("reloadable", builtin_reloadable),
        ("server_name", builtin_server_name),
        ("listen", builtin_listen),
        ("listen_tls", builtin_listen_tls),
        ("addr", builtin_addr),
        ("shutdown", builtin_shutdown),
        ("new", builtin_new),
    ];
    // A method call resolves through the receiver's type name, which is
    // module-qualified so a program's own `Server` never answers for it; the
    // path call `http::Server::new()` uses the same key.
    let mut entries: Vec<(&'static str, BuiltinFnPub)> = Vec::with_capacity(methods.len());
    for &(method, call) in methods {
        entries.push((
            Box::leak(format!("http::Server::{method}").into_boxed_str()),
            call,
        ));
    }
    entries.push(("__gos_http_server_on_panic_raw", builtin_on_panic_raw));
    for (name, call) in entries {
        globals.push((name, crate::builtins::builtin_pub(name, call)));
    }
}

/// `__gos_http_server_on_panic_raw(server, hook)`, behind `server.on_panic(f)`.
fn builtin_on_panic_raw(args: &[Value]) -> RuntimeResult<Value> {
    if let Some(server) = server_of(args) {
        *server.on_panic.lock() = args.get(1).cloned();
    }
    Ok(Value::Unit)
}

fn builtin_new(_args: &[Value]) -> RuntimeResult<Value> {
    let server = VmServer {
        config: parking_lot::Mutex::new(http_std::server::Config::default()),
        request_timeout_ms: std::sync::atomic::AtomicI64::new(0),
        listener: parking_lot::Mutex::new(None),
        tls: parking_lot::Mutex::new(Vec::new()),
        bound_addr: parking_lot::Mutex::new(String::new()),
        shutdown: Arc::new(AtomicBool::new(false)),
        in_flight: Arc::new(InFlight::default()),
        on_panic: parking_lot::Mutex::new(None),
        reloadable: AtomicBool::new(false),
    };
    Ok(crate::value::state_handle(
        SERVER_NAME,
        SERVER_FIELD,
        Arc::new(server),
    ))
}

/// Applies one limit and answers the server, so the setters chain.
fn set_limit(
    args: &[Value],
    apply: impl FnOnce(&mut http_std::server::Config, i64),
) -> RuntimeResult<Value> {
    let value = args.get(1).and_then(value_to_int).unwrap_or(0);
    if let Some(server) = server_of(args) {
        apply(&mut server.config.lock(), value);
    }
    Ok(receiver(args))
}

fn builtin_read_header_timeout_ms(args: &[Value]) -> RuntimeResult<Value> {
    set_limit(args, |c, v| c.read_header_timeout = millis(v))
}

fn builtin_read_body_timeout_ms(args: &[Value]) -> RuntimeResult<Value> {
    set_limit(args, |c, v| c.read_body_timeout = millis(v))
}

fn builtin_write_timeout_ms(args: &[Value]) -> RuntimeResult<Value> {
    set_limit(args, |c, v| c.write_timeout = millis(v))
}

fn builtin_idle_timeout_ms(args: &[Value]) -> RuntimeResult<Value> {
    set_limit(args, |c, v| c.idle_timeout = millis(v))
}

fn builtin_max_header_bytes(args: &[Value]) -> RuntimeResult<Value> {
    set_limit(args, |c, v| c.max_header_bytes = budget(v))
}

fn builtin_max_body_bytes(args: &[Value]) -> RuntimeResult<Value> {
    set_limit(args, |c, v| c.max_body_bytes = budget(v))
}

fn builtin_max_connections(args: &[Value]) -> RuntimeResult<Value> {
    set_limit(args, |c, v| c.max_connections = Some(budget(v).max(1)))
}

/// The VM always frees the handler with its server, so this does nothing.
fn builtin_reloadable(args: &[Value]) -> RuntimeResult<Value> {
    if let Some(server) = server_of(args) {
        let on = matches!(args.get(1), Some(Value::Bool(true)));
        server.reloadable.store(on, Ordering::Release);
    }
    Ok(receiver(args))
}

fn builtin_request_timeout_ms(args: &[Value]) -> RuntimeResult<Value> {
    let ms = args.get(1).and_then(value_to_int).unwrap_or(0).max(0);
    if let Some(server) = server_of(args) {
        server.request_timeout_ms.store(ms, Ordering::Release);
    }
    Ok(receiver(args))
}

fn builtin_server_name(args: &[Value]) -> RuntimeResult<Value> {
    let name = as_str(args.get(1).unwrap_or(&Value::Unit))
        .unwrap_or("")
        .to_string();
    if let Some(server) = server_of(args) {
        server.config.lock().server_name = (!name.is_empty()).then_some(name);
    }
    Ok(receiver(args))
}

fn builtin_listen(args: &[Value]) -> RuntimeResult<Value> {
    let addr = as_str(args.get(1).unwrap_or(&Value::Unit))
        .unwrap_or("0.0.0.0:8080")
        .to_string();
    let Some(server) = server_of(args) else {
        return Ok(err_variant("http::Server::listen: stale server handle"));
    };
    match gossamer_runtime::listen::bind_tcp(&addr) {
        Ok(listener) => {
            let bound = listener
                .local_addr()
                .map_or_else(|_| addr.clone(), |a| a.to_string());
            *server.bound_addr.lock() = bound;
            *server.listener.lock() = Some(listener);
            Ok(ok_variant(Value::Unit))
        }
        Err(e) => Ok(err_variant(format!("http::Server::listen: {e}"))),
    }
}

/// `server.listen_tls(addr, config)`, after the front end has read the
/// configuration's registry id: binds a TLS listener now; `serve` answers it
/// with the same handler as the plain one.
fn builtin_listen_tls(args: &[Value]) -> RuntimeResult<Value> {
    let addr = as_str(args.get(1).unwrap_or(&Value::Unit))
        .unwrap_or("0.0.0.0:8443")
        .to_string();
    let Some(server) = server_of(args) else {
        return Ok(err_variant("http::Server::listen_tls: stale server handle"));
    };
    let Some(Value::Int(id)) = args.get(2) else {
        return Ok(err_variant(
            "http::Server::listen_tls: expected a tls::ServerConfig",
        ));
    };
    let Some(config) = gossamer_std::tls::ServerConfig::live(*id) else {
        return Ok(err_variant(
            "http::Server::listen_tls: the configuration was released",
        ));
    };
    match gossamer_runtime::listen::bind_tcp(&addr) {
        Ok(listener) => {
            server.tls.lock().push((listener, config));
            Ok(ok_variant(Value::Unit))
        }
        Err(e) => Ok(err_variant(format!("http::Server::listen_tls: {e}"))),
    }
}

fn builtin_addr(args: &[Value]) -> RuntimeResult<Value> {
    let text = server_of(args).map_or_else(String::new, |s| s.bound_addr.lock().clone());
    Ok(Value::String(text.into()))
}

fn builtin_shutdown(args: &[Value]) -> RuntimeResult<Value> {
    let deadline_ms = args.get(1).and_then(value_to_int).unwrap_or(0).max(0);
    let Some(server) = server_of(args) else {
        return Ok(Value::Bool(false));
    };
    server.shutdown.store(true, Ordering::Release);
    server.config.lock().shutdown.store(true, Ordering::Release);
    // The acceptor is blocked in `accept()`; a self-connect wakes it so it
    // observes the flag instead of waiting for the next client.
    let addr = server.bound_addr.lock().clone();
    if let Ok(sock) = addr.parse::<std::net::SocketAddr>() {
        let _ = std::net::TcpStream::connect_timeout(&sock, std::time::Duration::from_millis(200));
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(deadline_ms as u64);
    Ok(Value::Bool(server.in_flight.drain_until(deadline)))
}

/// `server.serve(handler) -> Result<(), errors::Error>` - accepts on the
/// listener `listen` bound, answering each request on its own goroutine.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn native_http_server_serve(
    dispatch: &mut dyn NativeDispatch,
    args: &[Value],
) -> RuntimeResult<Value> {
    if args.len() < 2 {
        return Err(RuntimeError::Arity {
            expected: 2,
            found: args.len(),
        });
    }
    let handler = args[1].clone();
    let Some(server) = server_of(args) else {
        return Ok(err_variant("http::Server::serve: stale server handle"));
    };
    let listener = server.listener.lock().take();
    let tls = std::mem::take(&mut *server.tls.lock());
    if listener.is_none() && tls.is_empty() {
        return Ok(err_variant("http::Server::serve: call listen(addr) first"));
    }
    let config = server.config.lock().clone();
    let request_timeout_ms = server.request_timeout_ms.load(Ordering::Acquire);
    let on_panic = server.on_panic.lock().clone();
    gossamer_runtime::c_abi::lifecycle::register_shutdown_flag(&config.shutdown);
    let in_flight = Arc::clone(&server.in_flight);
    let (target, leading) = crate::value::SpawnTarget::for_handler(&handler);
    let result = http_std::server::run_dispatch_listeners(
        listener,
        tls,
        &config,
        |request, sink| {
            let method = request.method.as_str().to_string();
            let path = request.path.clone();
            let (context, context_id) = match crate::stdlib_builtins::context::timed_request_context(
                request_timeout_ms,
                Some(request.context.clone()),
            ) {
                Ok(opened) => opened,
                Err(e) => {
                    sink.send(crate::builtins::handler_outcome_to_response(
                        Err(e),
                        &method,
                        &path,
                    ));
                    return;
                }
            };
            let mut call_args = leading.clone();
            let request = crate::builtins::request_to_value_with_context(&request, context);
            call_args.push(request.clone());
            in_flight.enter();
            let done = Arc::clone(&in_flight);
            let answer = move |outcome, recovered| {
                sink.send(crate::builtins::recovered_response(
                    outcome, recovered, &method, &path,
                ));
                crate::stdlib_builtins::context::cancel_request_context(context_id);
                done.leave();
            };
            match &on_panic {
                Some(hook) => dispatch.spawn_with_recovery(
                    target.clone(),
                    call_args,
                    (hook.clone(), vec![request]),
                    Box::new(answer),
                ),
                None => dispatch.spawn_with_outcome(
                    target.clone(),
                    call_args,
                    Box::new(move |outcome| answer(outcome, None)),
                ),
            }
        },
    );
    // A reloadable server gives up its panic hook when it stops, as the
    // compiled tiers do.
    if server.reloadable.load(Ordering::Acquire) {
        server.on_panic.lock().take();
    }
    match result {
        Ok(()) => Ok(ok_variant(Value::Unit)),
        Err(e) => Ok(err_variant(format!("http::Server::serve: {e}"))),
    }
}
