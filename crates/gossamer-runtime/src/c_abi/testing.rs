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

use std::collections::HashMap;
use std::os::raw::c_char;
use std::sync::{Mutex, OnceLock};

/// Process-scoped static responders keyed by their immutable response.
///
/// Source benchmarks call `httptest::server` repeatedly while calibrating.
/// Reusing an identical responder keeps that benchmark focused on client
/// transport work instead of accumulating one detached accept thread per
/// sample.
static HTTP_TEST_SERVERS: OnceLock<Mutex<HashMap<(u16, String), String>>> = OnceLock::new();

/// What a test run's assertions recorded since the tally was last taken:
/// every `assert` that held in a test build and every `testing::check*`, the
/// failures among the checks (an `assert` that fails panics instead), and the
/// first failure's message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TestTally {
    /// Assertions observed.
    pub assertions: u32,
    /// The checks among them that failed.
    pub failures: u32,
    /// The first failure's message; later failures are counted only.
    pub first_failure: Option<String>,
}

impl TestTally {
    fn observe(&mut self, ok: bool, message: impl FnOnce() -> String) {
        self.assertions += 1;
        if !ok {
            self.failures += 1;
            if self.first_failure.is_none() {
                self.first_failure = Some(message());
            }
        }
    }
}

/// A tally several threads count into together.
pub type TallySink = std::sync::Arc<parking_lot::Mutex<TestTally>>;

/// The tally of a program that installs no sink: a native test binary runs
/// one test at a time, and every goroutine of that test counts toward it.
static PROCESS_TALLY: parking_lot::Mutex<TestTally> = parking_lot::const_mutex(TestTally {
    assertions: 0,
    failures: 0,
    first_failure: None,
});

thread_local! {
    /// The sink this thread counts into, when one is installed: the VM's test
    /// runner gives each test its own, and a VM goroutine counts into the
    /// sink of the thread that spawned it.
    static THREAD_SINK: std::cell::RefCell<Option<TallySink>> =
        const { std::cell::RefCell::new(None) };
}

/// The tally [`gos_rt_test_take_tally`] last took, read part by part.
static TAKEN_TALLY: parking_lot::Mutex<TestTally> = parking_lot::const_mutex(TestTally {
    assertions: 0,
    failures: 0,
    first_failure: None,
});

fn with_tally<R>(f: impl FnOnce(&mut TestTally) -> R) -> R {
    let sink = THREAD_SINK.with(|cell| cell.borrow().clone());
    match sink {
        Some(sink) => f(&mut sink.lock()),
        None => f(&mut PROCESS_TALLY.lock()),
    }
}

/// Records one assertion; `message` is read only for the first failure.
pub fn observe_assertion(ok: bool, message: impl FnOnce() -> String) {
    with_tally(|tally| tally.observe(ok, message));
}

/// Answers the tally recorded since the last take, and starts it over.
pub fn take_test_tally() -> TestTally {
    with_tally(std::mem::take)
}

/// The sink this thread counts into, for a goroutine it spawns to share.
pub fn current_tally_sink() -> Option<TallySink> {
    THREAD_SINK.with(|cell| cell.borrow().clone())
}

/// Counts this thread's assertions into `sink` (the process tally for
/// `None`) until the guard drops.
pub fn enter_tally_sink(sink: Option<TallySink>) -> TallySinkGuard {
    TallySinkGuard(THREAD_SINK.with(|cell| cell.replace(sink)))
}

/// Gives this thread a fresh sink of its own, so a goroutine an earlier test
/// left running keeps counting into that test's tally, not the next one.
pub fn begin_test_tally() {
    THREAD_SINK.with(|cell| *cell.borrow_mut() = Some(TallySink::default()));
}

/// Restores the sink a thread counted into before [`enter_tally_sink`].
pub struct TallySinkGuard(Option<TallySink>);

impl Drop for TallySinkGuard {
    fn drop(&mut self) {
        let previous = self.0.take();
        THREAD_SINK.with(|cell| *cell.borrow_mut() = previous);
    }
}

/// An `assert` / `assert_eq` that held, counted in a test build.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_test_note_assertion() {
    ffi_entry!({
        observe_assertion(true, String::new);
    });
}

/// Takes the tally recorded since the last take, which starts over, and
/// answers its assertion count; [`gos_rt_test_taken_failures`] and
/// [`gos_rt_test_taken_message`] read the rest of it.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_test_take_tally() -> i64 {
    ffi_entry!({
        let taken = take_test_tally();
        let assertions = i64::from(taken.assertions);
        *TAKEN_TALLY.lock() = taken;
        assertions
    })
}

/// The failures the last taken tally recorded.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_test_taken_failures() -> i64 {
    ffi_entry!({ i64::from(TAKEN_TALLY.lock().failures) })
}

/// The first failure's message in the last taken tally, or `""`.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_test_taken_message() -> *mut c_char {
    ffi_entry!({
        let message = TAKEN_TALLY.lock().first_failure.clone().unwrap_or_default();
        crate::c_abi::string::alloc_cstring(message.as_bytes())
    })
}

/// The text of a string argument, or `fallback` when it is null.
unsafe fn text_arg(text: *const c_char, fallback: &str) -> String {
    if text.is_null() {
        fallback.to_string()
    } else {
        // SAFETY: `text` is a String argument from compiled code, live for the whole call.
        unsafe { crate::c_abi::gos_str_arg_string(text) }
    }
}

/// `Ok(())`, or `Err` of an `errors::Error` reading `message`.
fn check_outcome(ok: bool, message: &str) -> i128 {
    if ok {
        return crate::c_abi::result::pack_result(0, 0);
    }
    let text = crate::c_abi::string::alloc_cstring(message.as_bytes());
    // SAFETY: `text` is the live string just built.
    let error = unsafe { crate::c_abi::errors::gos_rt_error_new(text) };
    // SAFETY: `text` is the string built above, which the error copied.
    unsafe { crate::c_abi::string::gos_rt_str_free(text) };
    crate::c_abi::result::pack_result(1, error as usize as i64)
}

/// `testing::check(cond, message)`: records the check and answers `Ok(())`,
/// or `Err` reading `assertion failed: <message>`.
///
/// # Safety
/// `message` is null or a live string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_testing_check(cond: bool, message: *const c_char) -> i128 {
    ffi_entry!({
        // SAFETY: `message` is null or live (caller contract).
        let message = unsafe { text_arg(message, "check failed") };
        observe_assertion(cond, || format!("check: {message}"));
        check_outcome(cond, &format!("assertion failed: {message}"))
    })
}

/// `testing::check_eq(left, right, message)` once the operands are compared
/// and rendered with `{:?}`: records the check and answers `Ok(())`, or `Err`
/// naming both values.
///
/// # Safety
/// Each string argument is null or a live string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_testing_check_eq_outcome(
    equal: bool,
    message: *const c_char,
    left: *const c_char,
    right: *const c_char,
) -> i128 {
    ffi_entry!({
        // SAFETY: each argument is null or live (caller contract).
        let (message, left, right) = unsafe {
            (
                text_arg(message, "check_eq failed"),
                text_arg(left, ""),
                text_arg(right, ""),
            )
        };
        let detail = format!("{message}: left={left}, right={right}");
        observe_assertion(equal, || format!("check_eq: {detail}"));
        check_outcome(equal, &detail)
    })
}

/// `testing::check_ok(result, message)` for an `Ok` result: records the check.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_testing_check_ok_passed() {
    ffi_entry!({
        observe_assertion(true, String::new);
    });
}

/// `testing::check_ok(result, message)` for an `Err` result whose payload
/// renders as `error`: records the failure and answers the `Err` the check
/// gives back.
///
/// # Safety
/// Each string argument is null or a live string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_testing_check_ok_failed(
    message: *const c_char,
    error: *const c_char,
) -> i128 {
    ffi_entry!({
        // SAFETY: each argument is null or live (caller contract).
        let (message, error) =
            unsafe { (text_arg(message, "check_ok failed"), text_arg(error, "")) };
        let detail = format!("{message}: {error}");
        observe_assertion(false, || format!("check_ok: {detail}"));
        check_outcome(false, &detail)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_testing_wait_for_scheduler_idle(timeout_ms: i64) -> bool {
    ffi_entry!({
        let deadline = crate::platform::Instant::now()
            + std::time::Duration::from_millis(timeout_ms.max(0) as u64);
        let scheduler = crate::sched_global::scheduler();
        loop {
            let stats = scheduler.stats();
            if scheduler.live_goroutines() == 0 && stats.spawned == stats.finished {
                return true;
            }
            if crate::platform::Instant::now() >= deadline {
                return false;
            }
            crate::platform::sleep(std::time::Duration::from_millis(1));
        }
    })
}

/// Starts or reuses a process-scoped static HTTP responder for source
/// integration tests and benchmarks.
///
/// The listener is bound before the worker starts, making the returned loopback
/// URL safe to use immediately. Test processes own the worker lifetime: it is
/// intentionally released by normal process shutdown rather than exposing a
/// cross-tier handle with native-pointer lifetime requirements.
pub fn httptest_server(status: i64, body: &str) -> Result<String, std::io::Error> {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let status = u16::try_from(status)
        .ok()
        .filter(|code| (100..=599).contains(code))
        .unwrap_or(500);
    let key = (status, body.to_string());
    let servers = HTTP_TEST_SERVERS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut servers = servers
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(url) = servers.get(&key) {
        return Ok(url.clone());
    }

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    let response = format!(
        "HTTP/1.1 {status} Test\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes();
    std::thread::Builder::new()
        .name("gos-httptest-server".to_string())
        .spawn(move || {
            loop {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(5)));
                let mut head = [0_u8; 8192];
                let _ = stream.read(&mut head);
                let _ = stream.write_all(&response);
                let _ = stream.flush();
            }
        })?;
    let url = format!("http://{address}");
    servers.insert(key, url.clone());
    Ok(url)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_httptest_server(status: i64, body: *const c_char) -> *mut c_char {
    ffi_entry!({
        let body = if body.is_null() {
            String::new()
        } else {
            // SAFETY: `body` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(body) }
        };
        let Ok(url) = httptest_server(status, &body) else {
            return std::ptr::null_mut();
        };
        super::string::alloc_cstring(url.as_bytes())
    })
}

/// `httptest::record(handler, method, path, body)` - calls `handler` with a
/// request built in memory and answers its response.
///
/// No socket, no port, no accept loop: a handler is a function from a
/// request to a response, and a test that only wants to know what it
/// answers should not have to run a server to find out. Use
/// `http::Server` with port 0 when the test is about the wire.
#[cfg(not(target_arch = "wasm32"))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_httptest_record(
    method: *const std::os::raw::c_char,
    path: *const std::os::raw::c_char,
    body: *const std::os::raw::c_char,
    handler_env: *mut u8,
    handler_fn: i64,
) -> i128 {
    ffi_entry!({
        if handler_fn == 0 {
            let err =
                crate::c_abi::errors::error_new_from_bytes(b"httptest::record: handler is null");
            return crate::c_abi::result::pack_result(1, err as i64);
        }
        let text = |p: *const std::os::raw::c_char| {
            if p.is_null() {
                String::new()
            } else {
                // SAFETY: a non-null `p` is one of this shim's string arguments, live for the
                // call (C-ABI contract).
                unsafe { crate::c_abi::gos_str_arg_string(p) }
            }
        };
        let body_bytes = text(body).into_bytes();
        let mut request = crate::c_abi::http_client::HeldRequest::new(
            crate::c_abi::http_client::GosHttpRequest {
                method: text(method),
                url: text(path),
                path_text: crate::c_abi::http_client::PathText::default(),
                headers: crate::c_abi::http_headers::HeaderBag::default(),
                body: body_bytes,
                body_offset: 0,
                params: Vec::new(),
                values: Vec::new(),
                agent: None,
                peer: String::new(),
                context_site: None,
                upgrade: None,
                context: crate::c_abi::context::open_request_context(0),
            },
        );
        type HandlerFn = unsafe extern "C-unwind" fn(
            env: *mut u8,
            req: *mut crate::c_abi::http_client::GosHttpRequest,
        ) -> i128;
        // SAFETY: `handler_fn` came from `gos_fn_addr` over a handler
        // dispatch symbol at the call site, with `handler_env` alongside.
        let handler: HandlerFn =
            unsafe { std::mem::transmute(crate::c_abi::code_address(handler_fn as usize)) };
        let req_ptr: *mut crate::c_abi::http_client::GosHttpRequest = request.as_ptr();
        // SAFETY: `handler` is the compiled handler at `handler_fn`, whose environment
        // `handler_env` is live for the call (C-ABI contract), and `req_ptr` is this frame's own
        // request.
        let result = unsafe { handler(handler_env, req_ptr) };
        request.end_context();
        result
    })
}
