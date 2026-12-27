#![allow(clippy::missing_safety_doc)]
#![allow(missing_docs)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::wildcard_imports)]

//! Compiled-tier `http::middleware::bearer_ok` - the minimal
//! cross-tier auth-check middleware primitive.
//!
//! `bearer_ok(req, verify)` extracts the `Authorization: Bearer
//! <token>` token from a request and runs the caller's Gossamer
//! `verify` closure on it, returning the closure's bool. A missing or
//! non-`Bearer` Authorization header returns `false` WITHOUT invoking
//! the closure (so the closure only ever sees a real token). This is
//! the Go `r.BasicAuth() -> (…, ok)` ok-bool idiom, specialised to
//! bearer tokens: the response shaping (401 vs handler body) stays in
//! Gossamer code, which keeps it trivially bit-identical across tiers.
//!
//! Closure ABI: the `verify` closure crosses the C-ABI through the
//! same env-thunk convention used by the `iter::*` / `Once::call` /
//! `RwLock::with_read` combinators - `env[0]` is the callable address,
//! and the body is invoked as `f(env, token)` where `token` is a
//! freshly allocated gos String pointer (the `String`-parameter
//! lowering treats it exactly as a `String`). Bit-identical to the
//! interp `native_bearer_ok` in
//! `gossamer_interp::stdlib_builtins::http_middleware_bearer`.

use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::codec::compress;

/// `fn(env, token) -> bool` - the one-argument value-thunk shape, with
/// the closure's `String` parameter carried as a gos C-string pointer
/// (pointer-width, same slot the `i64` combinator thunks use).
type VerifyFn =
    unsafe extern "C-unwind" fn(env: *const u8, token: *mut std::os::raw::c_char) -> i64;

/// Callable address stored at `env[0]`, or `None` for a null/zero env.
///
/// # Safety
///
/// `env` is null or a live closure environment, whose first word is the
/// closure's entry address.
unsafe fn env_fn_addr(env: *const u8) -> Option<*const ()> {
    if env.is_null() {
        return None;
    }
    // SAFETY: `env` is a live closure blob whose first word is the
    // callable address (codegen invariant shared with the combinator
    // and `iter::*` families).
    let addr = unsafe { (env.cast::<usize>()).read() };
    if addr == 0 {
        None
    } else {
        // Recover the address's exposed provenance so the pointer is
        // sound to call under strict provenance; a bare integer
        // transmute at the call site would carry none.
        Some(std::ptr::with_exposed_provenance::<()>(addr))
    }
}

/// Bearer token from an `Authorization` header value, or `None` when
/// the scheme is absent or not `Bearer` (case-insensitive). Shared
/// shape with the interp `bearer_token` so both tiers split the header
/// identically.
fn bearer_token(auth: &str) -> Option<String> {
    let (scheme, rest) = auth.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("bearer") {
        Some(rest.trim().to_string())
    } else {
        None
    }
}

/// `http::middleware::bearer_ok(req, verify) -> bool`. Returns whether
/// the request carries a `Bearer` token the `verify` closure accepts.
/// `false` (without calling `verify`) when no bearer header is present.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_http_bearer_ok(
    req: *const GosHttpRequest,
    env: *const u8,
) -> i64 {
    ffi_entry_passthrough!({
        if req.is_null() {
            return 0;
        }
        // SAFETY: `req` is a handle from compiled code, checked non-null above and live for the whole call.
        let r = unsafe { &*req };
        let Some(auth) = r.headers.get("authorization") else {
            return 0;
        };
        let Some(token) = bearer_token(auth) else {
            return 0;
        };
        // SAFETY: `env` is this shim's argument, as `env_fn_addr` requires (C-ABI contract).
        let Some(addr) = (unsafe { env_fn_addr(env) }) else {
            return 0;
        };
        // SAFETY: addr is the callable stored by the closure lowering;
        // a one-`String`-argument closure lowers to the
        // `fn(env, *mut c_char) -> i64` value-thunk shape.
        let f: VerifyFn = unsafe { std::mem::transmute(addr) };
        let token_cs = alloc_cstring(token.as_bytes());
        // SAFETY: `f` is the verifier `addr` names, whose environment `env` is live for the call
        // (C-ABI contract), and `token_cs` is a fresh string it borrows.
        i64::from(unsafe { f(env, token_cs) } != 0)
    })
}

// ---------------------------------------------------------------
// Middleware composition `fn(inner: Handler) -> Handler` (Go-style
// wrap-and-return). A `GosMiddleware` handle carries the inner
// handler's env pointer and its serve fn-address; `gos_rt_middleware_serve`
// is itself a `HandlerFn` so `http::serve` calls it exactly like a
// struct handler's `::serve`. It runs the inner serve, then applies the
// deterministic response transform (prepend `mw:` to the body) so the
// composition is observable bit-identically across tiers. Chaining works
// because a chained middleware's inner serve address is itself
// `gos_rt_middleware_serve` and its inner env the nested handle.
// ---------------------------------------------------------------

/// Handler ABI shared with `gos_rt_http_serve`: `(env, request) -> packed
/// Result<Response, Error>`.
type HandlerAbi = unsafe extern "C-unwind" fn(env: *mut u8, req: *mut GosHttpRequest) -> i128;

/// A composed-middleware handle: the wrapped handler's env pointer, its
/// serve fn-address, which transform to apply, and that transform's
/// configuration string. It is a counted node: a copy takes a count, and the
/// last release frees the configuration and, when the chain holds a share of
/// it, the wrapped handler.
#[repr(C)]
pub struct GosMiddleware {
    inner_env: i64,
    inner_serve_addr: i64,
    kind: i64,
    /// A `String` the node owns.
    config: *mut std::os::raw::c_char,
}

impl GosMiddleware {
    /// The transform's configuration.
    fn config(&self) -> &str {
        // SAFETY: `config` is the live string this node owns.
        match unsafe { crate::c_abi::gos_str_arg_lossy(self.config) } {
            std::borrow::Cow::Borrowed(text) => text,
            std::borrow::Cow::Owned(_) => "",
        }
    }
}

/// How a chain holds the handler it wraps. Any other value borrows it: a bare
/// function, or a router that lives as long as the program.
mod inner_share {
    /// It takes a count of its own on a counted handler the caller keeps.
    pub(super) const RETAINED: i64 = 1;
    /// It takes over the one count of a handler boxed for it.
    pub(super) const ADOPTED: i64 = 2;
}

/// The children of a chain that holds a count on its inner handler: the
/// handler (word 0) and the configuration (word 3).
static OWNING_CHAIN_META: [i64; 6] = [
    gossamer_abi::rc::RC_KIND_STRUCT,
    1,
    0,
    2,
    gossamer_abi::rc::RC_CHILD_RC << gossamer_abi::rc::RC_CHILD_KIND_SHIFT,
    (gossamer_abi::rc::RC_CHILD_RC << gossamer_abi::rc::RC_CHILD_KIND_SHIFT) | 3,
];

/// The children of a chain that borrows its inner handler: the configuration.
static BORROWING_CHAIN_META: [i64; 5] = [
    gossamer_abi::rc::RC_KIND_STRUCT,
    1,
    0,
    1,
    (gossamer_abi::rc::RC_CHILD_RC << gossamer_abi::rc::RC_CHILD_KIND_SHIFT) | 3,
];

/// A new chain node over the inner handler, held as `share` says.
fn new_chain(
    inner_env: i64,
    inner_serve_addr: i64,
    kind: i64,
    config: &[u8],
    share: i64,
) -> *mut GosMiddleware {
    let owns = match share {
        inner_share::RETAINED | inner_share::ADOPTED => inner_env != 0,
        _ => false,
    };
    let meta = if owns {
        OWNING_CHAIN_META.as_ptr()
    } else {
        BORROWING_CHAIN_META.as_ptr()
    };
    if share == inner_share::RETAINED && inner_env != 0 {
        // SAFETY: a retained inner handler is a live counted node (the caller's contract).
        unsafe { crate::c_abi::rc::gos_rt_rc_retain(inner_env as *mut u8) };
    }
    let size = std::mem::size_of::<GosMiddleware>() as u64;
    // SAFETY: the meta tables are static and describe this node's layout.
    let node = unsafe { crate::c_abi::rc::gos_rt_rc_alloc(size, meta) }.cast::<GosMiddleware>();
    if node.is_null() {
        return node;
    }
    // SAFETY: `node` is a fresh, zeroed payload of `size` bytes.
    unsafe {
        node.write(GosMiddleware {
            inner_env,
            inner_serve_addr,
            kind,
            config: alloc_cstring(config),
        });
    }
    node
}

/// Transform selector shared with `gossamer_std::http_middleware::kind`
/// and the interpreter's middleware table. The numbering is the ABI
/// between the MIR lowering and this runtime; append only.
/// Transform selector shared with the runtime's `middleware_kind`. The
/// numbering is ABI between the MIR lowering and both tiers; append only.
pub mod middleware_kind {
    /// Prepend `mw:` to the body - the deterministic composition probe.
    pub const TAG: i64 = 0;
    /// Stamp `X-Request-Id` on the response.
    pub const REQUEST_ID: i64 = 1;
    /// CORS response headers; config is `origin|methods|headers|max_age`.
    pub const CORS: i64 = 2;
    /// Baseline security headers; config is the preset name.
    pub const SECURITY_HEADERS: i64 = 3;
    /// Strong `ETag` derived from the response body.
    pub const ETAG: i64 = 4;
    /// Token-bucket limiter; config is `capacity|refill_per_sec`.
    pub const RATE_LIMIT: i64 = 5;
    /// `Strict-Transport-Security`; config is the header value.
    pub const HSTS: i64 = 6;
    /// `Cache-Control`; config is the header value.
    pub const CACHE_CONTROL: i64 = 7;
    /// Reject bodies larger than the configured byte budget.
    pub const BODY_LIMIT: i64 = 8;
    /// Advertise gzip support via `Vary: Accept-Encoding`.
    pub const COMPRESS_GZIP: i64 = 9;
    /// One request line per response on stderr.
    pub const LOGGER: i64 = 10;
    /// Turn a handler `Err` into a 500 response.
    pub const RECOVERER: i64 = 11;
    /// Stamp the configured budget as `X-Timeout-Ms`.
    pub const TIMEOUT: i64 = 12;
    /// `WWW-Authenticate: Basic` on an unauthenticated response.
    pub const BASIC_AUTH: i64 = 13;
    /// `WWW-Authenticate: Bearer` on an unauthenticated response.
    pub const BEARER_AUTH: i64 = 14;
    /// Security headers plus HSTS plus a request id, in one wrapper.
    pub const SAFE_DEFAULTS: i64 = 15;
}

/// The mutable parts of a response a middleware transform may rewrite.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ResponseParts {
    /// HTTP status code.
    pub status: i64,
    /// Response body bytes.
    pub body: Vec<u8>,
    /// The body's length, which `body` holds unless a caller left the bytes
    /// out for a transform that does not read them.
    pub body_len: usize,
    /// Response headers in emission order.
    pub headers: Vec<(String, String)>,
}

/// What a middleware sees of a request before its inner handler runs.
#[derive(Debug, Default, Clone, Copy)]
pub struct RequestParts<'a> {
    pub headers: RequestHeaders<'a>,
    /// Length of the request body in bytes.
    pub body_len: usize,
    /// `host:port` of the peer, or `""` when there is no socket.
    pub peer_addr: &'a str,
}

/// The headers a middleware reads, as the server running it holds them.
#[derive(Debug, Clone, Copy)]
pub enum RequestHeaders<'a> {
    /// A compiled server's.
    Bag(&'a super::http_headers::HeaderBag),
    /// The interpreter's, names lowercased.
    Pairs(&'a [(String, String)]),
}

impl Default for RequestHeaders<'_> {
    fn default() -> Self {
        Self::Pairs(&[])
    }
}

impl RequestParts<'_> {
    /// First value for `name`, compared case-insensitively.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        match self.headers {
            RequestHeaders::Bag(bag) => bag.get(name),
            RequestHeaders::Pairs(pairs) => pairs
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str()),
        }
    }

    /// The key a per-client control buckets this request under: the peer
    /// address with its port dropped, or `"unknown"` when there is none.
    ///
    /// Deliberately NOT the forwarded chain - trusting `X-Forwarded-For`
    /// without an allowlist lets any client choose its own bucket. A
    /// deployment behind a proxy resolves the chain itself and rate-limits
    /// on what it decides to trust.
    #[must_use]
    pub fn client_key(&self) -> &str {
        if self.peer_addr.is_empty() {
            return "unknown";
        }
        match self.peer_addr.rsplit_once(':') {
            Some((host, _port)) => host.trim_start_matches('[').trim_end_matches(']'),
            None => self.peer_addr,
        }
    }

    /// Whether the client said it accepts a gzip-encoded response.
    #[must_use]
    pub fn accepts_gzip(&self) -> bool {
        self.header("accept-encoding").is_some_and(names_gzip)
    }
}

/// Whether an `Accept-Encoding` value lists gzip with a weight above zero; a
/// weight of zero refuses it (RFC 9110 section 12.4.2).
fn names_gzip(accept_encoding: &str) -> bool {
    accept_encoding.split(',').any(|entry| {
        let mut parts = entry.split(';').map(str::trim);
        let coding = parts.next().unwrap_or_default();
        coding.eq_ignore_ascii_case("gzip")
            && !parts
                .filter_map(|param| param.split_once('='))
                .any(|(name, weight)| {
                    name.trim().eq_ignore_ascii_case("q")
                        && weight
                            .trim()
                            .parse::<f32>()
                            .is_ok_and(|weight| weight <= 0.0)
                })
    })
}

/// A middleware's decision before its inner handler runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Before {
    /// Run the inner handler.
    Continue,
    /// Answer now; the inner handler does not run.
    Answer(ResponseParts),
}

/// The request-side half of `kind`.
///
/// A control that sheds load, rejects an oversized body, or demands a
/// credential decides here - before the inner handler does any work, which
/// is the only point at which shedding load actually saves any. Every
/// other kind continues and is applied to the response by [`apply`].
#[must_use]
pub fn apply_request(kind_id: i64, config: &str, request: &RequestParts) -> Before {
    match kind_id {
        middleware_kind::RATE_LIMIT => {
            if rate_limit_allow(config, request.client_key()) {
                Before::Continue
            } else {
                Before::Answer(shed(
                    429,
                    b"too many requests",
                    &[("Retry-After", "1".to_string())],
                ))
            }
        }
        middleware_kind::BODY_LIMIT | middleware_kind::SAFE_DEFAULTS => {
            let max = body_limit_bytes(kind_id, config);
            if request.body_len > max {
                Before::Answer(shed(413, b"payload too large", &[]))
            } else {
                Before::Continue
            }
        }
        middleware_kind::BASIC_AUTH => match request.header("authorization") {
            Some(v) if v.len() > 6 && v[..6].eq_ignore_ascii_case("basic ") => Before::Continue,
            _ => {
                let realm = if config.is_empty() {
                    "restricted"
                } else {
                    config
                };
                Before::Answer(shed(
                    401,
                    b"unauthorized",
                    &[("WWW-Authenticate", format!("Basic realm=\"{realm}\""))],
                ))
            }
        },
        middleware_kind::BEARER_AUTH => match request.header("authorization") {
            Some(v) if v.len() > 7 && v[..7].eq_ignore_ascii_case("bearer ") => Before::Continue,
            _ => {
                let realm = if config.is_empty() {
                    "restricted"
                } else {
                    config
                };
                Before::Answer(shed(
                    401,
                    b"unauthorized",
                    &[("WWW-Authenticate", format!("Bearer realm=\"{realm}\""))],
                ))
            }
        },
        _ => Before::Continue,
    }
}

/// The byte budget `body_limit` enforces; `safe_defaults` carries the same
/// 1 MiB default its composed chain documents.
fn body_limit_bytes(kind_id: i64, config: &str) -> usize {
    if kind_id == middleware_kind::SAFE_DEFAULTS {
        return 1024 * 1024;
    }
    config.parse::<usize>().unwrap_or(usize::MAX)
}

/// A shed response: one status, one plain-text body, and the headers the
/// control owes the client.
fn shed(status: i64, body: &[u8], headers: &[(&str, String)]) -> ResponseParts {
    let mut out = ResponseParts {
        status,
        body: body.to_vec(),
        body_len: body.len(),
        headers: vec![(
            "Content-Type".to_string(),
            "text/plain; charset=utf-8".to_string(),
        )],
    };
    for (name, value) in headers {
        set_header(&mut out.headers, name, value);
    }
    out
}

/// The server's bare 500 for a handler that failed: what a chain answers its
/// caller in place of a handler's `Err`, on every tier.
pub fn handler_failure_response() -> ResponseParts {
    shed(500, b"internal server error", &[])
}

/// Process-monotonic request counter behind `request_id`. Counting rather
/// than sampling a clock keeps a fixture's output identical on every tier.
static REQUEST_SEQ: AtomicU64 = AtomicU64::new(0);

/// Next request id, formatted `req-<n>` from a process-monotonic counter.
/// Counting keeps a chain's output identical on every tier.
#[must_use]
pub fn sequential_request_id() -> String {
    format!("req-{}", REQUEST_SEQ.fetch_add(1, Ordering::Relaxed) + 1)
}

/// One client's token bucket: how many tokens it held, and when.
type Bucket = (f64, crate::platform::Instant);

/// Token buckets keyed by `(configuration, client)`, so two limiters with
/// different budgets never share a bucket and two clients never share
/// each other's.
static BUCKETS: parking_lot::Mutex<Option<std::collections::HashMap<(String, String), Bucket>>> =
    parking_lot::Mutex::new(None);

/// How many client keys one process tracks before the oldest half is
/// dropped. A limiter keyed on a client-chosen value is otherwise an
/// unbounded map any client can grow.
const RATE_LIMIT_MAX_KEYS: usize = 100_000;

/// Consumes one token from `client`'s bucket under `config`
/// (`capacity|refill_per_sec`); false when that client's budget is empty.
///
/// The bucket starts full and refills continuously at `refill_per_sec`, so
/// a client that pauses gets its allowance back - which is what makes this
/// a rate limit rather than a lifetime quota.
#[must_use]
pub fn rate_limit_allow(config: &str, client: &str) -> bool {
    rate_limit_allow_at(config, client, crate::platform::Instant::now())
}

/// [`rate_limit_allow`] with the time of the request supplied, so a bucket's
/// refill is a function of the instants it is asked at.
#[must_use]
pub fn rate_limit_allow_at(config: &str, client: &str, now: crate::platform::Instant) -> bool {
    let mut fields = config.split('|');
    let capacity = fields
        .next()
        .and_then(|c| c.parse::<f64>().ok())
        .unwrap_or(0.0)
        .max(0.0);
    let refill_per_sec = fields
        .next()
        .and_then(|c| c.parse::<f64>().ok())
        .unwrap_or(0.0)
        .max(0.0);
    let mut guard = BUCKETS.lock();
    let table = guard.get_or_insert_with(std::collections::HashMap::new);
    if table.len() >= RATE_LIMIT_MAX_KEYS {
        let stale: Vec<(String, String)> = table
            .keys()
            .take(RATE_LIMIT_MAX_KEYS / 2)
            .cloned()
            .collect();
        for key in stale {
            table.remove(&key);
        }
    }
    let bucket = table
        .entry((config.to_string(), client.to_string()))
        .or_insert((capacity, now));
    let (tokens, last) = *bucket;
    let elapsed = now.saturating_duration_since(last).as_secs_f64();
    let mut available = (tokens + elapsed * refill_per_sec).min(capacity);
    let allowed = available >= 1.0;
    if allowed {
        available -= 1.0;
    }
    *bucket = (available, now);
    allowed
}

/// Clears every rate-limit bucket. Test support: a limiter is process-wide,
/// so one test's traffic would otherwise set another's starting budget.
pub fn rate_limit_reset() {
    *BUCKETS.lock() = None;
}

/// FNV-1a 64 of the body, the ETag validator both tiers compute.
fn etag_of(body: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in body {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("\"{hash:016x}\"")
}

/// Sets `name` to `value`, replacing any existing entry with that name so
/// a chained middleware never emits the header twice.
fn set_header(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    match headers
        .iter_mut()
        .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
    {
        Some((_, current)) => *current = value.to_string(),
        None => headers.push((name.to_string(), value.to_string())),
    }
}

/// Sets `name` to `value` only when the response has no such header, so a
/// value the handler chose stands.
fn fill_header(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    if !headers
        .iter()
        .any(|(existing, _)| existing.eq_ignore_ascii_case(name))
    {
        headers.push((name.to_string(), value.to_string()));
    }
}

fn security_header_set(preset: &str) -> &'static [(&'static str, &'static str)] {
    const BASELINE: &[(&str, &str)] = &[
        ("X-Content-Type-Options", "nosniff"),
        ("X-Frame-Options", "DENY"),
        ("Referrer-Policy", "no-referrer"),
    ];
    const STRICT: &[(&str, &str)] = &[
        ("X-Content-Type-Options", "nosniff"),
        ("X-Frame-Options", "DENY"),
        ("Referrer-Policy", "no-referrer"),
        ("Content-Security-Policy", "default-src 'self'"),
        ("Cross-Origin-Opener-Policy", "same-origin"),
        ("Permissions-Policy", "geolocation=(), microphone=()"),
    ];
    match preset {
        "off" => &[],
        "strict" => STRICT,
        _ => BASELINE,
    }
}

/// `middleware::CorsConfig::new(origin, methods, headers, max_age)` -
/// the pipe-joined CORS configuration both tiers pass to `cors`.
#[must_use]
pub fn cors_config(origin: &str, methods: &str, headers: &str, max_age: i64) -> String {
    format!("{origin}|{methods}|{headers}|{max_age}")
}

/// `middleware::CorsConfig::permissive()` - any origin, the common verbs.
#[must_use]
pub fn cors_permissive() -> String {
    cors_config(
        "*",
        "GET, POST, PUT, DELETE, OPTIONS",
        "Content-Type, Authorization",
        86400,
    )
}

/// `middleware::HstsConfig::safe_default()` - one year, this host only.
#[must_use]
pub fn hsts_safe_default() -> String {
    "max-age=31536000".to_string()
}

/// `middleware::HstsConfig::strict()` - two years, subdomains, preload.
#[must_use]
pub fn hsts_strict() -> String {
    "max-age=63072000; includeSubDomains; preload".to_string()
}

/// `middleware::SecurityHeaders::strict()` - baseline plus CSP, COOP,
/// and Permissions-Policy.
#[must_use]
pub fn security_headers_strict() -> String {
    "strict".to_string()
}

/// `middleware::SecurityHeaders::off()` - emit nothing.
#[must_use]
pub fn security_headers_off() -> String {
    "off".to_string()
}

/// `middleware::CacheControl::no_store()` - never cache.
#[must_use]
pub fn cache_control_no_store() -> String {
    "no-store".to_string()
}

/// `middleware::CacheControl::immutable_for(seconds)` - a content-hashed
/// asset that may be cached for `seconds` without revalidation.
#[must_use]
pub fn cache_control_immutable_for(seconds: i64) -> String {
    format!("public, max-age={seconds}, immutable")
}

/// `middleware::RateLimit::per_ip(capacity, refill_per_sec)` - the
/// token-bucket configuration `rate_limit` consumes.
#[must_use]
pub fn rate_limit_config(capacity: i64, refill_per_sec: i64) -> String {
    format!("{capacity}|{refill_per_sec}")
}

/// Applies the transform selected by `kind` to `parts`.
pub fn apply(kind_id: i64, config: &str, parts: &mut ResponseParts) {
    apply_with_request(kind_id, config, parts, false);
}

/// Refuses a `compress_gzip` level gzip does not have. Any other middleware
/// takes the configuration it is given.
///
/// # Errors
///
/// Answers the message the program stops with.
pub fn check_config(kind_id: i64, config: &str) -> Result<(), String> {
    if kind_id != middleware_kind::COMPRESS_GZIP {
        return Ok(());
    }
    let (lowest, highest) = compress::level_range(compress::Format::Gzip);
    match config.parse::<i64>() {
        Ok(level) if (lowest..=highest).contains(&level) => Ok(()),
        _ => Err(format!(
            "middleware::compress_gzip: level {config} is outside {lowest} to {highest}"
        )),
    }
}

/// Smallest response body worth gzipping. Below it the framing overhead
/// costs more than the compression saves.
const GZIP_MIN_BYTES: usize = 1024;

/// True when `headers` already carries `name`.
fn has_header(headers: &[(String, String)], name: &str) -> bool {
    headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name))
}

/// [`apply`] with what the request said about the encodings it accepts -
/// the one response transform that depends on the request.
pub fn apply_with_request(
    kind_id: i64,
    config: &str,
    parts: &mut ResponseParts,
    accepts_gzip: bool,
) {
    match kind_id {
        middleware_kind::TAG => {
            let mut body = b"mw:".to_vec();
            body.extend_from_slice(&parts.body);
            parts.body = body;
        }
        middleware_kind::REQUEST_ID => {
            set_header(&mut parts.headers, "X-Request-Id", &sequential_request_id());
        }
        middleware_kind::CORS => {
            let mut fields = config.split('|');
            let origin = fields.next().unwrap_or("*");
            let methods = fields.next().unwrap_or("GET, POST, OPTIONS");
            let allowed = fields.next().unwrap_or("Content-Type");
            let max_age = fields.next().unwrap_or("86400");
            set_header(&mut parts.headers, "Access-Control-Allow-Origin", origin);
            set_header(&mut parts.headers, "Access-Control-Allow-Methods", methods);
            set_header(&mut parts.headers, "Access-Control-Allow-Headers", allowed);
            set_header(&mut parts.headers, "Access-Control-Max-Age", max_age);
            if origin != "*" {
                set_header(&mut parts.headers, "Vary", "Origin");
            }
        }
        middleware_kind::SECURITY_HEADERS => {
            for (name, value) in security_header_set(config) {
                fill_header(&mut parts.headers, name, value);
            }
        }
        middleware_kind::ETAG => {
            let tag = etag_of(&parts.body);
            set_header(&mut parts.headers, "ETag", &tag);
        }
        // Load shedding, body budgets, and credential gates decide in
        // `apply_request`, before the handler runs.
        middleware_kind::RATE_LIMIT
        | middleware_kind::BODY_LIMIT
        | middleware_kind::BASIC_AUTH
        | middleware_kind::BEARER_AUTH => {}
        middleware_kind::HSTS => {
            set_header(&mut parts.headers, "Strict-Transport-Security", config);
        }
        middleware_kind::CACHE_CONTROL => set_header(&mut parts.headers, "Cache-Control", config),
        // A body too small to compress goes out the same whatever the client
        // accepts, so only a larger one varies by `Accept-Encoding`.
        middleware_kind::COMPRESS_GZIP if parts.body_len >= GZIP_MIN_BYTES => {
            set_header(&mut parts.headers, "Vary", "Accept-Encoding");
            if accepts_gzip && !has_header(&parts.headers, "Content-Encoding") {
                // `check_config` refused a level that does not parse.
                let level = config.parse().unwrap_or(compress::DEFLATE_DEFAULT_LEVEL);
                if let Ok(encoded) = compress::compress(compress::Format::Gzip, &parts.body, level)
                {
                    parts.body = encoded;
                    set_header(&mut parts.headers, "Content-Encoding", "gzip");
                    parts
                        .headers
                        .retain(|(k, _)| !k.eq_ignore_ascii_case("Content-Length"));
                }
            }
        }
        middleware_kind::LOGGER => eprintln!("[http] {} {}b", parts.status, parts.body.len()),
        middleware_kind::RECOVERER if parts.status >= 500 => {
            parts.body = b"internal server error".to_vec();
        }
        middleware_kind::TIMEOUT => set_header(&mut parts.headers, "X-Timeout-Ms", config),
        middleware_kind::SAFE_DEFAULTS => {
            for (name, value) in security_header_set("strict") {
                set_header(&mut parts.headers, name, value);
            }
            set_header(
                &mut parts.headers,
                "Strict-Transport-Security",
                "max-age=31536000; includeSubDomains",
            );
            set_header(&mut parts.headers, "X-Request-Id", &sequential_request_id());
        }
        _ => {}
    }
}

/// `middleware::<wrap>(inner) -> Handler` handle constructor. `inner_env`
/// is the wrapped handler's env pointer (a struct handle or a nested
/// `GosMiddleware`); `inner_serve_addr` is its serve fn-address resolved
/// at the call site via `gos_fn_addr`.
///
/// `share` says how the chain holds the inner handler: borrowed, retained,
/// or adopted (see `inner_share`).
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_middleware_new(
    inner_env: i64,
    inner_serve_addr: i64,
    share: i64,
) -> *mut GosMiddleware {
    ffi_entry!({
        new_chain(
            inner_env,
            inner_serve_addr,
            middleware_kind::TAG,
            b"",
            share,
        )
    })
}

/// `middleware::<name>(inner, config) -> Handler` handle constructor for
/// every transform beyond `tag`. `kind` selects the transform, `config`
/// carries its knobs as one deterministic string, and `share` says how the
/// chain holds the inner handler (see `inner_share`).
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_middleware_new_kind(
    inner_env: i64,
    inner_serve_addr: i64,
    kind: i64,
    config: *const std::os::raw::c_char,
    share: i64,
) -> *mut GosMiddleware {
    ffi_entry_passthrough!({
        let config: &[u8] = if config.is_null() {
            b""
        } else {
            // SAFETY: `config` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_bytes(config) }
        };
        if let Err(message) = check_config(kind, std::str::from_utf8(config).unwrap_or("")) {
            crate::c_abi::panic::panic_text(&message);
        }
        new_chain(inner_env, inner_serve_addr, kind, config, share)
    })
}

/// Packs `parts` as the `Ok(Response)` a handler would have returned, for
/// a control that answers without running its inner handler.
fn shed_response(parts: &ResponseParts) -> i128 {
    crate::c_abi::result::pack_result(0, shed_response_handle(parts) as i64)
}

/// A `text/plain` response handle carrying `parts`.
fn shed_response_handle(parts: &ResponseParts) -> *mut GosHttpResponse {
    crate::c_abi::http_client::response_handle(GosHttpResponse {
        status: parts.status,
        body: crate::c_abi::http_client::ResponseText::pending(),
        headers: parts.headers.clone(),
        body_bytes: Some(parts.body.clone()),
        content_type: "text/plain; charset=utf-8".into(),
        stream_handle: -1,
    })
}

/// `chain.serve(request)`: the response the server would send for `req`
/// through the middleware chain `mw`. A handler that answers `Err` is
/// reported as the server reports it, and the caller gets the server's bare
/// 500.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_middleware_chain_serve(
    mw: *mut u8,
    req: *mut GosHttpRequest,
) -> *mut GosHttpResponse {
    ffi_entry_passthrough!({
        // SAFETY: `mw` and `req` are this shim's chain and live request (C-ABI contract).
        let result = unsafe { gos_rt_middleware_serve(mw, req) };
        let response = crate::c_abi::result::gos_rt_result_payload(result) as *mut GosHttpResponse;
        if crate::c_abi::result::gos_rt_result_disc(result) == 0 && !response.is_null() {
            return response;
        }
        if !req.is_null() {
            // SAFETY: `result` is the chain's `Result` carrier and `req` its live request.
            unsafe { crate::c_abi::http_server::report_request_error(result, &*req) };
        }
        // SAFETY: `result` is the chain's carrier, which nothing reads after this.
        unsafe { crate::c_abi::http_server::drop_handler_result(result) };
        shed_response_handle(&handler_failure_response())
    })
}

/// Reports a handler panic the `recoverer` middleware absorbed, in the
/// `slog` record shape every tier's server path uses.
fn report_handler_panic(payload: &Box<dyn std::any::Any + Send>, req: &GosHttpRequest) {
    let message = payload
        .downcast_ref::<&'static str>()
        .map(|s| (*s).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "(non-string panic payload)".to_string());
    crate::c_abi::slog::emit_json_line(
        "ERROR",
        "http: handler panicked",
        &[
            ("method", req.method.as_str()),
            ("path", req.url_path_only()),
            ("status", "500"),
            ("error", &message),
        ],
    );
}

/// The environment and serve function of the handler wrapped by `chain`.
///
/// # Safety
///
/// `chain` is a live `GosMiddleware`.
pub(crate) unsafe fn wrapped_handler(chain: *const u8) -> (usize, usize) {
    // SAFETY: `chain` is live (the caller's contract).
    let chain = unsafe { &*chain.cast::<GosMiddleware>() };
    (chain.inner_env as usize, chain.inner_serve_addr as usize)
}

/// Whether the response transform of middleware `kind` reads the body.
fn reads_body(kind: i64, accepts_gzip: bool) -> bool {
    match kind {
        middleware_kind::TAG | middleware_kind::ETAG | middleware_kind::LOGGER => true,
        middleware_kind::COMPRESS_GZIP => accepts_gzip,
        _ => false,
    }
}

/// The length of the body `response` sends: its bytes when it has them, and
/// its text otherwise.
fn response_body_len(response: &GosHttpResponse) -> usize {
    match &response.body_bytes {
        Some(bytes) => bytes.len(),
        None if response.body.as_ptr().is_null() => 0,
        // SAFETY: a live response's non-null `body` is the string it owns.
        None => unsafe { crate::c_abi::string::gos_str_arg_len(response.body.as_ptr()) },
    }
}

/// The request phase: a control that sheds load, rejects an oversized body, or
/// demands a credential answers here, before the inner handler runs, which is
/// the only point at which shedding load saves any work.
///
/// Kept out of [`gos_rt_middleware_serve`], as are the steps after the
/// handler: that frame stays on the goroutine's stack for as long as the
/// handler waits, so it holds only what the handler's call needs.
#[inline(never)]
fn answer_before_handler(m: &GosMiddleware, req: &GosHttpRequest) -> Option<i128> {
    let request = RequestParts {
        headers: RequestHeaders::Bag(&req.headers),
        body_len: crate::c_abi::http_client::request_body_slice(req).len(),
        peer_addr: &req.peer,
    };
    match apply_request(m.kind, m.config(), &request) {
        Before::Answer(parts) => Some(shed_response(&parts)),
        Before::Continue => None,
    }
}

/// The recoverer's answer to a handler that panicked with `payload`.
#[cold]
#[inline(never)]
fn answer_handler_panic(payload: &Box<dyn std::any::Any + Send>, req: &GosHttpRequest) -> i128 {
    report_handler_panic(payload, req);
    shed_response(&shed(500, b"internal server error", &[]))
}

/// Applies `m`'s transform to the inner handler's `response`.
#[inline(never)]
fn transform_response(m: &GosMiddleware, req: &GosHttpRequest, response: &mut GosHttpResponse) {
    let accepts_gzip = m.kind == middleware_kind::COMPRESS_GZIP
        && req.headers.get("accept-encoding").is_some_and(names_gzip);
    // The body's bytes move through the transform rather than being
    // copied, and a body kept as a string is copied out only for a
    // transform that reads it.
    let body_len = response_body_len(response);
    let kept_bytes = response.body_bytes.take();
    let had_bytes = kept_bytes.is_some();
    let existing = match kept_bytes {
        Some(bytes) => bytes,
        None if !reads_body(m.kind, accepts_gzip) || response.body.as_ptr().is_null() => Vec::new(),
        // SAFETY: a live response's non-null `body` is the string it owns.
        None => unsafe { crate::c_abi::gos_str_arg_bytes(response.body.as_ptr()) }.to_vec(),
    };
    let given = (existing.as_ptr(), existing.len());
    let mut parts = ResponseParts {
        status: response.status,
        body: existing,
        body_len,
        headers: std::mem::take(&mut response.headers),
    };
    apply_with_request(m.kind, m.config(), &mut parts, accepts_gzip);
    response.status = parts.status;
    response.headers = parts.headers;
    // A transform that changes the body gives it a new vector; one that
    // leaves it alone leaves the response's body as it was.
    if (parts.body.as_ptr(), parts.body.len()) != given {
        response.body = crate::c_abi::http_client::ResponseText::pending();
        response.body_bytes = Some(parts.body);
    } else if had_bytes {
        response.body_bytes = Some(parts.body);
    }
}

/// `HandlerFn` for a composed middleware: runs the inner handler then
/// applies the response transform. Passed to `gos_rt_http_serve` as the
/// serve fn when the handler is a `GosMiddleware`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_middleware_serve(
    mw: *mut u8,
    req: *mut GosHttpRequest,
) -> i128 {
    ffi_entry_passthrough!({
        if mw.is_null() {
            let err = crate::c_abi::errors::error_new_from_bytes(b"middleware: null handle");
            return crate::c_abi::result::pack_result(1, err as i64);
        }
        // SAFETY: `mw` is non-null (checked above), the middleware handle this shim serves, live
        // for the call (C-ABI contract).
        let m = unsafe { &*(mw as *const GosMiddleware) };
        if m.inner_serve_addr == 0 {
            let err =
                crate::c_abi::errors::error_new_from_bytes(b"middleware: missing inner handler");
            return crate::c_abi::result::pack_result(1, err as i64);
        }
        // SAFETY: `req` is this shim's live request for the call (C-ABI contract).
        if let Some(answer) = answer_before_handler(m, unsafe { &*req }) {
            return answer;
        }
        // SAFETY: inner_serve_addr came from `gos_fn_addr` over a
        // `HandlerFn`-shaped serve symbol ({Struct}::serve or a nested
        // gos_rt_middleware_serve); inner_env is its matching env.
        let inner: HandlerAbi =
            unsafe { std::mem::transmute(crate::c_abi::code_address(m.inner_serve_addr as usize)) };
        let inner_env = m.inner_env;
        // SAFETY: `inner` is the wrapped handler's serve entry, whose environment `inner_env` the
        // middleware keeps live, and `req` is this shim's live request.
        let inner_result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            inner(inner_env as *mut u8, req)
        })) {
            Ok(result) => result,
            // `recoverer` is the control that owns a panicking handler.
            // Anything else re-raises so the goroutine's own panic path
            // reports it rather than this wrapper swallowing it.
            Err(payload) if m.kind == middleware_kind::RECOVERER => {
                // SAFETY: `req` is this shim's live request for the call (C-ABI contract).
                return answer_handler_panic(&payload, unsafe { &*req });
            }
            Err(payload) => std::panic::resume_unwind(payload),
        };
        if crate::c_abi::result::gos_rt_result_disc(inner_result) != 0 {
            return inner_result;
        }
        let resp_ptr =
            crate::c_abi::result::gos_rt_result_payload(inner_result) as *mut GosHttpResponse;
        if resp_ptr.is_null() {
            return inner_result;
        }
        // SAFETY: `resp_ptr` is the inner handler's non-null `Ok` payload (checked above), a live
        // response this call owns.
        let response = unsafe { &mut *resp_ptr };
        if m.kind == middleware_kind::COMPRESS_GZIP && response_body_len(response) < GZIP_MIN_BYTES
        {
            return inner_result;
        }
        // SAFETY: `req` is this shim's live request for the call (C-ABI contract).
        transform_response(m, unsafe { &*req }, response);
        inner_result
    })
}

/// `http::middleware::decode_basic_auth(header) -> Option<(String, String)>`.
/// Decodes a `Basic <base64(user:pass)>` Authorization header value (the
/// `Basic ` scheme prefix is optional) into `(user, password)`, or `None`
/// for malformed / non-decodable input. Packed as the 2-word `Option` the
/// compiled tiers read (disc=0 Some, disc=1 None), the same shape
/// `gos_rt_http_request_basic_auth` returns; mirrors the interp
/// `builtin_mw_decode_basic_auth`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_mw_decode_basic_auth(header: *const std::os::raw::c_char) -> i128 {
    ffi_entry!({
        if header.is_null() {
            return crate::c_abi::result::gos_rt_result_new(1, 0);
        }
        // SAFETY: `header` is a String argument from compiled code, null or a live string body for the whole call.
        let header_str = unsafe { crate::c_abi::gos_str_arg_string(header) };
        let token = header_str.strip_prefix("Basic ").unwrap_or(&header_str);
        let Ok(decoded) = crate::codec::base64::decode(token.trim()) else {
            return crate::c_abi::result::gos_rt_result_new(1, 0);
        };
        let Ok(decoded) = String::from_utf8(decoded) else {
            return crate::c_abi::result::gos_rt_result_new(1, 0);
        };
        let Some((user, pass)) = decoded.split_once(':') else {
            return crate::c_abi::result::gos_rt_result_new(1, 0);
        };
        let words = [
            alloc_cstring(user.as_bytes()) as i64,
            alloc_cstring(pass.as_bytes()) as i64,
        ];
        let pair = crate::c_abi::rc::counted_words(&words, &crate::c_abi::rc::STRING_PAIR_META);
        crate::c_abi::result::gos_rt_result_new(0, pair as i64)
    })
}

// --- Config constructors -------------------------------------------

/// `middleware::CorsConfig::permissive() -> String`.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_mw_cors_permissive() -> *mut std::os::raw::c_char {
    ffi_entry!({ alloc_cstring(cors_permissive().as_bytes()) })
}

/// `middleware::CorsConfig::new(origin, methods, headers, max_age) -> String`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_mw_cors_new(
    origin: *const std::os::raw::c_char,
    methods: *const std::os::raw::c_char,
    headers: *const std::os::raw::c_char,
    max_age: i64,
) -> *mut std::os::raw::c_char {
    ffi_entry!({
        let text = cors_config(
            // SAFETY: `origin` is this shim's argument, null or a live string body for the call
            // (C-ABI contract), which `mw_cstr` accepts.
            &unsafe { mw_cstr(origin) },
            // SAFETY: `methods` is this shim's argument, null or a live string body for the call
            // (C-ABI contract), which `mw_cstr` accepts.
            &unsafe { mw_cstr(methods) },
            // SAFETY: `headers` is this shim's argument, null or a live string body for the call
            // (C-ABI contract), which `mw_cstr` accepts.
            &unsafe { mw_cstr(headers) },
            max_age,
        );
        alloc_cstring(text.as_bytes())
    })
}

/// `middleware::HstsConfig::safe_default() -> String`.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_mw_hsts_safe_default() -> *mut std::os::raw::c_char {
    ffi_entry!({ alloc_cstring(hsts_safe_default().as_bytes()) })
}

/// `middleware::HstsConfig::strict() -> String`.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_mw_hsts_strict() -> *mut std::os::raw::c_char {
    ffi_entry!({ alloc_cstring(hsts_strict().as_bytes()) })
}

/// `middleware::SecurityHeaders::strict() -> String`.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_mw_security_strict() -> *mut std::os::raw::c_char {
    ffi_entry!({ alloc_cstring(security_headers_strict().as_bytes()) })
}

/// `middleware::SecurityHeaders::off() -> String`.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_mw_security_off() -> *mut std::os::raw::c_char {
    ffi_entry!({ alloc_cstring(security_headers_off().as_bytes()) })
}

/// `middleware::CacheControl::no_store() -> String`.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_mw_cache_no_store() -> *mut std::os::raw::c_char {
    ffi_entry!({ alloc_cstring(cache_control_no_store().as_bytes()) })
}

/// `middleware::CacheControl::immutable_for(seconds) -> String`.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_mw_cache_immutable_for(seconds: i64) -> *mut std::os::raw::c_char {
    ffi_entry!({ alloc_cstring(cache_control_immutable_for(seconds).as_bytes()) })
}

/// `middleware::RateLimit::per_ip(capacity, refill_per_sec) -> String`.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_mw_rate_limit_per_ip(
    capacity: i64,
    refill_per_sec: i64,
) -> *mut std::os::raw::c_char {
    ffi_entry!({ alloc_cstring(rate_limit_config(capacity, refill_per_sec).as_bytes()) })
}

/// Owned copy of a nul-terminated C string; the empty string for null.
unsafe fn mw_cstr(p: *const std::os::raw::c_char) -> String {
    // SAFETY: this `unsafe fn`'s caller passes `p` live or null, which `gos_str_arg_string`
    // accepts.
    unsafe { crate::c_abi::gos_str_arg_string(p) }
}

#[cfg(test)]
mod tests {
    use super::names_gzip;

    #[test]
    fn a_zero_weight_refuses_gzip() {
        for (value, accepted) in [
            ("gzip", true),
            ("br, GZIP ; q=0.5", true),
            ("deflate, gzip;q=1.0", true),
            ("gzip;q=0", false),
            ("br;q=1, gzip; q=0.000", false),
            ("gzipped", false),
            ("", false),
        ] {
            assert_eq!(names_gzip(value), accepted, "{value:?}");
        }
    }
}
