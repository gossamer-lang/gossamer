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

use std::os::raw::c_char;
use std::sync::atomic::{AtomicI64, Ordering};

use super::*;

pub(crate) use crate::c_abi::vec::decode_header_tuple_vec;

// ---------------------------------------------------------------
// HTTP client shims for the compiled tiers - ureq-backed (TLS via
// rustls, cookies, redirects), mirroring the interp's
// `gossamer_std::http::Client` defaults so tier output matches.
// ---------------------------------------------------------------

/// Redirect/timeout/cookie/proxy policy carried by a configured
/// client. Defaults mirror `gossamer_std::http::Client::new()`
/// (10 redirects, 30 s, no persistent cookie jar, no proxy).
#[derive(Clone)]
pub struct ClientConfig {
    pub max_redirects: u32,
    pub timeout_ms: u64,
    /// When `true`, requests on this client reuse one persistent
    /// `ureq::Agent` so `Set-Cookie` survives across requests (the
    /// agent's jar is shared across its clones). When `false`, each
    /// request gets a fresh agent - no cookie carryover.
    pub cookie_jar: bool,
    /// Proxy URL (`http://host:port`, `socks5://...`) every request is
    /// routed through, or `None` for a direct connection.
    pub proxy: Option<String>,
}

impl ClientConfig {
    pub const DEFAULT: Self = Self {
        max_redirects: 10,
        timeout_ms: 30_000,
        cookie_jar: false,
        proxy: None,
    };
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Normalises a `max_redirects` setting: negatives clamp to 0
/// (never follow), values past `u32::MAX` clamp to `u32::MAX`.
fn clamp_max_redirects(n: i64) -> u32 {
    u32::try_from(n.max(0)).unwrap_or(u32::MAX)
}

/// Normalises a `timeout_ms` setting: zero or negative values fall
/// back to the 30 s default.
fn clamp_timeout_ms(t: i64) -> u64 {
    if t <= 0 {
        ClientConfig::DEFAULT.timeout_ms
    } else {
        t as u64
    }
}

pub struct GosHttpClient {
    pub config: ClientConfig,
    /// Persistent ureq engine built once at `build()`. Holds the
    /// cookie jar that survives across requests when
    /// `config.cookie_jar` is set, and carries the configured proxy /
    /// redirect / timeout policy.
    pub agent: ureq::Agent,
}

/// Configuration accumulator for `http::Client::builder()` chains.
/// Ownership: the pointer is consumed exactly once by
/// `gos_rt_http_client_builder_build`; the chainable setters mutate
/// in place and return the same pointer (no RC management, mirroring
/// `gos_rt_http_response_with_header`).
pub struct GosClientBuilder {
    pub config: ClientConfig,
}

/// A request's path as a Gossamer string, made at its first read and shared
/// by every later one, so a handler that reads `r.path` more than once
/// allocates it once, and so does a server whose next request has the same
/// path. Every read compares it with the request's target first.
#[derive(Default)]
pub struct PathText {
    kept: std::sync::atomic::AtomicPtr<c_char>,
}

/// The longest path a request keeps a string of once it is answered. Longer
/// ones are rare, and each serving goroutine would hold one.
const KEPT_PATH_BYTES: usize = 256;

impl PathText {
    /// Gives back the string kept here, if any.
    pub(crate) fn clear(&self) {
        let old = self
            .kept
            .swap(std::ptr::null_mut(), std::sync::atomic::Ordering::AcqRel);
        if !old.is_null() {
            // SAFETY: the kept string is a live body this slot holds one share of.
            unsafe { crate::c_abi::string::gos_rt_str_free_typed(old) };
        }
    }

    /// Gives the kept string back when it is too long to keep for a request
    /// that may never ask for it.
    #[inline]
    pub(crate) fn release_if_long(&self) {
        let kept = self.kept.load(std::sync::atomic::Ordering::Relaxed);
        // SAFETY: the kept string is null, which has no bytes, or live while
        // this slot holds its share.
        if unsafe { crate::c_abi::string::typed_str_len(kept) } > KEPT_PATH_BYTES {
            self.clear();
        }
    }

    /// A share of the string holding `path`: the one kept from an earlier
    /// read when it holds the same bytes, which a connection's next request
    /// for the same path finds too, or, for a request other goroutines can
    /// reach, a string of the reader's own. The kept string is counted
    /// without atomics, so only the goroutine that owns the request reads it;
    /// a request shared after the first read leaves the kept string to that
    /// goroutine.
    fn share(&self, path: &[u8], request_shared: bool) -> *mut c_char {
        use std::sync::atomic::Ordering;
        if request_shared {
            return alloc_cstring(path);
        }
        let kept = self.kept.load(Ordering::Relaxed);
        if !kept.is_null() {
            // SAFETY: the kept string is live while this slot holds its share.
            if unsafe { crate::c_abi::string::typed_str_bytes(kept) } == path {
                // SAFETY: as above.
                unsafe { crate::c_abi::string::gos_rt_str_retain_typed(kept) };
                return kept;
            }
            self.kept.store(std::ptr::null_mut(), Ordering::Relaxed);
            // SAFETY: the slot gives back the share it held.
            unsafe { crate::c_abi::string::gos_rt_str_free_typed(kept) };
        }
        // Two references: the slot's and the caller's.
        let made = crate::c_abi::string::alloc_counted_cstring(path, 2);
        self.kept.store(made, Ordering::Relaxed);
        made
    }
}

impl Drop for PathText {
    fn drop(&mut self) {
        self.clear();
    }
}

pub struct GosHttpRequest {
    pub method: String,
    pub url: String,
    /// `url`'s path as a Gossamer string, once read.
    pub path_text: PathText,
    pub headers: super::http_headers::HeaderBag,
    pub body: Vec<u8>,
    /// Offset of the body region within `body`. The h1 server path
    /// (`parse_request_into_pooled`) stores the body bytes alone at
    /// offset 0 - the header section is parsed in place and never
    /// copied - and every other constructor stores the body alone
    /// and leaves this 0. The accessors slice through
    /// `request_body_slice`, which both shapes answer identically.
    pub body_offset: usize,
    /// Router-captured path parameters (`/users/{id}` matched against
    /// `/users/42` yields `[("id", "42")]`). Empty unless the request
    /// was dispatched through a `Router` that matched a capture
    /// pattern; `gos_rt_router_serve` populates it before invoking the
    /// handler. Read back via `gos_rt_http_request_path_value`.
    pub params: Vec<(String, String)>,
    /// Request-scoped values (Go's `context.WithValue` analog).
    /// Attached by `gos_rt_http_request_set_value` (replace-then-push,
    /// the `set_header` pattern) and read back via
    /// `gos_rt_http_request_value`; empty until a handler sets one.
    pub values: Vec<(String, String)>,
    /// Agent a chained `client.<verb>(url)....send()` runs on, captured
    /// from the originating client so its cookie jar / proxy / policy
    /// apply. `None` for server-side requests and standalone pending
    /// requests, which fall back to the default-policy agent.
    pub agent: Option<ureq::Agent>,
    /// Request-scoped `context::Context` handle, holding the request's
    /// share, or 0 when the request has none.
    ///
    /// The server creates one per request and cancels it when the request
    /// ends - whether the handler returned, the deadline elapsed, the peer
    /// disconnected, or the process began shutting down. Work a handler
    /// starts under it therefore stops when the request it belongs to is
    /// over, which is the guarantee a caller can act on.
    pub context: usize,
    /// Socket address of the peer that sent this request, `host:port`.
    /// Empty for a client-side request and for any server path that has
    /// no socket behind it. An access log, an IP allowlist, and a
    /// per-IP rate limit read it; a proxy-forwarded address is NOT
    /// substituted here, so a deployment behind a proxy resolves the
    /// forwarded chain itself against its own trusted-proxy list.
    pub peer: String,
    /// Where the context of a request the server is serving comes from,
    /// `None` for every other request.
    pub context_site: Option<RequestContextSite>,
    /// The upgrade slot of the connection a served HTTP/1 request arrived
    /// on, which `websocket::upgrade` offers the connection's takeover into;
    /// `None` for every other request.
    pub upgrade: Option<crate::ws_upgrade::UpgradeSlot>,
}

/// The deadline a served request's context expires at, and the peer-watch
/// slot a context opened for it is published into so a client that leaves
/// still cancels it.
pub struct RequestContextSite {
    /// When the request's context is cancelled by time, if ever.
    pub deadline: Option<crate::platform::Instant>,
    /// The connection's watch for its client leaving.
    pub(crate) watch: LentWatch,
    /// Whether the request the site belongs to is being served; a context
    /// opened outside that window has nothing to bound it. Atomic, since a
    /// request a handler kept may be read elsewhere when the server ends it.
    pub live: std::sync::atomic::AtomicBool,
}

impl Clone for RequestContextSite {
    fn clone(&self) -> Self {
        Self {
            deadline: self.deadline,
            watch: self.watch.clone(),
            live: std::sync::atomic::AtomicBool::new(
                self.live.load(std::sync::atomic::Ordering::Acquire),
            ),
        }
    }
}

/// A connection's watch as a request of its holds it. The connection outlives
/// the handler of every request it reads, so it lends the watch without
/// counting it, and only a request its handler kept takes a share of its own.
pub(crate) struct LentWatch {
    watch: std::mem::ManuallyDrop<std::sync::Arc<super::http_server::PeerWatch>>,
    /// Whether this holds a share. Atomic, since a request a handler kept may
    /// be read elsewhere when it takes one.
    owned: std::sync::atomic::AtomicBool,
}

impl LentWatch {
    /// Lends `watch`.
    ///
    /// # Safety
    ///
    /// Once `watch` may be gone, this is dropped and otherwise left alone,
    /// unless [`Self::keep`] ran before.
    pub(crate) unsafe fn new(watch: &std::sync::Arc<super::http_server::PeerWatch>) -> Self {
        // SAFETY: the copy gives back no share unless `keep` takes one, and is
        // read only while a share is held (this function's contract).
        let watch = unsafe { std::ptr::read(watch) };
        Self {
            watch: std::mem::ManuallyDrop::new(watch),
            owned: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Takes a share, for a request that outlives its handler. Called by the
    /// connection's goroutine, while the lent watch is still held.
    pub(crate) fn keep(&self) {
        if !self.owned.load(Ordering::Relaxed) {
            std::mem::forget(std::sync::Arc::clone(&self.watch));
            self.owned.store(true, Ordering::Relaxed);
        }
    }

    /// Whether this is `watch`.
    pub(crate) fn is(&self, watch: &std::sync::Arc<super::http_server::PeerWatch>) -> bool {
        std::sync::Arc::ptr_eq(&self.watch, watch)
    }
}

impl std::ops::Deref for LentWatch {
    type Target = std::sync::Arc<super::http_server::PeerWatch>;

    fn deref(&self) -> &Self::Target {
        &self.watch
    }
}

impl Clone for LentWatch {
    fn clone(&self) -> Self {
        Self {
            watch: std::mem::ManuallyDrop::new(std::sync::Arc::clone(&self.watch)),
            owned: std::sync::atomic::AtomicBool::new(true),
        }
    }
}

impl Drop for LentWatch {
    fn drop(&mut self) {
        if *self.owned.get_mut() {
            // SAFETY: this holds a share, given back once, here.
            unsafe { std::mem::ManuallyDrop::drop(&mut self.watch) };
        }
    }
}

/// Body slice of a request: past `body_offset` when the h1 server
/// stored the raw request buffer, the whole vec otherwise.
pub(crate) fn request_body_slice(req: &GosHttpRequest) -> &[u8] {
    &req.body[req.body_offset.min(req.body.len())..]
}

impl GosHttpRequest {
    /// Builds a request from h2's parsed `(method, path?query,
    /// headers, body)` tuple. Mirrors the manually-parsed form
    /// `parse_request_into` produces for the h1 path.
    #[must_use]
    pub fn for_h2(
        method: String,
        path_and_query: String,
        headers: &[(String, String)],
        body: Vec<u8>,
    ) -> Self {
        Self {
            method,
            url: path_and_query,
            path_text: PathText::default(),
            // h2 names are already lowercase.
            headers: super::http_headers::HeaderBag::from_arrived(headers),
            body,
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
}

/// The text of a response body. A response built from bytes keeps them in
/// `body_bytes`, which the server sends, and derives this text from them on
/// its first read; until then it holds no string.
pub struct ResponseText(std::sync::atomic::AtomicPtr<c_char>);

impl ResponseText {
    /// Text that is the string `body`, which this takes over; null for none.
    pub const fn new(body: *mut c_char) -> Self {
        Self(std::sync::atomic::AtomicPtr::new(body))
    }

    /// Text not yet derived from the response's `body_bytes`.
    pub const fn pending() -> Self {
        Self::new(std::ptr::null_mut())
    }

    /// The string held, or null while none is.
    pub fn as_ptr(&self) -> *mut c_char {
        self.0.load(Ordering::Acquire)
    }

    /// Whether no string is held.
    pub fn is_null(&self) -> bool {
        self.as_ptr().is_null()
    }

    /// The string held, derived from `bytes` when there is none yet. The
    /// response may be shared, so a string derived on two threads at once is
    /// installed once and the other is freed.
    fn get_or_derive(&self, bytes: Option<&[u8]>) -> *mut c_char {
        let held = self.as_ptr();
        let Some(bytes) = bytes.filter(|_| held.is_null()) else {
            return held;
        };
        let derived = body_text(bytes);
        // SAFETY: `derived` is the fresh string made above; other threads may
        // read it once installed, so its count is updated atomically.
        unsafe { crate::c_abi::string::gos_rt_str_mark_shared(derived) };
        match self.0.compare_exchange(
            std::ptr::null_mut(),
            derived,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => derived,
            Err(installed) => {
                // SAFETY: `derived` lost the install and is still this call's own.
                unsafe { crate::c_abi::string::gos_rt_str_free(derived) };
                installed
            }
        }
    }
}

impl Drop for ResponseText {
    fn drop(&mut self) {
        // SAFETY: the pointer is null or the string this text owns.
        unsafe { crate::c_abi::string::gos_rt_str_free(*self.0.get_mut()) };
    }
}

/// An `http::Response`, a counted node compiled code shares like any other
/// runtime handle; the last release drops it.
pub struct GosHttpResponse {
    pub status: i64,
    pub body: ResponseText,
    pub headers: Vec<(String, String)>,
    /// Raw response bytes. Held so callers can access the binary
    /// payload (image downloads, gzipped content, etc.) via
    /// `resp.raw_bytes` without going through the UTF-8-lossy
    /// `body` field. `None` when the response came from a legacy
    /// constructor that didn't populate this - accessors should
    /// then fall back to the `body` c-string bytes.
    pub body_bytes: Option<Vec<u8>>,
    /// Content type recorded by the constructor; used by the server
    /// writer only when `headers` carries no explicit content-type.
    ///
    /// Borrowed for the constant kinds a handler answers with, so the two
    /// constructors a request path runs through allocate nothing for it.
    pub content_type: std::borrow::Cow<'static, str>,
    /// Stream-registry handle for streamed bodies; -1 = buffered.
    pub stream_handle: i64,
}

// A response's drop frees its body string and Rust-owned buffers only.
super::rc::managed_handle!(GosHttpResponse, leaf, share_response);

/// The body string is counted atomically once another goroutine can reach the
/// response. Until then only the goroutine that made it counts it.
fn share_response(response: &GosHttpResponse) {
    // SAFETY: the response holds a live string or null.
    unsafe { crate::c_abi::string::gos_rt_str_mark_shared(response.body.as_ptr()) };
}

super::rc::managed_handle!(GosHttpRequest);

/// Allocates `request` as a counted handle holding the caller's one share.
/// Compiled code shares and releases a request like any other counted value,
/// and its last release frees it.
pub(crate) fn request_handle(request: GosHttpRequest) -> *mut GosHttpRequest {
    super::rc::alloc_managed(request)
}

/// A request with no method, target, headers, or body.
pub(crate) fn empty_request() -> GosHttpRequest {
    GosHttpRequest {
        method: String::new(),
        url: String::new(),
        path_text: PathText::default(),
        headers: super::http_headers::HeaderBag::default(),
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

/// A request of its own holding what `source` holds, for a change that must
/// leave `source` as it was.
pub(crate) fn request_copy(source: &GosHttpRequest) -> GosHttpRequest {
    if source.context != 0 {
        // The copy holds a share of the context of its own.
        crate::c_abi::context::retain_handle(source.context);
    }
    GosHttpRequest {
        method: source.method.clone(),
        url: source.url.clone(),
        path_text: PathText::default(),
        headers: source.headers.clone(),
        body: request_body_slice(source).to_vec(),
        body_offset: 0,
        params: source.params.clone(),
        values: source.values.clone(),
        agent: source.agent.clone(),
        context: source.context,
        peer: source.peer.clone(),
        context_site: source.context_site.clone(),
        upgrade: source.upgrade.clone(),
    }
}

impl Drop for GosHttpRequest {
    fn drop(&mut self) {
        if self.context != 0 {
            crate::c_abi::context::release_handle(self.context);
        }
    }
}

/// The runtime's own share of a counted request it hands to compiled
/// handlers. Its fields are written only while no other holder has a share,
/// or through fields that are safe to write while others read them.
pub(crate) struct HeldRequest(std::ptr::NonNull<GosHttpRequest>);

impl HeldRequest {
    /// `request` as a counted handle this value holds the one share of.
    pub(crate) fn new(request: GosHttpRequest) -> Self {
        match std::ptr::NonNull::new(request_handle(request)) {
            Some(node) => Self(node),
            None => std::alloc::handle_alloc_error(std::alloc::Layout::new::<GosHttpRequest>()),
        }
    }

    /// The handle compiled code is lent.
    pub(crate) fn as_ptr(&self) -> *mut GosHttpRequest {
        self.0.as_ptr()
    }

    /// Whether a holder besides this one has a share, such as a value a
    /// handler kept after it returned.
    pub(crate) fn shared_elsewhere(&self) -> bool {
        // SAFETY: this value holds a share of the live node.
        !unsafe { crate::c_abi::rc::node_held_alone(self.0.as_ptr().cast()) }
    }

    /// Gives up this share and holds `fresh` instead.
    pub(crate) fn replace(&mut self, fresh: GosHttpRequest) {
        *self = Self::new(fresh);
    }

    /// Ends the request's context: cancelled, and given back when no other
    /// holder keeps the request, which otherwise gives it back with its last
    /// share.
    pub(crate) fn end_context(&mut self) {
        let ctx = self.context;
        if ctx == 0 {
            return;
        }
        if self.shared_elsewhere() {
            crate::c_abi::context::retire_request_context(ctx);
        } else {
            self.context = 0;
            crate::c_abi::context::close_request_context(ctx);
        }
    }
}

impl std::ops::Deref for HeldRequest {
    type Target = GosHttpRequest;

    fn deref(&self) -> &GosHttpRequest {
        // SAFETY: this value holds a share of the live node.
        unsafe { self.0.as_ref() }
    }
}

impl std::ops::DerefMut for HeldRequest {
    fn deref_mut(&mut self) -> &mut GosHttpRequest {
        // SAFETY: this value holds a share of the live node, and the server
        // writes a request's fields only between handler calls on a request
        // no other holder keeps (see the type's contract).
        unsafe { self.0.as_mut() }
    }
}

impl Drop for HeldRequest {
    fn drop(&mut self) {
        // SAFETY: this value's share, given back once.
        unsafe { crate::c_abi::rc::gos_rt_rc_release(self.0.as_ptr().cast()) };
    }
}

/// A counted copy of the request at `req`, or an empty one for null.
///
/// # Safety
/// `req` is null or a live request.
unsafe fn request_copy_handle(req: *const GosHttpRequest) -> *mut GosHttpRequest {
    if req.is_null() {
        return request_handle(empty_request());
    }
    // SAFETY: `req` is non-null and live (this function's contract).
    request_handle(request_copy(unsafe { &*req }))
}

/// Has a served request its handler kept hold its connection's watch itself,
/// now that the handler has returned.
///
/// # Safety
///
/// `request` is a live request whose connection is still open.
pub(crate) unsafe fn settle_request(request: *const GosHttpRequest) {
    // SAFETY: `request` is a live counted node (this function's contract).
    if !unsafe { crate::c_abi::rc::node_held_alone(request.cast_mut().cast()) } {
        // SAFETY: as above.
        if let Some(site) = unsafe { &*request }.context_site.as_ref() {
            site.watch.keep();
        }
    }
}

/// Allocates `response` as a counted handle holding the caller's one share.
pub(crate) fn response_handle(response: GosHttpResponse) -> *mut GosHttpResponse {
    super::rc::alloc_managed(response)
}

#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_http_client_new() -> *mut GosHttpClient {
    ffi_entry!({
        let config = ClientConfig::DEFAULT;
        let agent = build_agent(&config);
        Box::into_raw(Box::new(GosHttpClient { config, agent }))
    })
}

/// `http::Client::builder() -> ClientBuilder` - starts a client
/// configuration chain with `Client::new()`'s defaults.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_http_client_builder_new() -> *mut GosClientBuilder {
    ffi_entry!({
        Box::into_raw(Box::new(GosClientBuilder {
            config: ClientConfig::DEFAULT,
        }))
    })
}

/// `ClientBuilder::max_redirects(n) -> ClientBuilder` - mutates in
/// place and returns the same pointer (chainable). Negatives clamp
/// to 0 (never follow).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_client_builder_max_redirects(
    builder: *mut GosClientBuilder,
    n: i64,
) -> *mut GosClientBuilder {
    ffi_entry!({
        if !builder.is_null() {
            // SAFETY: `builder` is non-null (checked above), a live builder
            // `gos_rt_http_client_builder_new` boxed, nothing else accesses during the call
            // (C-ABI contract).
            unsafe { (*builder).config.max_redirects = clamp_max_redirects(n) };
        }
        builder
    })
}

/// `ClientBuilder::timeout_ms(t) -> ClientBuilder` - mutates in
/// place and returns the same pointer (chainable). Non-positive
/// values fall back to the 30 s default.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_client_builder_timeout_ms(
    builder: *mut GosClientBuilder,
    t: i64,
) -> *mut GosClientBuilder {
    ffi_entry!({
        if !builder.is_null() {
            // SAFETY: `builder` is non-null (checked above), a live builder
            // `gos_rt_http_client_builder_new` boxed, nothing else accesses during the call
            // (C-ABI contract).
            unsafe { (*builder).config.timeout_ms = clamp_timeout_ms(t) };
        }
        builder
    })
}

/// `ClientBuilder::cookie_jar(enabled) -> ClientBuilder` - toggles the
/// persistent cookie jar (chainable). When enabled, requests on the
/// built client reuse one agent so `Set-Cookie` survives across
/// requests; when disabled, every request gets a fresh agent.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_client_builder_cookie_jar(
    builder: *mut GosClientBuilder,
    enabled: i32,
) -> *mut GosClientBuilder {
    ffi_entry!({
        if !builder.is_null() {
            // SAFETY: `builder` is non-null (checked above), a live builder
            // `gos_rt_http_client_builder_new` boxed, nothing else accesses during the call
            // (C-ABI contract).
            unsafe { (*builder).config.cookie_jar = enabled != 0 };
        }
        builder
    })
}

/// `ClientBuilder::proxy(url) -> ClientBuilder` - routes every request
/// through `url` (chainable). An empty string clears the proxy.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_client_builder_proxy(
    builder: *mut GosClientBuilder,
    url: *const c_char,
) -> *mut GosClientBuilder {
    ffi_entry!({
        if !builder.is_null() {
            let proxy = if url.is_null() {
                None
            } else {
                // SAFETY: `url` is a String argument from compiled code, null or a live string body for the whole call.
                let s = unsafe { crate::c_abi::gos_str_arg_string(url) };
                if s.is_empty() { None } else { Some(s) }
            };
            // SAFETY: `builder` is non-null (checked above), a live builder
            // `gos_rt_http_client_builder_new` boxed, nothing else accesses during the call
            // (C-ABI contract).
            unsafe { (*builder).config.proxy = proxy };
        }
        builder
    })
}

/// `ClientBuilder::build() -> Client` - consumes the builder Box
/// (exactly once; the builder pointer is dead after this call) and
/// produces a configured client carrying a persistent ureq agent.
/// Like the legacy `gos_rt_http_client_new` allocation, the client
/// itself is never reclaimed by generated code: client locals are
/// opaque i64 handles with no drop registration, so both constructors
/// lean on process teardown (one allocation per built client).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_client_builder_build(
    builder: *mut GosClientBuilder,
) -> *mut GosHttpClient {
    ffi_entry!({
        let config = if builder.is_null() {
            ClientConfig::DEFAULT
        } else {
            // SAFETY: `builder` is non-null (checked above), the builder
            // `gos_rt_http_client_builder_new` boxed, which this call consumes (C-ABI contract).
            unsafe { Box::from_raw(builder) }.config
        };
        let agent = build_agent(&config);
        Box::into_raw(Box::new(GosHttpClient { config, agent }))
    })
}

/// Allocates the pending builder request the `client.<verb>(url)`
/// shims hand back for `.header(..)` / `.body(..)` / `.send()`
/// chaining. Captures the originating client's agent so the eventual
/// The `(String, String)` pairs a `Vec<(String, String)>` holds, each
/// element a 16-byte slot of two string words.
///
/// # Safety
/// `v` is null or a live `Vec` of string pairs.
unsafe fn string_pairs(v: *const GosVec) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if v.is_null() {
        return out;
    }
    // SAFETY: `v` is non-null (checked above), and this `unsafe fn`'s caller passes a live `Vec`.
    let vref = unsafe { &*v };
    // Each element is two string words, so a narrower slot holds no pair.
    if vref.ptr.is_null() || vref.len <= 0 || vref.elem_bytes < 16 {
        return out;
    }
    let elem = vref.elem_bytes as usize;
    let base = vref.ptr.as_ptr();
    for i in 0..vref.len as usize {
        // SAFETY: `i` counts below the vec's length, so the element's two words lie inside its
        // slot of at least 16 bytes; a slot may sit at any byte offset.
        let slot = unsafe { base.add(i * elem).cast::<i64>() };
        // SAFETY: as above.
        let (name, value) = unsafe { (slot.read_unaligned(), slot.add(1).read_unaligned()) };
        // SAFETY: each word is null or a live string body (C-ABI contract).
        let text = |word: i64| unsafe { crate::c_abi::gos_str_arg_string(word as *const c_char) };
        out.push((text(name), text(value)));
    }
    out
}

/// `http::Request { .. }` built in a program: the method, path, query,
/// header pairs, and body it names, with no socket behind it. The body is
/// `raw_body` when the literal gives one, else the bytes of `body`.
///
/// # Safety
/// Each string argument is null or a live string body; `headers` is null or
/// a live `Vec<(String, String)>`; `raw_body` is null or a live `Vec<u8>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_request_new(
    method: *const c_char,
    path: *const c_char,
    query: *const c_char,
    headers: *const GosVec,
    body: *const c_char,
    raw_body: *const GosVec,
    peer: *const c_char,
) -> *mut GosHttpRequest {
    ffi_entry!({
        // SAFETY: the string arguments are null or live string bodies (C-ABI contract).
        let text = |p: *const c_char| unsafe { crate::c_abi::gos_str_arg_string(p) };
        let (path, query) = (text(path), text(query));
        let url = if query.is_empty() {
            path
        } else {
            format!("{path}?{query}")
        };
        // SAFETY: `raw_body` is null or a live `Vec<u8>` (C-ABI contract).
        let raw = unsafe { crate::c_abi::vec::vec_bytes(raw_body) };
        let body = if raw.is_empty() {
            text(body).into_bytes()
        } else {
            raw
        };
        // The headers keep the order the program wrote them in.
        let request = GosHttpRequest {
            method: text(method),
            url,
            path_text: PathText::default(),
            // SAFETY: `headers` is null or a live `Vec<(String, String)>` (C-ABI contract).
            headers: unsafe { string_pairs(headers) }.as_slice().into(),
            body,
            body_offset: 0,
            params: Vec::new(),
            values: Vec::new(),
            agent: None,
            peer: text(peer),
            context_site: None,
            upgrade: None,
            context: 0,
        };
        request_handle(request)
    })
}

/// `.send()` honours its cookie jar / proxy / policy.
unsafe fn client_pending_request(
    method: &str,
    url: *const c_char,
    client: *const GosHttpClient,
) -> *mut GosHttpRequest {
    let url = if url.is_null() {
        String::new()
    } else {
        // SAFETY: this `unsafe fn`'s caller passes `url` live or null, which `gos_str_arg_string`
        // accepts.
        unsafe { crate::c_abi::gos_str_arg_string(url) }
    };
    let agent = if client.is_null() {
        None
    } else {
        // SAFETY: this function's contract covers `client`, as `client_agent` requires.
        Some(unsafe { client_agent(client) })
    };
    let mut request = empty_request();
    request.method = method.to_string();
    request.url = url;
    request.agent = agent;
    request_handle(request)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_client_get(
    client: *mut GosHttpClient,
    url: *const c_char,
) -> *mut GosHttpRequest {
    ffi_entry!({
        // SAFETY: `url` and `client` are this shim's arguments, each null or live for the call
        // (C-ABI contract), which `client_pending_request` accepts.
        unsafe { client_pending_request("GET", url, client) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_client_post(
    client: *mut GosHttpClient,
    url: *const c_char,
) -> *mut GosHttpRequest {
    ffi_entry!({
        // SAFETY: `url` and `client` are this shim's arguments, each null or live for the call
        // (C-ABI contract), which `client_pending_request` accepts.
        unsafe { client_pending_request("POST", url, client) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_client_put(
    client: *mut GosHttpClient,
    url: *const c_char,
) -> *mut GosHttpRequest {
    ffi_entry!({
        // SAFETY: `url` and `client` are this shim's arguments, each null or live for the call
        // (C-ABI contract), which `client_pending_request` accepts.
        unsafe { client_pending_request("PUT", url, client) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_client_options(
    client: *mut GosHttpClient,
    url: *const c_char,
) -> *mut GosHttpRequest {
    ffi_entry!({
        // SAFETY: `url` and `client` are this shim's arguments, each null or live for the call
        // (C-ABI contract), which `client_pending_request` accepts.
        unsafe { client_pending_request("OPTIONS", url, client) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_client_delete(
    client: *mut GosHttpClient,
    url: *const c_char,
) -> *mut GosHttpRequest {
    ffi_entry!({
        // SAFETY: `url` and `client` are this shim's arguments, each null or live for the call
        // (C-ABI contract), which `client_pending_request` accepts.
        unsafe { client_pending_request("DELETE", url, client) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_client_head(
    client: *mut GosHttpClient,
    url: *const c_char,
) -> *mut GosHttpRequest {
    ffi_entry!({
        // SAFETY: `url` and `client` are this shim's arguments, each null or live for the call
        // (C-ABI contract), which `client_pending_request` accepts.
        unsafe { client_pending_request("HEAD", url, client) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_request_header(
    req: *mut GosHttpRequest,
    name: *const c_char,
    value: *const c_char,
) -> *mut GosHttpRequest {
    ffi_entry!({
        if req.is_null() {
            return req;
        }
        let n = if name.is_null() {
            String::new()
        } else {
            // SAFETY: `name` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(name) }
        };
        let v = if value.is_null() {
            String::new()
        } else {
            // SAFETY: `value` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(value) }
        };
        // A request is a value: the chained builder answers one of its own.
        // SAFETY: `req` is a handle from compiled code, checked non-null above and live for the whole call.
        let copy = unsafe { request_copy_handle(req) };
        // SAFETY: `copy` is the live request just allocated.
        unsafe { (*copy).headers.push(&n, &v) };
        copy
    })
}

/// Mutating header insert used by the chained `req.headers.insert`
/// lowering (return-by-receiver kept off so the call has no value).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_request_set_header(
    req: *mut GosHttpRequest,
    name: *const c_char,
    value: *const c_char,
) {
    ffi_entry!({
        if req.is_null() {
            return;
        }
        let n = if name.is_null() {
            String::new()
        } else {
            // SAFETY: `name` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(name) }
        };
        let v = if value.is_null() {
            String::new()
        } else {
            // SAFETY: `value` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(value) }
        };
        // SAFETY: `req` is a handle from compiled code, checked non-null above and live for the whole call.
        let req = unsafe { &mut *req };
        req.headers.set(&n, &v);
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_request_get_header(
    req: *const GosHttpRequest,
    name: *const c_char,
) -> *mut c_char {
    ffi_entry!({
        if req.is_null() || name.is_null() {
            return alloc_cstring(b"");
        }
        // SAFETY: `name` is a String argument from compiled code, null or a live string body for the whole call.
        let wanted = unsafe { crate::c_abi::gos_str_arg_bytes(name) };
        // SAFETY: `req` is a handle from compiled code, checked non-null above and live for the whole call.
        let req = unsafe { &*req };
        alloc_cstring(req.headers.get(wanted).unwrap_or_default().as_bytes())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_request_body(
    req: *mut GosHttpRequest,
    body: *const c_char,
) -> *mut GosHttpRequest {
    ffi_entry!({
        if req.is_null() {
            return req;
        }
        let b = if body.is_null() {
            Vec::new()
        } else {
            // SAFETY: `body` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_bytes(body) }.to_vec()
        };
        // SAFETY: `req` is non-null (checked above) and a live request (C-ABI contract).
        let copy = unsafe { request_copy_handle(req) };
        // SAFETY: `copy` is the live request just allocated.
        unsafe {
            (*copy).body = b;
            (*copy).body_offset = 0;
        }
        copy
    })
}

/// `Request::send() -> Result<Response, errors::Error>` for the
/// chained builder (`client.post(url).header(..).body(..).send()`).
/// Reads the request, which its holders keep. Ok payload is a `*mut GosHttpResponse`;
/// transport failures pack the interp-matching error message so the
/// `.map_err(..)` / `?` surface behaves identically on every tier.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_request_send(req: *mut GosHttpRequest) -> i128 {
    ffi_entry!({
        if req.is_null() {
            return err_result_with_msg("Request::send: request is null");
        }
        // SAFETY: `req` is non-null (checked above) and live for the call (C-ABI contract).
        let request = unsafe { &*req };
        // Reuse the originating client's agent (cookie jar / proxy /
        // policy) when this request came from `client.<verb>(url)`;
        // a standalone request uses a default-policy agent.
        let agent = request.agent.clone().unwrap_or_else(default_agent);
        http_request_buffered(
            "Request::send",
            &request.method,
            &request.url,
            request_body_slice(request).to_vec(),
            &request.headers.to_pairs(),
            &agent,
        )
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_request_query(req: *const GosHttpRequest) -> *mut c_char {
    ffi_entry!({
        if req.is_null() {
            return alloc_cstring(b"");
        }
        // Naive query extraction: everything after the first `?`
        // in the URL (without the leading `?`).
        // SAFETY: `req` is a handle from compiled code, checked non-null above and live for the whole call.
        let url = &unsafe { &*req }.url;
        if let Some(pos) = url.find('?') {
            alloc_cstring(&url.as_bytes()[pos + 1..])
        } else {
            alloc_cstring(b"")
        }
    })
}

/// `request.context` - the request-scoped context, cancelled when the
/// request ends.
///
/// A handler passes it to anything that should stop with the request: a
/// database query, an outbound call, a spawned worker. It answers a
/// background context when the request has none, so a caller never has to
/// branch on its absence.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_request_context(
    req: *mut GosHttpRequest,
) -> *mut crate::c_abi::context::GosCtx {
    ffi_entry!({
        if req.is_null() {
            return std::ptr::with_exposed_provenance_mut(
                crate::c_abi::context::shared_background(),
            );
        }
        // SAFETY: `req` is a handle from compiled code, checked non-null above and live for the whole call.
        let request = unsafe { &mut *req };
        if request.context != 0 {
            return std::ptr::with_exposed_provenance_mut(request.context);
        }
        // A served request opens its context here, the first time its handler
        // asks for one: a handler that never does costs neither the allocation
        // nor the two turns of the live-request registry it would take.
        match crate::c_abi::http_server::open_served_request_context(request) {
            Some(ctx) => {
                request.context = ctx;
                std::ptr::with_exposed_provenance_mut(ctx)
            }
            None => {
                std::ptr::with_exposed_provenance_mut(crate::c_abi::context::shared_background())
            }
        }
    })
}

/// `request.peer_addr` - the `host:port` of the peer that sent this
/// request, or `""` when there is no socket behind it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_request_peer_addr(req: *const GosHttpRequest) -> *mut c_char {
    ffi_entry!({
        if req.is_null() {
            return alloc_cstring(b"");
        }
        // SAFETY: `req` is a handle from compiled code, checked non-null above and live for the whole call.
        alloc_cstring(unsafe { &*req }.peer.as_bytes())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_request_body_str(req: *const GosHttpRequest) -> *mut c_char {
    ffi_entry!({
        if req.is_null() {
            return alloc_cstring(b"");
        }
        // SAFETY: `req` is a handle from compiled code, checked non-null above and live for the whole call.
        alloc_cstring(request_body_slice(unsafe { &*req }))
    })
}

/// Raw request body bytes (binary-safe counterpart of `body`).
/// Resolves the body region through `request_body_slice` - the
/// same split `gos_rt_http_request_body_str` uses - so the h1
/// lazy-buffer and h2/builder direct-body shapes both work. The
/// returned vec is the canonical packed `Vec<u8>` shape produced by
/// `bytes_to_gosvec`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_request_raw_body(
    req: *const GosHttpRequest,
) -> *mut crate::c_abi::vec::GosVec {
    ffi_entry!({
        let bytes: &[u8] = if req.is_null() {
            &[]
        } else {
            // SAFETY: `req` is non-null (checked above) and live for the call (C-ABI contract).
            request_body_slice(unsafe { &*req })
        };
        super::encoding::bytes_to_gosvec(bytes)
    })
}

/// The path and query of a request target: what follows the host of an
/// absolute URL, or the whole of an origin-form target (`/a?b`).
fn request_target_path(url: &str) -> &[u8] {
    let origin_form = url.as_bytes();
    if origin_form.first() == Some(&b'/') {
        return origin_form;
    }
    let Some(rest) = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
    else {
        return origin_form;
    };
    match rest.find('/') {
        Some(at) => &rest.as_bytes()[at..],
        None => b"/",
    }
}

/// Returns the request's URL path (the part after the host).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_request_path(req: *const GosHttpRequest) -> *mut c_char {
    ffi_entry!({
        if req.is_null() {
            return alloc_cstring(b"");
        }
        // SAFETY: `req` is a handle from compiled code, checked non-null above and live for the whole call.
        let r = unsafe { &*req };
        // The interp tier serves `path` query-stripped (Go's `URL.Path`);
        // the raw request-target keeps `?query`, so cut it here for tier
        // parity. `request.query` carries it.
        let target = request_target_path(&r.url);
        // SAFETY: `req` is a live counted request node.
        let shared = unsafe { crate::c_abi::rc::node_is_shared(req.cast_mut().cast()) };
        let end = crate::c_abi::string::byte_find(target, b'?').unwrap_or(target.len());
        r.path_text.share(&target[..end], shared)
    })
}

/// Shared lookup for the router-captured path parameter `name`.
unsafe fn path_param_lookup(req: *const GosHttpRequest, name: *const c_char) -> Option<String> {
    if req.is_null() || name.is_null() {
        return None;
    }
    // SAFETY: this `unsafe fn`'s caller passes `name` live; non-null, checked above.
    let wanted = unsafe { crate::c_abi::gos_str_arg_lossy(name) };
    // SAFETY: `req` is non-null (checked above), and this `unsafe fn`'s caller passes a live
    // `GosHttpRequest`.
    let r = unsafe { &*req };
    r.params
        .iter()
        .find(|(k, _)| *k == *wanted)
        .map(|(_, v)| v.clone())
}

/// `Request.path_value(name) -> String` - the router-captured path
/// parameter for `name`, or `""` when the request didn't match a
/// pattern carrying that capture. Mirrors Go's `http.Request.PathValue`.
/// Populated by `gos_rt_router_serve`; empty for a plain
/// `http::serve(addr, app)` that routes by hand.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_request_path_value(
    req: *const GosHttpRequest,
    name: *const c_char,
) -> *mut c_char {
    ffi_entry!({
        // SAFETY: `req`, `name` are this shim's arguments, live for the call (C-ABI contract) or
        // null, which `path_param_lookup` accepts.
        match unsafe { path_param_lookup(req, name) } {
            Some(v) => alloc_cstring(v.as_bytes()),
            None => alloc_cstring(b""),
        }
    })
}

/// `Request.path_int(name) -> Option<i64>` - the captured path
/// parameter parsed as a base-10 integer (the typed extractor for
/// `/users/{id}` where `id` is numeric). `None` when the capture is
/// absent or not an integer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_request_path_int(
    req: *const GosHttpRequest,
    name: *const c_char,
) -> i128 {
    ffi_entry!({
        // SAFETY: `req`, `name` are this shim's arguments, live for the call (C-ABI contract) or
        // null, which `path_param_lookup` accepts.
        match unsafe { path_param_lookup(req, name) }.and_then(|s| s.trim().parse::<i64>().ok()) {
            Some(n) => crate::c_abi::result::gos_rt_result_new(0, n),
            None => crate::c_abi::result::gos_rt_result_new(1, 0),
        }
    })
}

/// `Request.path_float(name) -> Option<f64>` - the captured path
/// parameter parsed as an `f64`. `None` when absent or unparseable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_request_path_float(
    req: *const GosHttpRequest,
    name: *const c_char,
) -> i128 {
    ffi_entry!({
        // SAFETY: `req`, `name` are this shim's arguments, live for the call (C-ABI contract) or
        // null, which `path_param_lookup` accepts.
        match unsafe { path_param_lookup(req, name) }.and_then(|s| s.trim().parse::<f64>().ok()) {
            Some(n) => crate::c_abi::result::gos_rt_result_new_f64(0, n),
            None => crate::c_abi::result::gos_rt_result_new_f64(1, 0.0),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_request_method(req: *const GosHttpRequest) -> *mut c_char {
    ffi_entry!({
        if req.is_null() {
            return alloc_cstring(b"");
        }
        // SAFETY: `req` is a handle from compiled code, checked non-null above and live for the whole call.
        let method = unsafe { &*req }.method.as_bytes();
        crate::c_abi::string::http_method_string(method).unwrap_or_else(|| alloc_cstring(method))
    })
}

/// The response's own share of the body string `body` (released when the
/// response is); null passes through as null. A literal is used as it is and
/// a counted string is shared, so a body costs no copy, except one in an
/// arena region, which the response may outlive.
///
/// # Safety
///
/// `body` is null or a live string body.
#[inline]
unsafe fn gos_response_own_body(body: *const c_char) -> *mut c_char {
    if body.is_null() {
        return std::ptr::null_mut();
    }
    if crate::c_abi::rc::in_region_arena(body.cast()) {
        // SAFETY: this `unsafe fn`'s caller passes `body` live.
        return alloc_cstring(unsafe { crate::c_abi::gos_str_arg_bytes(body) });
    }
    share_body(body)
}

/// A new share of the live body string `body`.
fn share_body(body: *const c_char) -> *mut c_char {
    // SAFETY: `body` is a live string body (callers' contract); retaining a
    // literal does nothing.
    unsafe { crate::c_abi::string::gos_rt_str_retain_typed(body) };
    body.cast_mut()
}

/// Gives back a share of a response; the last share drops it and the body
/// it owns. The server gives back a handler's answer through
/// `drop_handler_result` once it is written. Null is a no-op.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_response_free(response: *mut GosHttpResponse) {
    ffi_entry!({
        if response.is_null() {
            return;
        }
        // SAFETY: `response` is a counted handle holding the share this call gives
        // back (C-ABI contract).
        unsafe { super::rc::gos_rt_rc_release(response.cast()) };
    });
}

/// Box-allocates a `text/plain` response with the given status and an owned
/// copy of `body`; freed by `drop_handler_result`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_response_text_new(
    status: i64,
    body: *const c_char,
) -> *mut GosHttpResponse {
    ffi_entry!({
        // Box-allocate per request rather than reusing a per-thread
        // buffer. The thread-local optimization saved a malloc/free
        // pair, but exposed a subtle aliasing hazard under concurrent
        // load: when many connection threads exit in rapid succession,
        // the TLS-owned `headers: Vec<(String, String)>` had its drop
        // path running concurrently with whatever code happened to be
        // using the response pointer. Switching to Box::into_raw +
        // Box::from_raw makes ownership explicit - `drop_handler_result`
        // is the unique reclaim site.
        crate::c_abi::http_client::response_handle(GosHttpResponse {
            status,
            // SAFETY: `body` is this shim's argument, as `gos_response_own_body` requires (C-ABI
            // contract).
            body: ResponseText::new(unsafe { gos_response_own_body(body) }),
            headers: Vec::new(),
            body_bytes: None,
            content_type: std::borrow::Cow::Borrowed("text/plain; charset=utf-8"),
            stream_handle: -1,
        })
    })
}

/// Box-allocates an `application/json` response with the given status and an
/// owned copy of `body`; freed by `drop_handler_result`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_response_json_new(
    status: i64,
    body: *const c_char,
) -> *mut GosHttpResponse {
    ffi_entry!({
        crate::c_abi::http_client::response_handle(GosHttpResponse {
            status,
            // SAFETY: `body` is this shim's argument, as `gos_response_own_body` requires (C-ABI
            // contract).
            body: ResponseText::new(unsafe { gos_response_own_body(body) }),
            headers: Vec::new(),
            body_bytes: None,
            content_type: std::borrow::Cow::Borrowed("application/json"),
            stream_handle: -1,
        })
    })
}

/// `Response::stream(status, content_type, rs) -> Response` - wraps a
/// live `ResponseStream` so the server drains it to the client as
/// chunked frames (proxy passthrough). `rs` points at the 3-slot blob
/// `[handle, status, content_type]` from `gos_rt_http_stream`.
/// Construction CONSUMES the stream: the handle moves out of the
/// client registry, so a later `next_chunk` / `next_line` on the same
/// `ResponseStream` yields `None`, and a second serve of the same
/// handle answers an empty chunked body. Mirrors the interp tier's
/// `builtin_http_response_stream` exactly.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_response_stream_new(
    status: i64,
    content_type: *const c_char,
    rs: *const i64,
) -> *mut GosHttpResponse {
    ffi_entry!({
        // SAFETY: `rs` is null or addresses the stream's handle word (C-ABI contract).
        let handle = unsafe { rs.as_ref() }.copied().unwrap_or(-1);
        stream_consume_for_response(handle);
        let ct = if content_type.is_null() {
            String::new()
        } else {
            // SAFETY: `content_type` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(content_type) }
        };
        crate::c_abi::http_client::response_handle(GosHttpResponse {
            status,
            body: ResponseText::pending(),
            headers: Vec::new(),
            body_bytes: None,
            content_type: std::borrow::Cow::Owned(ct),
            stream_handle: handle,
        })
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_response_status(resp: *const GosHttpResponse) -> i64 {
    ffi_entry!({
        if resp.is_null() {
            return 0;
        }
        // SAFETY: `resp` is a handle from compiled code, checked non-null above and live for the whole call.
        unsafe { (*resp).status }
    })
}

#[unsafe(no_mangle)]
/// `resp.body`: a share of the body string, which the caller owns and gives
/// back, as every string a runtime accessor answers is.
pub unsafe extern "C" fn gos_rt_http_response_body(resp: *const GosHttpResponse) -> *mut c_char {
    ffi_entry!({
        if resp.is_null() {
            return alloc_cstring(b"");
        }
        // SAFETY: `resp` is a handle from compiled code, checked non-null above and live for the whole call.
        let response = unsafe { &*resp };
        let body = response.body.get_or_derive(response.body_bytes.as_deref());
        if body.is_null() {
            return alloc_cstring(b"");
        }
        // SAFETY: a live response's non-null `body` is the string it owns.
        unsafe { crate::c_abi::string::gos_rt_str_retain(body) };
        body
    })
}

/// Returns the raw response bytes as a freshly allocated `Vec<u8>`
/// (`*mut GosVec`), preserving the exact transport bytes including
/// non-UTF-8 sequences. Mirrors the interp tier's `resp.raw_bytes`
/// field used by binary-download callers (image fetch, gzip body,
/// etc.). When the response was built without bytes (`text_new` /
/// `json_new`), falls back to the c-string bytes.
///
/// Representation contract: the returned vec is packed with
/// `elem_bytes = 1`, matching `bytes_to_gosvec`. Every
/// consumer must honor the stride: the codegen inline get/set
/// fast paths and the `gos_rt_vec_*` element helpers (first /
/// last / contains / count_of / index_of / loads / stores) are
/// stride-aware. Cross-tier coverage:
/// `feature-testing-examples/http_raw_bytes.gos`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_response_raw_bytes(
    resp: *const GosHttpResponse,
) -> *mut crate::c_abi::vec::GosVec {
    ffi_entry!({
        let bytes: &[u8] = if resp.is_null() {
            &[]
        // SAFETY: `resp` is non-null (checked above) and live for the call (C-ABI contract).
        } else if let Some(stored) = unsafe { &(*resp).body_bytes } {
            stored.as_slice()
        } else {
            // SAFETY: `resp` is non-null (checked above) and live for the call (C-ABI contract).
            let cstr_ptr = unsafe { (*resp).body.as_ptr() };
            if cstr_ptr.is_null() {
                &[]
            } else {
                // SAFETY: `cstr_ptr` is the response's non-null body, a live string it owns.
                unsafe { crate::c_abi::gos_str_arg_bytes(cstr_ptr) }
            }
        };
        // The body is copied into a byte vec sized for it in one move.
        let len_i64 = bytes.len() as i64;
        let v = crate::c_abi::vec::gos_rt_vec_with_capacity(1, len_i64);
        // SAFETY: `v` is the fresh vec made above, or null.
        let fresh = unsafe { v.as_mut() };
        if !bytes.is_empty()
            && let Some(vec_ref) = fresh
            && !vec_ref.ptr.is_null()
        {
            // SAFETY: the fresh buffer has capacity for `bytes.len()` bytes and does not
            // overlap the response's body.
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), vec_ref.ptr.as_ptr(), bytes.len());
            }
            vec_ref.len = len_i64;
        }
        v
    })
}

/// Returns the response's content type (`r.content_type`); empty
/// string when the upstream response carried no content-type header.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_response_content_type(
    resp: *const GosHttpResponse,
) -> *mut c_char {
    ffi_entry!({
        if resp.is_null() {
            return alloc_cstring(b"");
        }
        // SAFETY: `resp` is non-null (checked above) and live for the call (C-ABI contract).
        alloc_cstring(unsafe { &(*resp).content_type }.as_bytes())
    })
}

/// The path and the query of a request URL, split at its first `?`.
fn split_request_url(url: &str) -> (&str, &str) {
    url.split_once('?').unwrap_or((url, ""))
}

/// A request URL of `path` and `query`.
fn join_request_url(path: &str, query: &str) -> String {
    if query.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{query}")
    }
}

/// `req.<field> = value` on a request a program holds: a copy of `req` with
/// one field changed, which the assignment stores in place of the request it
/// held, so another binding that shared `req` keeps the request it had. The
/// field codes follow the order `http::Request` declares its fields in:
/// `method`, `path`, `query`, `query_pairs`, `headers`, `body`, `raw_body`,
/// `peer_addr`, `context`. A field that another one reads from follows it:
/// `query_pairs` is the parsed `query`, and `body` the text of `raw_body`.
///
/// # Safety
/// `req` is null or a live request; `value` is the field's value word: a
/// string for a text field, a `Vec<(String, String)>` for `query_pairs` and
/// `headers`, a `Vec<u8>` for `raw_body`, and a context handle for `context`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_request_with_field(
    req: *const GosHttpRequest,
    field: i64,
    value: i64,
) -> *mut GosHttpRequest {
    ffi_entry!({
        let mut copy = if req.is_null() {
            empty_request()
        } else {
            // SAFETY: `req` is non-null and live (caller contract).
            request_copy(unsafe { &*req })
        };
        // SAFETY: the value word is the field's own (caller contract).
        unsafe { set_request_field(&mut copy, field, value) };
        request_handle(copy)
    })
}

/// `req.<field> = value` through a reference: the request the reference
/// names takes the field in place. Codes as for [`gos_rt_http_request_with_field`].
///
/// # Safety
/// `req` is null or a live request no other value shares; `value` as for
/// [`gos_rt_http_request_with_field`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_request_set_field(
    req: *mut GosHttpRequest,
    field: i64,
    value: i64,
) {
    ffi_entry!({
        if !req.is_null() {
            // SAFETY: `req` is non-null and live, and `value` the field's own (caller contract).
            unsafe { set_request_field(&mut *req, field, value) };
        }
    });
}

/// Sets field `field` of `request` to the value word `value`.
///
/// # Safety
/// `value` is the value word of the field the code names.
unsafe fn set_request_field(request: &mut GosHttpRequest, field: i64, value: i64) {
    let text = || {
        // SAFETY: a text field's value word is a string (caller contract).
        unsafe { crate::c_abi::gos_str_arg_string(value as usize as *const c_char) }
    };
    let pairs = || {
        // SAFETY: a pair field's value word is a `Vec<(String, String)>` (caller contract).
        unsafe { string_pairs(value as usize as *const GosVec) }
    };
    match field {
        0 => request.method = text(),
        1 => {
            let query = split_request_url(&request.url).1.to_string();
            request.url = join_request_url(&text(), &query);
            request.path_text.clear();
        }
        2 => {
            let path = split_request_url(&request.url).0.to_string();
            request.url = join_request_url(&path, &text());
        }
        3 => {
            let path = split_request_url(&request.url).0.to_string();
            let query = super::http_query::encode_query_pairs(&pairs());
            request.url = join_request_url(&path, &query);
        }
        4 => request.headers = pairs().as_slice().into(),
        5 => {
            request.body = text().into_bytes();
            request.body_offset = 0;
        }
        6 => {
            // SAFETY: `raw_body`'s value word is a `Vec<u8>` (caller contract).
            request.body = unsafe { crate::c_abi::vec::vec_bytes(value as usize as *const GosVec) };
            request.body_offset = 0;
        }
        7 => request.peer = text(),
        8 => request.context = value as usize,
        _ => {}
    }
}

/// `resp.<field> = value` on a response a program holds, as
/// [`gos_rt_http_request_with_field`] for a request. The field codes follow
/// the order `http::Response` declares its fields in: `status`, `body`,
/// `raw_bytes`, `content_type`, `location`, `headers`. `body` is the text of
/// `raw_bytes`, and `location` the `Location` header.
///
/// # Safety
/// `resp` is null or a live response; `value` is the field's value word: an
/// integer for `status`, a string for a text field, a `Vec<u8>` for
/// `raw_bytes`, and a `Vec<(String, String)>` for `headers`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_response_with_field(
    resp: *const GosHttpResponse,
    field: i64,
    value: i64,
) -> *mut GosHttpResponse {
    ffi_entry!({
        // SAFETY: `resp` is null or live (caller contract).
        let mut copy = unsafe { response_copy(resp) };
        // SAFETY: the value word is the field's own (caller contract).
        unsafe { set_response_field(&mut copy, field, value) };
        response_handle(copy)
    })
}

/// A response of its own with the fields of `resp`, or an empty `200` for
/// null.
///
/// # Safety
/// `resp` is null or a live response.
unsafe fn response_copy(resp: *const GosHttpResponse) -> GosHttpResponse {
    if resp.is_null() {
        return GosHttpResponse {
            status: 200,
            body: ResponseText::new(alloc_cstring(b"")),
            headers: Vec::new(),
            body_bytes: None,
            content_type: std::borrow::Cow::Borrowed(""),
            stream_handle: -1,
        };
    }
    // SAFETY: `resp` is non-null and live (this function's contract).
    let source = unsafe { &*resp };
    let body_ptr = source.body.as_ptr();
    let body = if body_ptr.is_null() && source.body_bytes.is_some() {
        std::ptr::null_mut()
    } else if body_ptr.is_null() {
        alloc_cstring(b"")
    } else {
        // A response's body is never written in place, so the copy shares it.
        share_body(body_ptr)
    };
    GosHttpResponse {
        status: source.status,
        body: ResponseText::new(body),
        headers: source.headers.clone(),
        body_bytes: source.body_bytes.clone(),
        content_type: source.content_type.clone(),
        stream_handle: source.stream_handle,
    }
}

/// `resp.<field> = value` through a reference: the response the reference
/// names takes the field in place. Codes as for [`gos_rt_http_response_with_field`].
///
/// # Safety
/// `resp` is null or a live response no other value shares; `value` as for
/// [`gos_rt_http_response_with_field`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_response_set_field(
    resp: *mut GosHttpResponse,
    field: i64,
    value: i64,
) {
    ffi_entry!({
        if !resp.is_null() {
            // SAFETY: `resp` is non-null and live, and `value` the field's own (caller contract).
            unsafe { set_response_field(&mut *resp, field, value) };
        }
    });
}

/// Sets field `field` of `response` to the value word `value`.
///
/// # Safety
/// `value` is the value word of the field the code names.
unsafe fn set_response_field(response: &mut GosHttpResponse, field: i64, value: i64) {
    let text = || {
        // SAFETY: a text field's value word is a string (caller contract).
        unsafe { crate::c_abi::gos_str_arg_string(value as usize as *const c_char) }
    };
    match field {
        0 => response.status = value,
        1 => {
            response.body = ResponseText::new(alloc_cstring(text().as_bytes()));
            // Other goroutines may already reach the response.
            share_response(response);
            response.body_bytes = None;
        }
        2 => {
            // SAFETY: `raw_bytes`'s value word is a `Vec<u8>` (caller contract).
            let bytes = unsafe { crate::c_abi::vec::vec_bytes(value as usize as *const GosVec) };
            response.body = ResponseText::pending();
            response.body_bytes = Some(bytes);
        }
        3 => response.content_type = std::borrow::Cow::Owned(text()),
        4 => {
            response
                .headers
                .retain(|(name, _)| !name.eq_ignore_ascii_case("location"));
            response.headers.push(("location".to_string(), text()));
        }
        5 => {
            // SAFETY: `headers`'s value word is a `Vec<(String, String)>` (caller contract).
            response.headers = unsafe { string_pairs(value as usize as *const GosVec) };
        }
        _ => {}
    }
}

/// Returns the response's `Location` header (`r.location`); empty
/// string when absent. Mirrors the interp tier's lifted `location`
/// field.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_response_location(
    resp: *const GosHttpResponse,
) -> *mut c_char {
    ffi_entry!({
        if resp.is_null() {
            return alloc_cstring(b"");
        }
        // SAFETY: `resp` is non-null (checked above) and live for the call (C-ABI contract).
        let found = unsafe { &(*resp).headers }
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("location"))
            .map_or(String::new(), |(_, v)| v.clone());
        alloc_cstring(found.as_bytes())
    })
}

/// Slot layout of the header vecs returned by
/// [`gos_rt_http_response_headers`]: 16-byte `(name, value)` tuples whose
/// two words both own fresh c-strings, unconditionally.
static HEADER_SLOT_CHILDREN: crate::c_abi::vec::SlotLayout<2> =
    crate::c_abi::vec::SlotLayout::new([
        crate::c_abi::vec::VecSlotChild::new(-1, 0, 0, crate::c_abi::vec::vec_elem_kind::STRING),
        crate::c_abi::vec::VecSlotChild::new(-1, 0, 1, crate::c_abi::vec::vec_elem_kind::STRING),
    ]);

/// Builds the `GosVec` of 16-byte `(*c_char, *c_char)` slots shared by
/// the request/response header accessors. The vec owns the slot
/// c-strings (consumer loops borrow them); `gos_rt_vec_free` deep-frees
/// every slot via the registered slot-children layout, including slots
/// an early `break` never reached.
fn header_pairs_to_gosvec(pairs: &[(String, String)]) -> *mut crate::c_abi::vec::GosVec {
    pairs_to_gosvec(pairs.len(), |push| {
        for (name, value) in pairs {
            push(name, value);
        }
    })
}

/// A `Vec<(String, String)>` of the pairs `fill` hands to the push it is
/// given, about `count` of them.
fn pairs_to_gosvec(
    count: usize,
    fill: impl FnOnce(&mut dyn FnMut(&str, &str)),
) -> *mut crate::c_abi::vec::GosVec {
    #[repr(C)]
    struct Pair {
        name: i64,
        value: i64,
    }
    let v = crate::c_abi::vec::gos_rt_vec_with_capacity(16, count as i64);
    fill(&mut |name, value| {
        let entry = Pair {
            name: crate::c_abi::string::alloc_text_cstring(name) as i64,
            value: crate::c_abi::string::alloc_text_cstring(value) as i64,
        };
        // SAFETY: `v` is the fresh vec made above, or null, which `gos_rt_vec_push` accepts, and
        // `entry` is one 16-byte element.
        unsafe {
            crate::c_abi::vec::gos_rt_vec_push(v, std::ptr::addr_of!(entry).cast::<u8>());
        }
    });
    // Tagged after the pushes - the vec owns the fresh strings.
    // SAFETY: `v` is the live vec built above.
    unsafe { crate::c_abi::vec::vec_set_slot_children(v, &HEADER_SLOT_CHILDREN) };
    v
}

/// Returns upstream response headers as a `GosVec` of 16-byte `(*c_char, *c_char)` slots.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_response_headers(
    resp: *const GosHttpResponse,
) -> *mut crate::c_abi::vec::GosVec {
    ffi_entry!({
        let pairs: &[(String, String)] = if resp.is_null() {
            &[]
        } else {
            // SAFETY: `resp` is non-null (checked above) and live for the call (C-ABI contract).
            unsafe { &(*resp).headers }
        };
        header_pairs_to_gosvec(pairs)
    })
}

/// Returns inbound request headers as a `GosVec` of 16-byte `(*c_char, *c_char)` slots.
/// Names arrive lowercased, deduplicated, and name-sorted from
/// `parse_request_into`, matching the interp server's `Headers` map view.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_request_headers(
    req: *const GosHttpRequest,
) -> *mut crate::c_abi::vec::GosVec {
    ffi_entry!({
        if req.is_null() {
            return header_pairs_to_gosvec(&[]);
        }
        // SAFETY: `req` is non-null (checked above) and live for the call (C-ABI contract).
        header_pairs_to_gosvec(&unsafe { &*req }.headers.to_pairs())
    })
}

/// The request's query string parsed into decoded `(name, value)`
/// pairs, in the order they appear.
///
/// A field on the Gossamer side and a parse on this one: the query is
/// carried in the URL, so the pairs are derived on each read rather than
/// stored. `a=1&b`, and a repeated name, both answer what they say -
/// a bare name pairs with the empty string, and a repeat is a second
/// entry rather than a replacement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_request_query_pairs(
    req: *const GosHttpRequest,
) -> *mut crate::c_abi::vec::GosVec {
    ffi_entry!({
        if req.is_null() {
            return header_pairs_to_gosvec(&[]);
        }
        // SAFETY: `req` is a handle from compiled code, checked non-null above and live for the whole call.
        let url = &unsafe { &*req }.url;
        let query = memchr::memchr(b'?', url.as_bytes()).map_or("", |pos| &url[pos + 1..]);
        if query.is_empty() {
            return header_pairs_to_gosvec(&[]);
        }
        let count = query.bytes().filter(|&byte| byte == b'&').count() + 1;
        pairs_to_gosvec(count, |push| {
            super::http_query::for_each_query_pair(query, push);
        })
    })
}

/// `Request.query_value(name) -> Option<String>`: the first decoded value for
/// `name` in the request's query, read without building every pair.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_request_query_value(
    req: *const GosHttpRequest,
    name: *const c_char,
) -> i128 {
    ffi_entry!({
        if req.is_null() || name.is_null() {
            return crate::c_abi::result::gos_rt_result_new(1, 0);
        }
        // SAFETY: `name` is a String argument from compiled code, checked non-null above and
        // live for the whole call.
        let wanted = unsafe { crate::c_abi::gos_str_arg_lossy(name) };
        // SAFETY: `req` is a handle from compiled code, checked non-null above and live for the
        // whole call.
        let url = &unsafe { &*req }.url;
        let query = memchr::memchr(b'?', url.as_bytes()).map_or("", |pos| &url[pos + 1..]);
        match super::http_query::with_query_value(query, &wanted, |value| {
            alloc_cstring(value.as_bytes())
        }) {
            Some(value) => crate::c_abi::result::gos_rt_result_new(0, value as i64),
            None => crate::c_abi::result::gos_rt_result_new(1, 0),
        }
    })
}

/// Query-string parsing, shared with every target: the module holding it is
/// not gated on a native platform, so the bytecode VM, both compiled tiers,
/// and a wasm build all read a query with the same parser.
pub use super::http_query::{decode_query_component, parse_query_pairs};

/// Sets `Header: Value` on a response, replacing any prior value
/// with the same case-insensitive name. Used by the chained
/// `r.headers.insert(name, value)` lowering.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_response_set_header(
    resp: *mut GosHttpResponse,
    name: *const c_char,
    value: *const c_char,
) {
    ffi_entry!({
        if resp.is_null() {
            return;
        }
        let n = if name.is_null() {
            String::new()
        } else {
            // SAFETY: `name` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(name) }
        };
        let v = if value.is_null() {
            String::new()
        } else {
            // SAFETY: `value` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(value) }
        };
        // SAFETY: `resp` is a handle from compiled code, checked non-null above and live for the whole call.
        let resp = unsafe { &mut *resp };
        resp.headers.retain(|(k, _)| !k.eq_ignore_ascii_case(&n));
        resp.headers.push((n, v));
    });
}

/// `resp.with_header(name, value)`: a response of its own with the header
/// set, replacing a prior header of the same case-insensitive name as
/// [`gos_rt_http_response_set_header`] does. `resp` is left as it was.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_response_with_header(
    resp: *mut GosHttpResponse,
    name: *const c_char,
    value: *const c_char,
) -> *mut GosHttpResponse {
    ffi_entry!({
        // SAFETY: `resp` is null or live (C-ABI contract).
        let copy = response_handle(unsafe { response_copy(resp) });
        // SAFETY: `copy` is the live response just built, and `name` and `value` are this
        // shim's arguments, live for the call or null, which `set_header` accepts.
        unsafe { gos_rt_http_response_set_header(copy, name, value) };
        copy
    })
}

/// `resp.with_added_header(name, value)`: a response of its own with the
/// header added after any it already has of that name, for a header that
/// repeats (`Set-Cookie`). `resp` is left as it was.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_response_with_added_header(
    resp: *mut GosHttpResponse,
    name: *const c_char,
    value: *const c_char,
) -> *mut GosHttpResponse {
    ffi_entry!({
        // SAFETY: `resp` is null or live (C-ABI contract).
        let copy = response_handle(unsafe { response_copy(resp) });
        if copy.is_null() {
            return copy;
        }
        // SAFETY: `name` and `value` are String arguments from compiled code,
        // null or live string bodies for the whole call.
        let (n, v) = unsafe {
            (
                crate::c_abi::gos_str_arg_string(name),
                crate::c_abi::gos_str_arg_string(value),
            )
        };
        // SAFETY: `copy` is the live response just built.
        unsafe { (*copy).headers.push((n, v)) };
        copy
    })
}

/// Overrides the constructor-recorded content type. Emitted by the
/// `http::Response { content_type: … }` struct-literal lowering on the
/// compiled tiers; the server writers fall back to this value when the
/// header list carries no explicit content-type (same precedence as
/// the interp tier's `value_to_response`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_response_set_content_type(
    resp: *mut GosHttpResponse,
    content_type: *const c_char,
) {
    ffi_entry!({
        if resp.is_null() || content_type.is_null() {
            return;
        }
        // SAFETY: `content_type` is a String argument from compiled code, null or a live string body for the whole call.
        let ct = unsafe { crate::c_abi::gos_str_arg_string(content_type) };
        // SAFETY: `resp` is a handle from compiled code, checked non-null above and live for the whole call.
        unsafe { (*resp).content_type = ct.into() };
    });
}

/// The `body` text of a response whose exact bytes are `bytes`: each byte
/// sequence that is not UTF-8 reads as U+FFFD, as on the VM. The server sends
/// the bytes themselves.
pub(crate) fn body_text(bytes: &[u8]) -> *mut c_char {
    alloc_cstring(String::from_utf8_lossy(bytes).as_bytes())
}

/// Replaces the response body with the bytes of a `GosVec`. Emitted by
/// the `http::Response { body: [104u8, …] }` struct-literal lowering on
/// the compiled tiers (the interp's `value_to_response` accepts byte
/// arrays as bodies). Stride-aware: a packed `elem_bytes == 1` vec is
/// copied directly; the canonical i64-per-slot layout narrows each slot
/// to its low byte, matching the interp's u8 narrowing. Updates both
/// the c-string `body` (read by the server writers) and `body_bytes`
/// (read by `.raw_bytes`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_response_set_body_bytes(
    resp: *mut GosHttpResponse,
    bytes: *const crate::c_abi::vec::GosVec,
) {
    ffi_entry!({
        if resp.is_null() {
            return;
        }
        // SAFETY: `bytes` is this shim's argument, null or a live `Vec<u8>` (C-ABI contract),
        // which `vec_bytes` accepts.
        let collected: Vec<u8> = unsafe { crate::c_abi::vec::vec_bytes(bytes) };
        // SAFETY: `resp` is a handle from compiled code, checked non-null above and live for the whole call.
        let r = unsafe { &mut *resp };
        r.body = ResponseText::pending();
        r.body_bytes = Some(collected);
    });
}

/// Reads `Header` value from a response, empty string when absent.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_response_get_header(
    resp: *const GosHttpResponse,
    name: *const c_char,
) -> *mut c_char {
    ffi_entry!({
        if resp.is_null() || name.is_null() {
            return alloc_cstring(b"");
        }
        // SAFETY: `name` is a String argument from compiled code, null or a live string body for the whole call.
        let n = unsafe { crate::c_abi::gos_str_arg_lossy(name) };
        // SAFETY: `resp` is a handle from compiled code, checked non-null above and live for the whole call.
        let resp = unsafe { &*resp };
        let found = resp
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(&n))
            .map_or("", |(_, v)| v.as_str());
        alloc_cstring(found.as_bytes())
    })
}

// ---------------------------------------------------------------
// http::stream - POST/GET that returns a line-by-line body reader
// keyed by an integer handle. Mirrors the interp's
// `builtin_http_stream` shape: the call returns a
// `Result<ResponseStream, errors::Error>` whose Ok payload is a
// 3-slot heap aggregate `[__handle: i64, status: i64, content_type:
// *c_char]`. Subsequent `.next_line()` calls dispatch to
// `gos_rt_http_stream_next_line`.
//
// Implementation: the wire reader stays open across FFI calls by
// living inside a process-global `Mutex<HashMap<i64, BufReader>>`
// keyed by the handle stashed in the ResponseStream blob.
// `next_line` calls `read_line` on the held reader so SSE bodies
// stream live (askq's `[thinking…]` dots arrive token-by-token
// rather than after the full LLM completion buffers up).
// ---------------------------------------------------------------

pub(crate) type StreamReader = std::io::BufReader<Box<dyn std::io::Read + Send + Sync>>;

static STREAM_REGISTRY: parking_lot::Mutex<
    Option<rustc_hash::FxHashMap<i64, std::sync::Arc<parking_lot::Mutex<StreamReader>>>>,
> = parking_lot::Mutex::new(None);
static NEXT_STREAM_HANDLE: AtomicI64 = AtomicI64::new(1);

pub(crate) fn stream_registry_register(reader: StreamReader) -> i64 {
    let handle = NEXT_STREAM_HANDLE.fetch_add(1, Ordering::SeqCst);
    let mut guard = STREAM_REGISTRY.lock();
    let map = guard.get_or_insert_with(rustc_hash::FxHashMap::default);
    map.insert(handle, std::sync::Arc::new(parking_lot::Mutex::new(reader)));
    handle
}

fn stream_registry_lookup(handle: i64) -> Option<std::sync::Arc<parking_lot::Mutex<StreamReader>>> {
    let guard = STREAM_REGISTRY.lock();
    guard.as_ref()?.get(&handle).cloned()
}

fn stream_registry_drop(handle: i64) {
    let mut guard = STREAM_REGISTRY.lock();
    if let Some(map) = guard.as_mut() {
        map.remove(&handle);
    }
}

/// Streams already claimed by a `Response::stream(...)` value and
/// waiting to be drained to a client by the server writer. Keyed by
/// the original registry handle; `stream_take_for_serve` is one-shot.
static PENDING_SERVE: parking_lot::Mutex<
    Option<rustc_hash::FxHashMap<i64, std::sync::Arc<parking_lot::Mutex<StreamReader>>>>,
> = parking_lot::Mutex::new(None);

/// Moves `handle` from the client registry into the pending-serve
/// registry. After this, `next_line` / `next_chunk` on the same
/// `ResponseStream` return `None` - the stream now belongs to the
/// response. No-op when the handle was already consumed. Mirrors the
/// interp tier's `stream_consume_for_response` exactly.
pub(crate) fn stream_consume_for_response(handle: i64) {
    let taken = {
        let mut guard = STREAM_REGISTRY.lock();
        guard.as_mut().and_then(|map| map.remove(&handle))
    };
    if let Some(arc) = taken {
        let mut pending = PENDING_SERVE.lock();
        pending
            .get_or_insert_with(rustc_hash::FxHashMap::default)
            .insert(handle, arc);
    }
}

/// Takes the pending stream for `handle` - one-shot, so serving the
/// same streamed response twice drains an empty body the second time.
pub(crate) fn stream_take_for_serve(
    handle: i64,
) -> Option<std::sync::Arc<parking_lot::Mutex<StreamReader>>> {
    let mut pending = PENDING_SERVE.lock();
    pending.as_mut()?.remove(&handle)
}

/// Builds a 3-slot ResponseStream blob `[__handle, status,
/// content_type]`. Field order matches `stdlib_struct_shapes`.
/// Box-allocated so the pointer outlives any LLVM
/// `arena_save`/`arena_restore` window the caller's compiled code
/// emits - see fix_architecture_ownership.md Stage 4.
pub(crate) fn alloc_response_stream_blob_public(
    handle: i64,
    status: i64,
    content_type: &str,
) -> *mut i64 {
    alloc_response_stream_blob(handle, status, content_type)
}

fn alloc_response_stream_blob(handle: i64, status: i64, content_type: &str) -> *mut i64 {
    let ct_cs = alloc_cstring(content_type.as_bytes()) as i64;
    Box::into_raw(Box::new([handle, status, ct_cs])).cast::<i64>()
}

fn err_result_with_msg(msg: &str) -> i128 {
    let err = crate::c_abi::errors::error_new_from_bytes(msg.as_bytes());
    gos_rt_result_new(1, err as i64)
}

/// Method whitelist mirroring `gossamer_std::http::Method::parse`
/// (the runtime crate cannot depend on gossamer-std, so the
/// case-insensitive set is replicated here).
fn validate_http_method(method: &str) -> Option<String> {
    let upper = method.to_ascii_uppercase();
    match upper.as_str() {
        "GET" | "POST" | "PUT" | "DELETE" | "PATCH" | "HEAD" | "OPTIONS" => Some(upper),
        _ => None,
    }
}

/// Builds a fresh ureq engine from a client config. Settings mirror
/// `gossamer_std::http::Client::new()` defaults (global timeout, 10
/// redirects, `gossamer/{version}` UA, non-2xx are Ok responses -
/// matching the interp tier's `http_status_as_error(false)`), plus the
/// configured proxy. An agent owns a connection pool and a cookie jar,
/// both shared across its clones, so one is built per client (and once
/// for the free functions) and reused for every request that client
/// makes; a client without a cookie jar empties the jar before each
/// request instead of building another engine.
fn build_agent(config: &ClientConfig) -> ureq::Agent {
    // Redirect semantics (ureq 3, will_error left at its default):
    // `max_redirects(0)` never follows and returns 3xx raw; exceeding
    // a non-zero budget is a "too many redirects" transport error -
    // matching `gossamer_std::http::ClientBuilder`.
    let mut cfg = ureq::config::Config::builder()
        .http_status_as_error(false)
        .timeout_global(Some(std::time::Duration::from_millis(config.timeout_ms)))
        .max_redirects(config.max_redirects)
        .user_agent(concat!("gossamer/", env!("CARGO_PKG_VERSION")))
        .tls_config(crate::tls_provider::ureq_tls_builder().build());
    if let Some(proxy_url) = &config.proxy {
        // A malformed proxy URL drops to a direct connection rather
        // than panicking; the interp tier surfaces the parse error at
        // build time, but the request path stays infallible here.
        if let Ok(proxy) = ureq::Proxy::new(proxy_url) {
            cfg = cfg.proxy(Some(proxy));
        }
    }
    cfg.build().new_agent()
}

/// The engine every free-function request runs on.
///
/// One agent for the process is one connection pool: a second request
/// to a host it already reached rides the connection the first opened
/// instead of paying another TCP (and TLS) handshake, which is what the
/// interp tier's native client does and what an idle keep-alive
/// connection is for. Opening a fresh connection per request also
/// consumes an ephemeral port per request, and a host that cannot
/// assign one refuses the connect outright.
///
/// The free functions carry no cookie jar, so the jar is emptied before
/// the request is built: nothing a previous response stored is ever
/// sent.
fn default_agent() -> ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    let agent = AGENT
        .get_or_init(|| build_agent(&ClientConfig::DEFAULT))
        .clone();
    agent.cookie_jar_lock().clear();
    agent
}

/// The agent a client request runs on: the client's own persistent
/// engine, so its connection pool, proxy, redirect and timeout policy
/// apply. A client without a cookie jar starts each request from an
/// empty one, which keeps `Set-Cookie` from carrying across requests
/// while still reusing the connection. A null client gets the
/// default-policy agent.
///
/// # Safety
///
/// `client` is null or a live HTTP client.
unsafe fn client_agent(client: *const GosHttpClient) -> ureq::Agent {
    if client.is_null() {
        return default_agent();
    }
    // SAFETY: `client` is non-null (checked above), and this `unsafe fn`'s caller passes a live
    // `GosHttpClient`.
    let c = unsafe { &*client };
    let agent = c.agent.clone();
    if !c.config.cookie_jar {
        agent.cookie_jar_lock().clear();
    }
    agent
}

/// Upper bound on a buffered response body (post-inflate) for the
/// compiled HTTP client. Matches the interp native client's
/// `max_body_bytes` default (gossamer-std/src/http_native_client.rs) so
/// both tiers reject the same decompression-bomb / oversized-response
/// shape.
const MAX_RESPONSE_BODY_BYTES: u64 = 32 * 1024 * 1024;
/// Reads at most `cap` bytes from `reader`, erroring rather than
/// truncating when the stream would exceed it. Reading one byte past
/// the cap distinguishes "exactly at cap" from "over cap".
fn read_body_capped(reader: impl std::io::Read, cap: u64) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut buf: Vec<u8> = Vec::new();
    let mut limited = reader.take(cap + 1);
    limited
        .read_to_end(&mut buf)
        .map_err(|e| format!("http: io: {e}"))?;
    if buf.len() as u64 > cap {
        return Err(format!("http: response body exceeds {cap}-byte cap"));
    }
    Ok(buf)
}

/// Runs a buffered request on `agent` and lifts the response into a
/// fully populated `GosHttpResponse` (status, body, headers,
/// body_bytes, content_type, stream_handle = -1). Shared by every
/// buffered client entry point.
fn http_response_with_agent(
    label: &str,
    method: &str,
    url: &str,
    body: Vec<u8>,
    header_pairs: &[(String, String)],
    agent: &ureq::Agent,
) -> Result<*mut GosHttpResponse, String> {
    let label = label.to_string();
    let method = method.to_string();
    let url = url.to_string();
    let headers = header_pairs.to_vec();
    let agent = agent.clone();
    let response = crate::sched_global::run_blocking("http-client", move || {
        run_buffered_request(&label, &method, &url, body, &headers, &agent)
    })??;
    Ok(crate::c_abi::http_client::response_handle(
        GosHttpResponse {
            status: response.status,
            body: ResponseText::pending(),
            headers: response.headers,
            body_bytes: Some(response.body),
            content_type: response.content_type.into(),
            stream_handle: -1,
        },
    ))
}

/// Owned wire response transferred back from a scheduler blocking worker.
/// Keeping it free of raw runtime pointers makes the handoff `Send` and keeps
/// allocation ownership on the parked caller's coroutine.
struct BufferedResponse {
    status: i64,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    content_type: String,
}

fn run_buffered_request(
    label: &str,
    method: &str,
    url: &str,
    body: Vec<u8>,
    header_pairs: &[(String, String)],
    agent: &ureq::Agent,
) -> Result<BufferedResponse, String> {
    let Some(method_upper) = validate_http_method(method) else {
        return Err(format!("{label}: unknown method `{method}`"));
    };
    // Error strings mirror `gossamer_std::http::ClientError`'s
    // Display ("http: transport: ..." / "http: io: ...") so the
    // interp tier and the compiled tiers report byte-identical
    // failure messages for the same failure class.
    let mut builder = ureq::http::Request::builder()
        .method(method_upper.as_str())
        .uri(url);
    for (k, v) in header_pairs {
        builder = builder.header(k.as_str(), v.as_str());
    }
    let request = builder
        .body(body)
        .map_err(|e| format!("http: transport: {e}"))?;
    let resp = agent
        .run(request)
        .map_err(|error| format!("http: transport: {error}"))?;
    let status = i64::from(resp.status().as_u16());
    let mut hdrs: Vec<(String, String)> = Vec::new();
    for (name, value) in resp.headers() {
        // Lifted header names are lowercase on every tier: the interp
        // client lifts from the lowercase-keyed `Headers` map, and the
        // `http` crate already normalizes - the explicit lowercase
        // keeps the invariant local rather than inherited.
        hdrs.push((
            name.as_str().to_ascii_lowercase(),
            value.to_str().unwrap_or("").to_string(),
        ));
    }
    // gzip auto-inflate is on, so the reader yields decompressed bytes;
    // capping it here bounds the post-inflate size and defeats a
    // "decompression bomb" that expands to gigabytes from a small
    // compressed payload.
    let body = read_body_capped(resp.into_body().into_reader(), MAX_RESPONSE_BODY_BYTES)?;
    // "text/plain" fallback matches the interp tier's `lift_response`
    // so `.content_type` agrees across tiers when the header is absent.
    let content_type = hdrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map_or_else(|| "text/plain".to_string(), |(_, v)| v.clone());
    Ok(BufferedResponse {
        status,
        body,
        headers: hdrs,
        content_type,
    })
}

/// Packs the shared engine's result into the i128 `Result<Response,
/// errors::Error>` convention used by the free-function shims.
fn http_request_buffered(
    label: &str,
    method: &str,
    url: &str,
    body: Vec<u8>,
    header_pairs: &[(String, String)],
    agent: &ureq::Agent,
) -> i128 {
    match http_response_with_agent(label, method, url, body, header_pairs, agent) {
        Ok(resp) => gos_rt_result_new(0, resp as i64),
        Err(msg) => err_result_with_msg(&msg),
    }
}

/// `http::request(method, url, body, headers) -> Result<Response, errors::Error>`.
/// Buffered full-method client entry for the compiled tiers. `body`
/// is the request body c-string (null or empty = no body); `headers`
/// is a `Vec<(String, String)>` of 16-byte tuple slots. Ok payload is
/// a `*mut GosHttpResponse` so field access routes through the
/// existing `gos_rt_http_response_*` dispatch.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_request(
    method: *const c_char,
    url: *const c_char,
    body: *const c_char,
    headers: *mut GosVec,
) -> i128 {
    ffi_entry!({
        let method_str = if method.is_null() {
            String::new()
        } else {
            // SAFETY: `method` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(method) }
        };
        let url_str = if url.is_null() {
            return err_result_with_msg("http::request: url is null");
        } else {
            // SAFETY: `url` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(url) }
        };
        let body_bytes = if body.is_null() {
            Vec::new()
        } else {
            // SAFETY: `body` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_bytes(body) }.to_vec()
        };
        // SAFETY: `headers` is this shim's argument, as `decode_header_tuple_vec` requires (C-ABI
        // contract).
        let header_pairs = unsafe { decode_header_tuple_vec(headers) };
        http_request_buffered(
            "http::request",
            &method_str,
            &url_str,
            body_bytes,
            &header_pairs,
            &default_agent(),
        )
    })
}

/// `http::request_bytes(method, url, body: [u8], headers) -> Result<Response, errors::Error>`.
/// Binary-body sibling of `gos_rt_http_request`: `body` is a byte
/// `GosVec` (null or empty = no body) so upload payloads with NULs
/// or non-UTF-8 bytes survive intact.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_request_bytes(
    method: *const c_char,
    url: *const c_char,
    body: *const crate::c_abi::vec::GosVec,
    headers: *mut GosVec,
) -> i128 {
    ffi_entry!({
        let method_str = if method.is_null() {
            String::new()
        } else {
            // SAFETY: `method` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(method) }
        };
        let url_str = if url.is_null() {
            return err_result_with_msg("http::request_bytes: url is null");
        } else {
            // SAFETY: `url` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(url) }
        };
        // SAFETY: `body` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `vec_bytes` accepts.
        let body_bytes = unsafe { crate::c_abi::vec::vec_bytes(body) };
        // SAFETY: `headers` is this shim's argument, as `decode_header_tuple_vec` requires (C-ABI
        // contract).
        let header_pairs = unsafe { decode_header_tuple_vec(headers) };
        http_request_buffered(
            "http::request_bytes",
            &method_str,
            &url_str,
            body_bytes,
            &header_pairs,
            &default_agent(),
        )
    })
}

/// `Client::request(method, url, body, headers) -> Result<Response, errors::Error>`.
/// Same semantics and error strings as the free `gos_rt_http_request`
/// except the receiver's configured redirect/timeout policy is
/// honored: `max_redirects(0)` returns 3xx raw, exceeding a non-zero
/// budget is a "too many redirects" transport error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_client_request(
    client: *const GosHttpClient,
    method: *const c_char,
    url: *const c_char,
    body: *const c_char,
    headers: *mut GosVec,
) -> i128 {
    ffi_entry!({
        let method_str = if method.is_null() {
            String::new()
        } else {
            // SAFETY: `method` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(method) }
        };
        let url_str = if url.is_null() {
            return err_result_with_msg("Client::request: url is null");
        } else {
            // SAFETY: `url` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(url) }
        };
        let body_bytes = if body.is_null() {
            Vec::new()
        } else {
            // SAFETY: `body` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_bytes(body) }.to_vec()
        };
        // SAFETY: `headers` is this shim's argument, as `decode_header_tuple_vec` requires (C-ABI
        // contract).
        let header_pairs = unsafe { decode_header_tuple_vec(headers) };
        http_request_buffered(
            "Client::request",
            &method_str,
            &url_str,
            body_bytes,
            &header_pairs,
            // SAFETY: `client` is this shim's argument, as `client_agent` requires (C-ABI
            // contract).
            &unsafe { client_agent(client) },
        )
    })
}

/// `Client::request_bytes(method, url, body: [u8], headers) -> Result<Response, errors::Error>`.
/// Binary-body sibling of `gos_rt_http_client_request`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_client_request_bytes(
    client: *const GosHttpClient,
    method: *const c_char,
    url: *const c_char,
    body: *const crate::c_abi::vec::GosVec,
    headers: *mut GosVec,
) -> i128 {
    ffi_entry!({
        let method_str = if method.is_null() {
            String::new()
        } else {
            // SAFETY: `method` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(method) }
        };
        let url_str = if url.is_null() {
            return err_result_with_msg("Client::request_bytes: url is null");
        } else {
            // SAFETY: `url` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(url) }
        };
        // SAFETY: `body` is this shim's argument, live for the call (C-ABI contract) or null,
        // which `vec_bytes` accepts.
        let body_bytes = unsafe { crate::c_abi::vec::vec_bytes(body) };
        // SAFETY: `headers` is this shim's argument, as `decode_header_tuple_vec` requires (C-ABI
        // contract).
        let header_pairs = unsafe { decode_header_tuple_vec(headers) };
        http_request_buffered(
            "Client::request_bytes",
            &method_str,
            &url_str,
            body_bytes,
            &header_pairs,
            // SAFETY: `client` is this shim's argument, as `client_agent` requires (C-ABI
            // contract).
            &unsafe { client_agent(client) },
        )
    })
}

/// `http::get(url, headers) -> Result<http::Response, errors::Error>`.
/// One-shot GET. Ok payload is a `*mut GosHttpResponse` so field
/// access (`r.status`, `r.body`) routes through the existing
/// `gos_rt_http_response_*` dispatch.
///
/// # Safety
///
/// `url` is null or a live string body.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_get(url: *const c_char, headers: *mut GosVec) -> i128 {
    ffi_entry!({
        let url_str = if url.is_null() {
            return err_result_with_msg("http::get: url is null");
        } else {
            // SAFETY: `url` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(url) }
        };
        // SAFETY: `headers` is this shim's argument, as `decode_header_tuple_vec` requires (C-ABI
        // contract).
        let header_pairs = unsafe { decode_header_tuple_vec(headers) };
        http_request_buffered(
            "http::get",
            "GET",
            &url_str,
            Vec::new(),
            &header_pairs,
            &default_agent(),
        )
    })
}

/// One-shot bodyless verb (`HEAD` / `OPTIONS`) shim. `url` + `headers`
/// match `gos_rt_http_get`; `method`/`label` select the verb.
///
/// # Safety
///
/// `url` is null or a live string body.
unsafe fn http_verb_no_body(
    method: &str,
    label: &str,
    url: *const c_char,
    headers: *mut GosVec,
) -> i128 {
    let url_str = if url.is_null() {
        return err_result_with_msg(&format!("{label}: url is null"));
    } else {
        // SAFETY: this `unsafe fn`'s caller passes `url` live; non-null, checked above.
        unsafe { crate::c_abi::gos_str_arg_string(url) }
    };
    // SAFETY: this function's contract covers `headers`, as `decode_header_tuple_vec` requires.
    let header_pairs = unsafe { decode_header_tuple_vec(headers) };
    http_request_buffered(
        label,
        method,
        &url_str,
        Vec::new(),
        &header_pairs,
        &default_agent(),
    )
}

/// One-shot body verb (`POST` / `PUT`) shim. `body` is the request
/// body c-string, `content_type` becomes the `Content-Type` header.
///
/// # Safety
///
/// `url`, `body`, and `content_type` are each null or a live string body.
unsafe fn http_verb_body(
    method: &str,
    label: &str,
    url: *const c_char,
    body: *const c_char,
    content_type: *const c_char,
) -> i128 {
    let url_str = if url.is_null() {
        return err_result_with_msg(&format!("{label}: url is null"));
    } else {
        // SAFETY: this `unsafe fn`'s caller passes `url` live; non-null, checked above.
        unsafe { crate::c_abi::gos_str_arg_string(url) }
    };
    let body_bytes = if body.is_null() {
        Vec::new()
    } else {
        // SAFETY: this `unsafe fn`'s caller passes `body` live or null, which `gos_str_arg_bytes`
        // accepts.
        unsafe { crate::c_abi::gos_str_arg_bytes(body) }.to_vec()
    };
    let ct = if content_type.is_null() {
        String::new()
    } else {
        // SAFETY: this `unsafe fn`'s caller passes `content_type` live or null, which
        // `gos_str_arg_string` accepts.
        unsafe { crate::c_abi::gos_str_arg_string(content_type) }
    };
    let header_pairs = vec![("Content-Type".to_string(), ct)];
    http_request_buffered(
        label,
        method,
        &url_str,
        body_bytes,
        &header_pairs,
        &default_agent(),
    )
}

/// `http::head(url, headers) -> Result<http::Response, errors::Error>`.
///
/// # Safety
///
/// `url` is null or a live string body, and `headers` is null or a live `Vec`
/// of header pairs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_head(url: *const c_char, headers: *mut GosVec) -> i128 {
    ffi_entry!({
        // SAFETY: `url` and `headers` are this shim's arguments, each null or live (C-ABI
        // contract).
        unsafe { http_verb_no_body("HEAD", "http::head", url, headers) }
    })
}

/// `http::options(url, headers) -> Result<http::Response, errors::Error>`.
///
/// # Safety
///
/// `url` is null or a live string body, and `headers` is null or a live `Vec`
/// of header pairs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_options(url: *const c_char, headers: *mut GosVec) -> i128 {
    ffi_entry!({
        // SAFETY: `url` and `headers` are this shim's arguments, each null or live (C-ABI
        // contract).
        unsafe { http_verb_no_body("OPTIONS", "http::options", url, headers) }
    })
}

/// `http::post(url, body, content_type) -> Result<http::Response, errors::Error>`.
///
/// # Safety
///
/// `url`, `body`, and `content_type` are each null or a live string body.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_post(
    url: *const c_char,
    body: *const c_char,
    content_type: *const c_char,
) -> i128 {
    ffi_entry!({
        // SAFETY: `url`, `body`, and `content_type` are this shim's arguments, each null or live
        // (C-ABI contract).
        unsafe { http_verb_body("POST", "http::post", url, body, content_type) }
    })
}

/// `http::put(url, body, content_type) -> Result<http::Response, errors::Error>`.
///
/// # Safety
///
/// `url`, `body`, and `content_type` are each null or a live string body.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_put(
    url: *const c_char,
    body: *const c_char,
    content_type: *const c_char,
) -> i128 {
    ffi_entry!({
        // SAFETY: `url`, `body`, and `content_type` are this shim's arguments, each null or live
        // (C-ABI contract).
        unsafe { http_verb_body("PUT", "http::put", url, body, content_type) }
    })
}

/// `http::delete(url, body, headers) -> Result<http::Response, errors::Error>`.
/// `body` is the request body c-string (null or empty = no body);
/// `headers` is a `Vec<(String, String)>` of 16-byte tuple slots.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_delete(
    url: *const c_char,
    body: *const c_char,
    headers: *mut GosVec,
) -> i128 {
    ffi_entry!({
        let url_str = if url.is_null() {
            return err_result_with_msg("http::delete: url is null");
        } else {
            // SAFETY: `url` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(url) }
        };
        let body_bytes = if body.is_null() {
            Vec::new()
        } else {
            // SAFETY: `body` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_bytes(body) }.to_vec()
        };
        // SAFETY: `headers` is this shim's argument, as `decode_header_tuple_vec` requires (C-ABI
        // contract).
        let header_pairs = unsafe { decode_header_tuple_vec(headers) };
        http_request_buffered(
            "http::delete",
            "DELETE",
            &url_str,
            body_bytes,
            &header_pairs,
            &default_agent(),
        )
    })
}

/// `native_client::get(url) -> Result<Response, errors::Error>` -
/// one-shot GET with no extra headers (the bare `NativeClient` helper).
///
/// # Safety
///
/// `url` is null or a live string body.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_nc_get(url: *const c_char) -> i128 {
    ffi_entry!({
        // SAFETY: `url` is this shim's argument, null or a live string body (C-ABI contract).
        unsafe { http_verb_no_body("GET", "native_client::get", url, std::ptr::null_mut()) }
    })
}

/// `native_client::delete(url) -> Result<Response, errors::Error>` -
/// one-shot DELETE with no body and no extra headers.
///
/// # Safety
///
/// `url` is null or a live string body.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_nc_delete(url: *const c_char) -> i128 {
    ffi_entry!({
        // SAFETY: `url` is this shim's argument, null or a live string body (C-ABI contract).
        unsafe { http_verb_no_body("DELETE", "native_client::delete", url, std::ptr::null_mut()) }
    })
}

/// `application/octet-stream` when `content_type` is null/empty,
/// matching the interp `NativeClient` body-verb default.
///
/// # Safety
///
/// `content_type` is null or a live string body.
unsafe fn nc_content_type(content_type: *const c_char) -> String {
    let ct = if content_type.is_null() {
        String::new()
    } else {
        // SAFETY: this `unsafe fn`'s caller passes `content_type` live or null, which
        // `gos_str_arg_string` accepts.
        unsafe { crate::c_abi::gos_str_arg_string(content_type) }
    };
    if ct.is_empty() {
        "application/octet-stream".to_string()
    } else {
        ct
    }
}

/// `native_client::post(url, body, content_type) -> Result<Response, errors::Error>`.
///
/// # Safety
///
/// `url` and `body` are each null or a live string body.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_nc_post(
    url: *const c_char,
    body: *const c_char,
    content_type: *const c_char,
) -> i128 {
    ffi_entry!({
        let url_str = if url.is_null() {
            return err_result_with_msg("native_client::post: url is null");
        } else {
            // SAFETY: `url` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(url) }
        };
        let body_bytes = if body.is_null() {
            Vec::new()
        } else {
            // SAFETY: `body` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_bytes(body) }.to_vec()
        };
        // SAFETY: `content_type` is this shim's argument, as `nc_content_type` requires (C-ABI
        // contract).
        let header_pairs = vec![("Content-Type".to_string(), unsafe {
            nc_content_type(content_type)
        })];
        http_request_buffered(
            "native_client::post",
            "POST",
            &url_str,
            body_bytes,
            &header_pairs,
            &default_agent(),
        )
    })
}

/// `native_client::put(url, body, content_type) -> Result<Response, errors::Error>`.
///
/// # Safety
///
/// `url` and `body` are each null or a live string body.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_nc_put(
    url: *const c_char,
    body: *const c_char,
    content_type: *const c_char,
) -> i128 {
    ffi_entry!({
        let url_str = if url.is_null() {
            return err_result_with_msg("native_client::put: url is null");
        } else {
            // SAFETY: `url` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(url) }
        };
        let body_bytes = if body.is_null() {
            Vec::new()
        } else {
            // SAFETY: `body` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_bytes(body) }.to_vec()
        };
        // SAFETY: `content_type` is this shim's argument, as `nc_content_type` requires (C-ABI
        // contract).
        let header_pairs = vec![("Content-Type".to_string(), unsafe {
            nc_content_type(content_type)
        })];
        http_request_buffered(
            "native_client::put",
            "PUT",
            &url_str,
            body_bytes,
            &header_pairs,
            &default_agent(),
        )
    })
}

/// `proxy::forward(upstream_url, method, body) -> Result<Response, errors::Error>`.
/// One-shot upstream request: GET / DELETE ignore the body; POST / PUT
/// send it with `application/octet-stream`; unknown methods fall back to
/// GET. Mirrors the interp `proxy::forward` over a fresh `NativeClient`.
///
/// # Safety
///
/// `method`, `upstream_url`, and `body` are each null or a live string body.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_proxy_forward_url(
    upstream_url: *const c_char,
    method: *const c_char,
    body: *const c_char,
) -> i128 {
    ffi_entry!({
        let url_str = if upstream_url.is_null() {
            return err_result_with_msg("proxy::forward: url is null");
        } else {
            // SAFETY: `upstream_url` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(upstream_url) }
        };
        let method_str = if method.is_null() {
            "GET".to_string()
        } else {
            // SAFETY: `method` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(method) }
        };
        let body_bytes = if body.is_null() {
            Vec::new()
        } else {
            // SAFETY: `body` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_bytes(body) }.to_vec()
        };
        let agent = default_agent();
        match method_str.to_ascii_uppercase().as_str() {
            "POST" => http_request_buffered(
                "proxy::forward",
                "POST",
                &url_str,
                body_bytes,
                &[(
                    "Content-Type".to_string(),
                    "application/octet-stream".to_string(),
                )],
                &agent,
            ),
            "PUT" => http_request_buffered(
                "proxy::forward",
                "PUT",
                &url_str,
                body_bytes,
                &[(
                    "Content-Type".to_string(),
                    "application/octet-stream".to_string(),
                )],
                &agent,
            ),
            "DELETE" => http_request_buffered(
                "proxy::forward",
                "DELETE",
                &url_str,
                Vec::new(),
                &[],
                &agent,
            ),
            _ => http_request_buffered("proxy::forward", "GET", &url_str, Vec::new(), &[], &agent),
        }
    })
}

/// `http::stream(method, url, body, headers) -> Result<ResponseStream, errors::Error>`.
///
/// `headers` is a `Vec<(String, String)>` whose backing storage is
/// a tight array of 16-byte tuples `(*c_char, *c_char)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_stream(
    method: *const c_char,
    url: *const c_char,
    body: *const c_char,
    headers: *mut GosVec,
) -> i128 {
    ffi_entry!({
        let method_str = if method.is_null() {
            "GET".to_string()
        } else {
            // SAFETY: `method` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(method) }
        };
        let url_str = if url.is_null() {
            return err_result_with_msg("http::stream: url is null");
        } else {
            // SAFETY: `url` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(url) }
        };
        let body_str = if body.is_null() {
            String::new()
        } else {
            // SAFETY: `body` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(body) }
        };
        // SAFETY: `headers` is this shim's argument, as `decode_header_tuple_vec` requires (C-ABI
        // contract).
        let header_pairs = unsafe { decode_header_tuple_vec(headers) };

        // Build an agent with no read timeout - SSE / chunked
        // chat-completion bodies can have multi-second gaps between
        // tokens (askq's reasoning phase) and the default 30s read
        // timeout would tear the connection mid-stream.
        // http_status_as_error(false) so 4xx/5xx bodies are surfaced
        // to the caller as a live ResponseStream rather than dropped.
        let agent = ureq::config::Config::builder()
            .http_status_as_error(false)
            .timeout_connect(Some(std::time::Duration::from_secs(30)))
            .tls_config(crate::tls_provider::ureq_tls_builder().build())
            .build()
            .new_agent();
        let mut builder = ureq::http::Request::builder()
            .method(method_str.as_str())
            .uri(url_str.as_str());
        for (k, v) in &header_pairs {
            builder = builder.header(k.as_str(), v.as_str());
        }
        let body_bytes = if body_str.is_empty() {
            Vec::new()
        } else {
            body_str.into_bytes()
        };
        let request = match builder.body(body_bytes) {
            Ok(r) => r,
            Err(e) => {
                return err_result_with_msg(&format!("http::stream: build request: {e}"));
            }
        };
        let resp =
            match crate::sched_global::run_blocking("http-stream", move || agent.run(request)) {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => return err_result_with_msg(&format!("http::stream: {e}")),
                Err(e) => return err_result_with_msg(&format!("http::stream: {e}")),
            };
        let status = i64::from(resp.status().as_u16());
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("text/plain")
            .to_string();
        let reader = std::io::BufReader::new(
            Box::new(resp.into_body().into_reader()) as Box<dyn std::io::Read + Send + Sync>
        );
        let handle = stream_registry_register(reader);
        let blob = alloc_response_stream_blob(handle, status, &content_type);
        if blob.is_null() {
            stream_registry_drop(handle);
            return err_result_with_msg("http::stream: arena alloc failed");
        }
        gos_rt_result_new(0, blob as i64)
    })
}

/// `ResponseStream::next_line() -> Option<String>`.
///
/// `rs` points at the 3-slot blob `[handle, status, content_type]`
/// returned by `gos_rt_http_stream`. Returns a `*mut GosResult`
/// shaped as `Option<String>` (disc 0 = Some, 1 = None). EOF or
/// I/O failure drops the stream from the registry and returns
/// None.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_stream_next_line(rs: *const i64) -> i128 {
    ffi_entry!({
        if rs.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `rs` is this shim's `i64` argument, non-null (checked above), live for the call
        // (C-ABI contract).
        let handle = unsafe { *rs };
        let Some(arc) = stream_registry_lookup(handle) else {
            return gos_rt_result_new(1, 0);
        };
        // The next line may wait on a goroutine of this program writing it,
        // so the read runs off the scheduler's workers.
        let read_result = crate::sched_global::run_blocking("http-stream-line", move || {
            use std::io::BufRead;
            let mut buf = String::new();
            arc.lock().read_line(&mut buf).map(|n| (n, buf))
        })
        .map_err(std::io::Error::other)
        .and_then(|read| read);
        match read_result {
            Ok((0, _)) => {
                stream_registry_drop(handle);
                gos_rt_result_new(1, 0)
            }
            Ok((_, mut buf)) => {
                if buf.ends_with('\n') {
                    buf.pop();
                    if buf.ends_with('\r') {
                        buf.pop();
                    }
                }
                let cs = alloc_cstring(buf.as_bytes()) as i64;
                gos_rt_result_new(0, cs)
            }
            Err(_) => {
                stream_registry_drop(handle);
                gos_rt_result_new(1, 0)
            }
        }
    })
}

/// `ResponseStream::next_chunk(max_bytes) -> Option<[u8]>`.
///
/// `rs` points at the 3-slot blob `[handle, status, content_type]`
/// returned by `gos_rt_http_stream`. Returns the packed-i128 Option
/// (disc 0 = Some, 1 = None); EOF or I/O failure drops the stream
/// from the registry and returns None.
///
/// Representation contract: the Some payload is a PACKED
/// `elem_bytes = 1` `GosVec` - one byte per element, matching
/// `gos_rt_http_response_raw_bytes`; every consumer op (indexing,
/// for-loop, len, hex::encode, …) is stride-aware. `max_bytes` is
/// clamped to 1..=1 MiB, mirroring the interp tier's
/// `StreamResponse::next_chunk`. Reads come from the same
/// registry `BufReader` as `next_line`, so interleaving line and
/// chunk reads on one stream stays coherent.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_http_stream_next_chunk(rs: *const i64, max_bytes: i64) -> i128 {
    ffi_entry!({
        if rs.is_null() {
            return gos_rt_result_new(1, 0);
        }
        // SAFETY: `rs` is this shim's `i64` argument, non-null (checked above), live for the call
        // (C-ABI contract).
        let handle = unsafe { *rs };
        let Some(arc) = stream_registry_lookup(handle) else {
            return gos_rt_result_new(1, 0);
        };
        let cap = usize::try_from(max_bytes.clamp(1, 1 << 20)).unwrap_or(1);
        // The next bytes may wait on a goroutine of this program writing
        // them, so the read runs off the scheduler's workers.
        let read_result = crate::sched_global::run_blocking("http-stream-chunk", move || {
            use std::io::Read;
            let mut buf = vec![0u8; cap];
            arc.lock().read(&mut buf).map(|n| (n, buf))
        })
        .map_err(std::io::Error::other)
        .and_then(|read| read);
        match read_result {
            Ok((0, _)) => {
                stream_registry_drop(handle);
                gos_rt_result_new(1, 0)
            }
            Ok((n, buf)) => {
                let v = crate::c_abi::vec::gos_rt_vec_with_capacity(1, n as i64);
                if !v.is_null() {
                    // SAFETY: `v` is non-null (checked above), the fresh vec made above.
                    let vec_ref = unsafe { &mut *v };
                    if !vec_ref.ptr.is_null() {
                        // SAFETY: the fresh buffer is non-null (checked above) with capacity for
                        // `n` bytes, and `buf` holds `n` read bytes.
                        unsafe {
                            std::ptr::copy_nonoverlapping(buf.as_ptr(), vec_ref.ptr.as_ptr(), n);
                        }
                        vec_ref.len = n as i64;
                    }
                }
                gos_rt_result_new(0, v as i64)
            }
            Err(_) => {
                stream_registry_drop(handle);
                gos_rt_result_new(1, 0)
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;

    #[test]
    fn a_response_shares_its_body_with_other_goroutines_only_once_it_is_shared() {
        use crate::c_abi::string::{STR_SHARED, str_count_word};
        let body = alloc_cstring(b"a body of its own");
        // SAFETY: every string and response is used while a share of it is
        // held, and given back once.
        unsafe {
            let response = gos_rt_http_response_text_new(200, body);
            assert_eq!(str_count_word(body), 2);
            crate::c_abi::rc::gos_rt_rc_mark_shared(response.cast());
            assert_eq!(str_count_word(body), 2 | STR_SHARED);
            gos_rt_http_response_free(response);
            assert_eq!(str_count_word(body), 1 | STR_SHARED);
            crate::c_abi::string::gos_rt_str_free(body);
        }
    }

    #[test]
    fn the_cached_path_is_counted_for_the_slot_and_each_reader() {
        let slot = PathText::default();
        let first = slot.share(b"/a/b", false);
        let again = slot.share(b"/a/b", false);
        assert_eq!(first, again);
        // SAFETY: `first` is the live string the slot keeps.
        let word = unsafe { crate::c_abi::string::str_count_word(first) };
        assert_eq!(word, 3);
        let other = slot.share(b"/a/b", true);
        assert_ne!(
            other, first,
            "a shared request's reader gets a string of its own"
        );
        // SAFETY: the reader's own string, given back once.
        unsafe { crate::c_abi::string::gos_rt_str_free_typed(other) };
        // SAFETY: the two readers' references, each given back once.
        unsafe {
            crate::c_abi::string::gos_rt_str_free_typed(first);
            crate::c_abi::string::gos_rt_str_free_typed(again);
        }
        // SAFETY: as above; the slot still holds its own reference.
        let word = unsafe { crate::c_abi::string::str_count_word(first) };
        assert_eq!(word, 1);
        slot.clear();
    }

    #[test]
    fn a_request_target_path_drops_the_scheme_and_host() {
        assert_eq!(request_target_path("/a/b?c=1"), b"/a/b?c=1");
        assert_eq!(request_target_path("http://h:80/a?b"), b"/a?b");
        assert_eq!(request_target_path("https://h"), b"/");
        assert_eq!(request_target_path("*"), b"*");
    }

    #[test]
    fn response_body_over_cap_is_rejected() {
        // An endless (decompressed) stream must be refused, not slurped.
        let bomb = std::io::repeat(0xABu8);
        let err = read_body_capped(bomb, 1024).unwrap_err();
        assert!(err.contains("exceeds"), "got: {err}");
    }

    #[test]
    fn response_body_within_cap_is_returned() {
        let ok = std::io::Cursor::new(vec![0u8; 512]);
        let body = read_body_capped(ok, 1024).unwrap();
        assert_eq!(body.len(), 512);
    }

    #[test]
    fn response_body_exactly_at_cap_is_returned() {
        let ok = std::io::Cursor::new(vec![0u8; 1024]);
        let body = read_body_capped(ok, 1024).unwrap();
        assert_eq!(body.len(), 1024);
    }

    #[test]
    fn response_headers_materialises_tuple_vec_of_cstring_pairs() {
        let resp = response_handle(GosHttpResponse {
            status: 200,
            body: ResponseText::new(alloc_cstring(b"ok")),
            headers: vec![
                ("content-type".to_string(), "text/plain".to_string()),
                ("x-request-id".to_string(), "abc123".to_string()),
            ],
            body_bytes: None,
            content_type: "text/plain".into(),
            stream_handle: -1,
        });
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let v = unsafe { gos_rt_http_response_headers(resp) };
        assert!(!v.is_null());
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let vec_ref = unsafe { &*v };
        assert_eq!(vec_ref.len, 2);
        assert_eq!(vec_ref.elem_bytes, 16);
        // The vec owns the slot strings (AGGR_OWNED slot-children
        // layout); reads below are borrows and `gos_rt_vec_free`
        // reclaims every slot string.
        assert_eq!(
            vec_ref.elem_kind,
            crate::c_abi::vec::vec_elem_kind::AGGR_OWNED
        );
        let expected = [("content-type", "text/plain"), ("x-request-id", "abc123")];
        for (i, (name, value)) in expected.iter().enumerate() {
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            let slot = unsafe { vec_ref.ptr.add(i * 16) };
            // Slots hold cstring pointers exposed as integers by the
            // flat-slot ABI; recover provenance before use.
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            let name_ptr = unsafe { crate::c_abi::vec::slot_read_word(slot) }.cast::<c_char>();
            let value_ptr =
                // SAFETY: every pointer argument is a value this test built above and still holds
                // live; a null one is accepted by the callee.
                unsafe { crate::c_abi::vec::slot_read_word(slot.add(8)) }.cast::<c_char>();
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            let got_name = unsafe { CStr::from_ptr(name_ptr) }.to_str().unwrap();
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            let got_value = unsafe { CStr::from_ptr(value_ptr) }.to_str().unwrap();
            assert_eq!(got_name, *name);
            assert_eq!(got_value, *value);
        }
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::map::gos_rt_vec_free(v) };
        // SAFETY: `resp` is a live response this test holds the one share of.
        unsafe { gos_rt_http_response_free(resp) };
    }

    #[test]
    fn response_headers_on_null_response_returns_empty_vec() {
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let v = unsafe { gos_rt_http_response_headers(std::ptr::null()) };
        assert!(!v.is_null());
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        assert_eq!(unsafe { (*v).len }, 0);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::map::gos_rt_vec_free(v) };
    }

    #[test]
    fn request_raw_body_returns_h2_direct_body_verbatim() {
        let payload = [0x68u8, 0xFF, 0x00, 0x69];
        let req = GosHttpRequest::for_h2(
            "POST".to_string(),
            "/upload".to_string(),
            &[],
            payload.to_vec(),
        );
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let v = unsafe { gos_rt_http_request_raw_body(std::ptr::from_ref(&req)) };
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
        unsafe { crate::c_abi::map::gos_rt_vec_free(v) };
    }

    #[test]
    fn request_raw_body_on_null_request_returns_empty_vec() {
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let v = unsafe { gos_rt_http_request_raw_body(std::ptr::null()) };
        assert!(!v.is_null());
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        assert_eq!(unsafe { (*v).len }, 0);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::map::gos_rt_vec_free(v) };
    }

    #[test]
    fn request_headers_returns_owned_tuple_vec() {
        let req = GosHttpRequest {
            method: "GET".to_string(),
            url: "/".to_string(),
            path_text: PathText::default(),
            headers: [
                ("accept".to_string(), "*/*".to_string()),
                ("x-token".to_string(), "t1".to_string()),
            ][..]
                .into(),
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
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let v = unsafe { gos_rt_http_request_headers(std::ptr::from_ref(&req)) };
        assert!(!v.is_null());
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let vec_ref = unsafe { &*v };
        assert_eq!(vec_ref.len, 2);
        assert_eq!(vec_ref.elem_bytes, 16);
        assert_eq!(
            vec_ref.elem_kind,
            crate::c_abi::vec::vec_elem_kind::AGGR_OWNED
        );
        let expected = [("accept", "*/*"), ("x-token", "t1")];
        for (i, (name, value)) in expected.iter().enumerate() {
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            let slot = unsafe { vec_ref.ptr.add(i * 16) };
            // Slots hold cstring pointers exposed as integers by the
            // flat-slot ABI; recover provenance before use.
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            let name_ptr = unsafe { crate::c_abi::vec::slot_read_word(slot) }.cast::<c_char>();
            let value_ptr =
                // SAFETY: every pointer argument is a value this test built above and still holds
                // live; a null one is accepted by the callee.
                unsafe { crate::c_abi::vec::slot_read_word(slot.add(8)) }.cast::<c_char>();
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            assert_eq!(unsafe { CStr::from_ptr(name_ptr) }.to_str().unwrap(), *name);
            assert_eq!(
                // SAFETY: every pointer argument is a value this test built above and still holds
                // live; a null one is accepted by the callee.
                unsafe { CStr::from_ptr(value_ptr) }.to_str().unwrap(),
                *value
            );
        }
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::map::gos_rt_vec_free(v) };
    }

    #[test]
    fn request_headers_on_null_request_returns_empty_vec() {
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let v = unsafe { gos_rt_http_request_headers(std::ptr::null()) };
        assert!(!v.is_null());
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        assert_eq!(unsafe { (*v).len }, 0);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::map::gos_rt_vec_free(v) };
    }

    #[test]
    fn request_path_strips_query_component() {
        let mk = |url: &str| GosHttpRequest {
            method: "GET".to_string(),
            url: url.to_string(),
            path_text: PathText::default(),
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
        let cases = [
            ("/a?x=1", "/a"),
            ("/a", "/a"),
            ("http://h.example/a/b?x=1&y=2", "/a/b"),
            ("/", "/"),
        ];
        for (url, want) in cases {
            // A request is a counted value, as compiled code builds one.
            let req = request_handle(mk(url));
            // SAFETY: `req` is the live counted request built above.
            let p = unsafe { gos_rt_http_request_path(req) };
            assert_eq!(
                // SAFETY: every pointer argument is a value this test built above and still holds
                // live; a null one is accepted by the callee.
                unsafe { CStr::from_ptr(p) }.to_str().unwrap(),
                want,
                "path of {url}"
            );
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe { crate::c_abi::string::gos_rt_str_free(p) };
            // SAFETY: the test holds the request's one share.
            unsafe { crate::c_abi::rc::gos_rt_rc_release(req.cast()) };
        }
    }

    /// Serves one canned HTTP/1.1 response on a loopback listener and
    /// returns `(url, join_handle)`; the handle yields the raw request
    /// bytes the server received (headers + body).
    fn spawn_one_shot_server(
        status_line: &str,
        response_headers: &str,
        response_body: &[u8],
    ) -> (String, std::thread::JoinHandle<Vec<u8>>) {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let status_line = status_line.to_string();
        let response_headers = response_headers.to_string();
        let response_body = response_body.to_vec();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request: Vec<u8> = Vec::new();
            let mut buf = [0u8; 1024];
            let body_len = loop {
                let n = stream.read(&mut buf).unwrap();
                request.extend_from_slice(&buf[..n]);
                if let Some(split) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&request[..split]).into_owned();
                    let content_length = head
                        .lines()
                        .find_map(|l| {
                            let (name, value) = l.split_once(':')?;
                            name.trim()
                                .eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    break split + 4 + content_length;
                }
            };
            while request.len() < body_len {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
            }
            let response = format!(
                "{status_line}\r\n{response_headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                response_body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            stream.write_all(&response_body).unwrap();
            request
        });
        (format!("http://{addr}/echo"), handle)
    }

    fn header_tuple_vec(pairs: &[(&str, &str)]) -> *mut GosVec {
        #[repr(C)]
        struct Pair {
            name: i64,
            value: i64,
        }
        let v = crate::c_abi::vec::gos_rt_vec_with_capacity(16, pairs.len() as i64);
        for (name, value) in pairs {
            let entry = Pair {
                name: alloc_cstring(name.as_bytes()) as i64,
                value: alloc_cstring(value.as_bytes()) as i64,
            };
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe {
                crate::c_abi::vec::gos_rt_vec_push(v, std::ptr::addr_of!(entry).cast::<u8>());
            }
        }
        v
    }

    fn free_header_tuple_vec(v: *mut GosVec) {
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let vec_ref = unsafe { &*v };
        for i in 0..vec_ref.len as usize {
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            let slot = unsafe { vec_ref.ptr.add(i * 16) };
            // Slots hold cstring pointers exposed as integers by the
            // flat-slot ABI; recover provenance before use.
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            let name_ptr = unsafe { crate::c_abi::vec::slot_read_word(slot) }.cast::<c_char>();
            let value_ptr =
                // SAFETY: every pointer argument is a value this test built above and still holds
                // live; a null one is accepted by the callee.
                unsafe { crate::c_abi::vec::slot_read_word(slot.add(8)) }.cast::<c_char>();
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe {
                crate::c_abi::string::gos_rt_str_free(name_ptr);
                crate::c_abi::string::gos_rt_str_free(value_ptr);
            }
        }
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::map::gos_rt_vec_free(v) };
    }

    fn free_response(resp: *mut GosHttpResponse) {
        // SAFETY: `resp` is a live response this test holds the one share of.
        unsafe { gos_rt_http_response_free(resp) };
    }

    /// Opens a stream against a one-shot server and returns the
    /// ResponseStream blob pointer (slot 0 = registry handle).
    fn open_stream(url: &str) -> *mut i64 {
        let method = crate::c_abi::string::test_gos_str("GET");
        let url_cs = crate::c_abi::string::test_gos_str(url);
        let body = crate::c_abi::string::test_gos_str("");
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let packed = unsafe { gos_rt_http_stream(method, url_cs, body, std::ptr::null_mut()) };
        assert_eq!(gos_rt_result_disc(packed), 0, "stream open must succeed");
        let blob = gos_rt_result_payload(packed) as *mut i64;
        assert!(!blob.is_null());
        blob
    }

    fn next_chunk_bytes(blob: *const i64, max: i64) -> Option<Vec<u8>> {
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let packed = unsafe { gos_rt_http_stream_next_chunk(blob, max) };
        if gos_rt_result_disc(packed) != 0 {
            return None;
        }
        let v = gos_rt_result_payload(packed) as *mut GosVec;
        assert!(!v.is_null());
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let vec_ref = unsafe { &*v };
        assert_eq!(
            vec_ref.elem_bytes, 1,
            "next_chunk payload must be the packed elem_bytes=1 byte-vec shape"
        );
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let out = unsafe {
            std::slice::from_raw_parts(vec_ref.ptr.as_ptr(), vec_ref.len as usize).to_vec()
        };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::map::gos_rt_vec_free(v) };
        Some(out)
    }

    /// A second request to a host the client already reached rides the
    /// connection the first one opened. Opening a fresh one per request
    /// pays another handshake and another ephemeral port, and a host with
    /// none to assign refuses the connect outright.
    #[test]
    #[cfg_attr(miri, ignore)] // network round-trip: Miri has no socket syscalls
    fn a_second_request_to_the_same_host_rides_the_first_connection() {
        use std::io::{BufRead, BufReader, Write};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&connections);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                counter.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    let mut writer = stream.try_clone().expect("clone the accepted stream");
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    // Every request head ends at a blank line and carries
                    // no body, so one answer per blank line serves the
                    // whole connection.
                    loop {
                        line.clear();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        if line == "\r\n"
                            && writer
                                .write_all(
                                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok",
                                )
                                .is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });

        let url = format!("http://{addr}/x");
        for _ in 0..2 {
            let response =
                run_buffered_request("test", "GET", &url, Vec::new(), &[], &default_agent())
                    .expect("buffered response");
            assert_eq!(response.status, 200);
            assert_eq!(response.body, b"ok");
        }
        assert_eq!(
            connections.load(Ordering::SeqCst),
            1,
            "the second request opened another connection"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore)] // network round-trip: Miri has no socket syscalls
    fn buffered_response_lifts_mixed_case_header_names_lowercase() {
        let (url, server) = spawn_one_shot_server("HTTP/1.1 200 OK", "X-MiXeD-CaSe: v\r\n", b"ok");
        let resp = http_response_with_agent(
            "test",
            "GET",
            &url,
            Vec::new(),
            &[],
            &build_agent(&ClientConfig::DEFAULT),
        )
        .expect("buffered response");
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let resp_ref = unsafe { &*resp };
        assert!(
            resp_ref
                .headers
                .iter()
                .any(|(k, v)| k == "x-mixed-case" && v == "v"),
            "headers: {:?}",
            resp_ref.headers
        );
        assert!(
            resp_ref
                .headers
                .iter()
                .all(|(k, _)| *k == k.to_ascii_lowercase()),
            "every lifted name is lowercase: {:?}",
            resp_ref.headers
        );
        free_response(resp);
        let _ = server.join();
    }

    #[test]
    #[cfg_attr(miri, ignore)] // network round-trip: Miri has no socket syscalls
    fn stream_next_chunk_drains_body_in_max_byte_chunks_then_eof() {
        // 10 bytes with values above 0x7F to catch sign-extension /
        // stride bugs: "Aÿ™zABC" = 41 C3 BF E2 84 A2 7A 41 42 43.
        let body: &[u8] = &[0x41, 0xC3, 0xBF, 0xE2, 0x84, 0xA2, 0x7A, 0x41, 0x42, 0x43];
        let (url, server) = spawn_one_shot_server("HTTP/1.1 200 OK", "", body);
        let blob = open_stream(&url);
        assert_eq!(
            next_chunk_bytes(blob, 4).as_deref(),
            Some(&body[0..4]),
            "first chunk"
        );
        assert_eq!(
            next_chunk_bytes(blob, 4).as_deref(),
            Some(&body[4..8]),
            "second chunk"
        );
        assert_eq!(
            next_chunk_bytes(blob, 4).as_deref(),
            Some(&body[8..10]),
            "tail chunk"
        );
        assert_eq!(next_chunk_bytes(blob, 4), None, "EOF must be None");
        // EOF dropped the stream from the registry; further calls
        // keep returning None instead of erroring.
        assert_eq!(next_chunk_bytes(blob, 4), None);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::string::gos_rt_str_free((*blob.add(2)) as *mut c_char) };
        // SAFETY: the pointer is a box this test's constructor call answered, reclaimed once here
        // and not used again.
        drop(unsafe { Box::from_raw(blob.cast::<[i64; 3]>()) });
        server.join().unwrap();
    }

    #[test]
    #[cfg_attr(miri, ignore)] // network round-trip: Miri has no socket syscalls
    fn stream_next_chunk_interleaves_coherently_with_next_line() {
        let (url, server) = spawn_one_shot_server("HTTP/1.1 200 OK", "", b"alpha\nbeta!");
        let blob = open_stream(&url);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let packed = unsafe { gos_rt_http_stream_next_line(blob) };
        assert_eq!(gos_rt_result_disc(packed), 0);
        let line = gos_rt_result_payload(packed) as *mut c_char;
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        assert_eq!(unsafe { CStr::from_ptr(line) }.to_str().unwrap(), "alpha");
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::string::gos_rt_str_free(line) };
        assert_eq!(next_chunk_bytes(blob, 4).as_deref(), Some(&b"beta"[..]));
        assert_eq!(next_chunk_bytes(blob, 4).as_deref(), Some(&b"!"[..]));
        assert_eq!(next_chunk_bytes(blob, 4), None);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::string::gos_rt_str_free((*blob.add(2)) as *mut c_char) };
        // SAFETY: the pointer is a box this test's constructor call answered, reclaimed once here
        // and not used again.
        drop(unsafe { Box::from_raw(blob.cast::<[i64; 3]>()) });
        server.join().unwrap();
    }

    #[test]
    fn stream_next_chunk_on_null_or_stale_handle_returns_none() {
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let packed = unsafe { gos_rt_http_stream_next_chunk(std::ptr::null(), 4) };
        assert_eq!(gos_rt_result_disc(packed), 1);
        let stale = [-7i64, 200, 0];
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let packed = unsafe { gos_rt_http_stream_next_chunk(stale.as_ptr(), 4) };
        assert_eq!(gos_rt_result_disc(packed), 1);
    }

    #[test]
    #[cfg_attr(miri, ignore)] // network round-trip: Miri has no socket syscalls
    fn response_stream_new_consumes_handle_and_pending_serve_is_one_shot() {
        let (url, server) = spawn_one_shot_server("HTTP/1.1 200 OK", "", b"proxied body");
        let blob = open_stream(&url);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let handle = unsafe { *blob };
        let ct = crate::c_abi::string::test_gos_str("text/plain");
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let resp = unsafe { gos_rt_http_response_stream_new(200, ct, blob) };
        assert!(!resp.is_null());
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        assert_eq!(unsafe { (*resp).stream_handle }, handle);
        assert!(
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe { (*resp).body.as_ptr() }.is_null(),
            "streamed body has no c-string"
        );
        // Construction consumed the client registry entry: the
        // ResponseStream's own readers now yield None - identical to
        // the interp tier's consume semantics.
        assert_eq!(
            next_chunk_bytes(blob, 64),
            None,
            "next_chunk after Response::stream must be None"
        );
        // The pending-serve registry hands the live reader out once.
        let arc = stream_take_for_serve(handle).expect("pending stream present");
        let mut body = Vec::new();
        std::io::Read::read_to_end(&mut *arc.lock(), &mut body).unwrap();
        assert_eq!(body, b"proxied body");
        assert!(
            stream_take_for_serve(handle).is_none(),
            "a second serve of the same handle must drain nothing"
        );
        // SAFETY: the pointer is a box this test's constructor call answered, reclaimed once here
        // and not used again.
        unsafe { gos_rt_http_response_free(resp) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::string::gos_rt_str_free((*blob.add(2)) as *mut c_char) };
        // SAFETY: the pointer is a box this test's constructor call answered, reclaimed once here
        // and not used again.
        drop(unsafe { Box::from_raw(blob.cast::<[i64; 3]>()) });
        server.join().unwrap();
    }

    #[test]
    fn response_stream_new_on_null_or_stale_blob_yields_dead_handle() {
        let ct = crate::c_abi::string::test_gos_str("text/plain");
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let resp = unsafe { gos_rt_http_response_stream_new(200, ct, std::ptr::null()) };
        assert!(!resp.is_null());
        assert_eq!(
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe { (*resp).stream_handle },
            -1,
            "null blob marks buffered"
        );
        // SAFETY: the pointer is a box this test's constructor call answered, reclaimed once here
        // and not used again.
        unsafe { gos_rt_http_response_free(resp) };

        let stale = [-7i64, 200, 0];
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let resp = unsafe { gos_rt_http_response_stream_new(200, ct, stale.as_ptr()) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        assert_eq!(unsafe { (*resp).stream_handle }, -7);
        assert!(
            stream_take_for_serve(-7).is_none(),
            "stale handle never lands in the pending registry"
        );
        // SAFETY: the pointer is a box this test's constructor call answered, reclaimed once here
        // and not used again.
        unsafe { gos_rt_http_response_free(resp) };
    }

    #[test]
    #[cfg_attr(miri, ignore)] // network round-trip: Miri has no socket syscalls
    fn http_request_round_trips_method_body_headers_and_response_fields() {
        let (url, server) = spawn_one_shot_server(
            "HTTP/1.1 201 Created",
            "Content-Type: application/json\r\nX-Req-Id: t1\r\n",
            b"{\"ok\":true}",
        );
        let method = crate::c_abi::string::test_gos_str("post");
        let url_cs = crate::c_abi::string::test_gos_str(&url);
        let body = crate::c_abi::string::test_gos_str("hi there");
        let headers = header_tuple_vec(&[("x-test", "yes")]);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let packed = unsafe { gos_rt_http_request(method, url_cs, body, headers) };
        free_header_tuple_vec(headers);
        assert_eq!(gos_rt_result_disc(packed), 0);
        let resp = gos_rt_result_payload(packed) as *mut GosHttpResponse;
        assert!(!resp.is_null());
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let resp_ref = unsafe { &*resp };
        assert_eq!(resp_ref.status, 201);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let text = unsafe { gos_rt_http_response_body(resp) };
        // SAFETY: `text` is the share of the body string the accessor answered.
        let got_body = unsafe { CStr::from_ptr(text) }
            .to_str()
            .unwrap()
            .to_string();
        // SAFETY: `text` is the share answered above, given back here.
        unsafe { crate::c_abi::string::gos_rt_str_free(text) };
        assert_eq!(got_body, "{\"ok\":true}");
        assert_eq!(
            resp_ref.body_bytes.as_deref(),
            Some(b"{\"ok\":true}".as_slice())
        );
        assert_eq!(resp_ref.content_type, "application/json");
        assert_eq!(resp_ref.stream_handle, -1);
        assert!(
            resp_ref
                .headers
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("x-req-id") && v == "t1")
        );
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let ct = unsafe { gos_rt_http_response_content_type(resp) };
        assert_eq!(
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe { CStr::from_ptr(ct) }.to_str().unwrap(),
            "application/json"
        );
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::string::gos_rt_str_free(ct) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let loc = unsafe { gos_rt_http_response_location(resp) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        assert_eq!(unsafe { CStr::from_ptr(loc) }.to_str().unwrap(), "");
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::string::gos_rt_str_free(loc) };
        free_response(resp);

        let request = server.join().unwrap();
        let request_text = String::from_utf8_lossy(&request).into_owned();
        assert!(
            request_text.starts_with("POST /echo HTTP/1.1"),
            "lowercase method must be sent uppercased: {request_text}"
        );
        assert!(request_text.to_ascii_lowercase().contains("x-test: yes"));
        assert!(request_text.ends_with("hi there"));
    }

    #[test]
    #[cfg_attr(miri, ignore)] // network round-trip: Miri has no socket syscalls
    fn http_request_bytes_preserves_binary_upload_body() {
        let (url, server) = spawn_one_shot_server("HTTP/1.1 200 OK", "", b"ok");
        let method = crate::c_abi::string::test_gos_str("PUT");
        let url_cs = crate::c_abi::string::test_gos_str(&url);
        let payload: &[u8] = &[104, 105, 0, 255];
        let body = crate::c_abi::vec::gos_rt_vec_with_capacity(1, payload.len() as i64);
        for b in payload {
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe { crate::c_abi::vec::gos_rt_vec_push(body, std::ptr::from_ref(b)) };
        }
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let packed =
            unsafe { gos_rt_http_request_bytes(method, url_cs, body, std::ptr::null_mut()) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::map::gos_rt_vec_free(body) };
        assert_eq!(gos_rt_result_disc(packed), 0);
        let resp = gos_rt_result_payload(packed) as *mut GosHttpResponse;
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        assert_eq!(unsafe { (*resp).status }, 200);
        // No Content-Type in the canned response: the fallback must
        // match the interp tier's "text/plain" default.
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        assert_eq!(unsafe { &(*resp).content_type }, "text/plain");
        free_response(resp);

        let request = server.join().unwrap();
        let body_start = request.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        assert_eq!(&request[body_start..], payload);
    }

    #[test]
    #[cfg_attr(miri, ignore)] // network round-trip: Miri has no socket syscalls
    fn http_request_send_posts_builder_body_and_returns_real_status() {
        let (url, server) = spawn_one_shot_server(
            "HTTP/1.1 202 Accepted",
            "Content-Type: text/plain\r\nX-Srv: builder\r\n",
            b"accepted",
        );
        let client = gos_rt_http_client_new();
        let url_cs = crate::c_abi::string::test_gos_str(&url);
        let req =
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe { gos_rt_http_client_post(client, url_cs) };
        assert!(!req.is_null());
        let hdr_name = crate::c_abi::string::test_gos_str("x-builder");
        let hdr_value = crate::c_abi::string::test_gos_str("yes");
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let req = unsafe { gos_rt_http_request_header(req, hdr_name, hdr_value) };
        let body_cs = crate::c_abi::string::test_gos_str("payload!");
        let req =
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe { gos_rt_http_request_body(req, body_cs) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let packed = unsafe { gos_rt_http_request_send(req) };
        assert_eq!(gos_rt_result_disc(packed), 0);
        let resp = gos_rt_result_payload(packed) as *mut GosHttpResponse;
        assert!(!resp.is_null());
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let resp_ref = unsafe { &*resp };
        assert_eq!(resp_ref.status, 202);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let text = unsafe { gos_rt_http_response_body(resp) };
        // SAFETY: `text` is the share of the body string the accessor answered.
        let got_body = unsafe { CStr::from_ptr(text) }
            .to_str()
            .unwrap()
            .to_string();
        // SAFETY: `text` is the share answered above, given back here.
        unsafe { crate::c_abi::string::gos_rt_str_free(text) };
        assert_eq!(got_body, "accepted");
        assert_eq!(resp_ref.content_type, "text/plain");
        assert!(
            resp_ref
                .headers
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("x-srv") && v == "builder")
        );
        free_response(resp);
        // SAFETY: the pointer is a box this test's constructor call answered, reclaimed once here
        // and not used again.
        drop(unsafe { Box::from_raw(client) });

        let request = server.join().unwrap();
        let request_text = String::from_utf8_lossy(&request).into_owned();
        assert!(
            request_text.starts_with("POST /echo HTTP/1.1"),
            "builder .send() must issue a POST: {request_text}"
        );
        assert!(request_text.to_ascii_lowercase().contains("x-builder: yes"));
        assert!(request_text.ends_with("payload!"));
    }

    #[test]
    #[cfg_attr(miri, ignore)] // network round-trip: Miri has no socket syscalls
    fn http_request_send_get_follows_engine_and_reports_real_status() {
        let (url, server) = spawn_one_shot_server(
            "HTTP/1.1 404 Not Found",
            "Content-Type: text/plain\r\n",
            b"missing",
        );
        let client = gos_rt_http_client_new();
        let url_cs = crate::c_abi::string::test_gos_str(&url);
        let req =
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe { gos_rt_http_client_get(client, url_cs) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let packed = unsafe { gos_rt_http_request_send(req) };
        assert_eq!(gos_rt_result_disc(packed), 0);
        let resp = gos_rt_result_payload(packed) as *mut GosHttpResponse;
        assert!(!resp.is_null());
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let resp_ref = unsafe { &*resp };
        // The legacy hand-rolled GET path hardcoded 200 for TLS and
        // dropped headers; the shared engine must surface the real
        // status and the response headers.
        assert_eq!(resp_ref.status, 404);
        assert!(
            resp_ref
                .headers
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("content-type") && v == "text/plain")
        );
        free_response(resp);
        // SAFETY: the pointer is a box this test's constructor call answered, reclaimed once here
        // and not used again.
        drop(unsafe { Box::from_raw(client) });
        server.join().unwrap();
    }

    #[test]
    #[cfg_attr(miri, ignore)] // network round-trip: Miri has no socket syscalls
    fn duplicate_set_cookie_headers_survive_in_wire_order() {
        // RFC 6265 servers legally repeat `Set-Cookie`; the lifted
        // header sequence must keep both pairs in wire order so a
        // proxy can forward every cookie. Locks the contract the
        // interp tier mirrors through `Response.raw_header_pairs`.
        let (url, server) = spawn_one_shot_server(
            "HTTP/1.1 200 OK",
            "Set-Cookie: a=1\r\nSet-Cookie: b=2\r\nContent-Type: text/plain\r\n",
            b"ok",
        );
        let client = gos_rt_http_client_new();
        let url_cs = crate::c_abi::string::test_gos_str(&url);
        let req =
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe { gos_rt_http_client_get(client, url_cs) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let packed = unsafe { gos_rt_http_request_send(req) };
        assert_eq!(gos_rt_result_disc(packed), 0);
        let resp = gos_rt_result_payload(packed) as *mut GosHttpResponse;
        assert!(!resp.is_null());
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let resp_ref = unsafe { &*resp };
        let cookies: Vec<&str> = resp_ref
            .headers
            .iter()
            .filter(|(k, _)| k == "set-cookie")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(
            cookies,
            vec!["a=1", "b=2"],
            "all headers: {:?}",
            resp_ref.headers
        );
        free_response(resp);
        // SAFETY: the pointer is a box this test's constructor call answered, reclaimed once here
        // and not used again.
        drop(unsafe { Box::from_raw(client) });
        server.join().unwrap();
    }

    #[test]
    fn http_request_unknown_method_returns_err_naming_the_method() {
        let method = crate::c_abi::string::test_gos_str("BREW");
        let url_cs = crate::c_abi::string::test_gos_str("http://127.0.0.1:1/never");
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let packed =
            unsafe { gos_rt_http_request(method, url_cs, std::ptr::null(), std::ptr::null_mut()) };
        assert_eq!(gos_rt_result_disc(packed), 1);
        let err = gos_rt_result_payload(packed) as *mut crate::c_abi::errors::GosError;
        assert!(!err.is_null());
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let msg_cs = unsafe { crate::c_abi::errors::gos_rt_error_message(err) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let msg = unsafe { CStr::from_ptr(msg_cs) }
            .to_str()
            .unwrap()
            .to_string();
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::string::gos_rt_str_free(msg_cs) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::rc::gos_rt_rc_release(err.cast()) };
        assert_eq!(msg, "http::request: unknown method `BREW`");
    }

    #[test]
    #[cfg_attr(miri, ignore)] // network round-trip: Miri has no socket syscalls
    fn http_request_send_transport_failure_packs_interp_shaped_err() {
        let client = gos_rt_http_client_new();
        // Port 1 is never listening; the dial must fail.
        let url_cs = crate::c_abi::string::test_gos_str("http://127.0.0.1:1/refused");
        let req =
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe { gos_rt_http_client_get(client, url_cs) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let packed = unsafe { gos_rt_http_request_send(req) };
        assert_eq!(gos_rt_result_disc(packed), 1);
        let err = gos_rt_result_payload(packed) as *mut crate::c_abi::errors::GosError;
        assert!(!err.is_null());
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let msg_cs = unsafe { crate::c_abi::errors::gos_rt_error_message(err) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let msg = unsafe { CStr::from_ptr(msg_cs) }
            .to_str()
            .unwrap()
            .to_string();
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::string::gos_rt_str_free(msg_cs) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::rc::gos_rt_rc_release(err.cast()) };
        // SAFETY: the pointer is a box this test's constructor call answered, reclaimed once here
        // and not used again.
        drop(unsafe { Box::from_raw(client) });
        // Same message class + prefix the interp tier renders via
        // `ClientError::Transport`'s Display.
        assert!(
            msg.starts_with("http: transport:") && msg.contains("Connection refused"),
            "unexpected transport error shape: {msg}"
        );
    }

    /// Serves a redirect hop plus its target on a loopback listener:
    /// `/one` → 302 `Location: /data`, anything else → 200 "landed".
    /// Handles up to `connections` sequential requests.
    fn spawn_redirect_server(connections: usize) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for _ in 0..connections {
                let Ok((stream, _)) = listener.accept() else {
                    return;
                };
                let mut reader = BufReader::new(stream);
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).is_err() {
                    continue;
                }
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) => break,
                        Ok(_) if line == "\r\n" || line == "\n" => break,
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
                let path = request_line.split_whitespace().nth(1).unwrap_or("/");
                let response = if path == "/one" {
                    "HTTP/1.1 302 Found\r\nLocation: /data\r\nContent-Length: 0\r\n\
                     Connection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nlanded"
                };
                let mut stream = reader.into_inner();
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn builder_chain_mutates_in_place_and_build_consumes_into_configured_client() {
        let b = gos_rt_http_client_builder_new();
        assert!(!b.is_null());
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let b1 = unsafe { gos_rt_http_client_builder_max_redirects(b, 0) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let b2 = unsafe { gos_rt_http_client_builder_timeout_ms(b1, 5000) };
        assert_eq!(b, b1, "chain must reuse the same allocation");
        assert_eq!(b, b2);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let client = unsafe { gos_rt_http_client_builder_build(b2) };
        assert!(!client.is_null());
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let config = unsafe { &(*client).config };
        assert_eq!(config.max_redirects, 0);
        assert_eq!(config.timeout_ms, 5000);
        // SAFETY: the pointer is a box this test's constructor call answered, reclaimed once here
        // and not used again.
        drop(unsafe { Box::from_raw(client) });
    }

    #[test]
    fn builder_clamps_negative_settings_to_zero_and_default() {
        let b = gos_rt_http_client_builder_new();
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let b = unsafe { gos_rt_http_client_builder_max_redirects(b, -7) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let b = unsafe { gos_rt_http_client_builder_timeout_ms(b, -1) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let client = unsafe { gos_rt_http_client_builder_build(b) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let config = unsafe { &(*client).config };
        assert_eq!(config.max_redirects, 0);
        assert_eq!(config.timeout_ms, 30_000);
        // SAFETY: the pointer is a box this test's constructor call answered, reclaimed once here
        // and not used again.
        drop(unsafe { Box::from_raw(client) });
    }

    #[test]
    fn client_new_keeps_default_policy() {
        let client = gos_rt_http_client_new();
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let config = unsafe { &(*client).config };
        assert_eq!(config.max_redirects, 10);
        assert_eq!(config.timeout_ms, 30_000);
        // SAFETY: the pointer is a box this test's constructor call answered, reclaimed once here
        // and not used again.
        drop(unsafe { Box::from_raw(client) });
    }

    #[test]
    #[cfg_attr(miri, ignore)] // network round-trip: Miri has no socket syscalls
    fn client_request_default_policy_follows_redirect() {
        let (base, server) = spawn_redirect_server(2);
        let b = gos_rt_http_client_builder_new();
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let client = unsafe { gos_rt_http_client_builder_build(b) };
        let method = crate::c_abi::string::test_gos_str("GET");
        let url_cs = crate::c_abi::string::test_gos_str(&format!("{base}/one"));
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let packed = unsafe {
            gos_rt_http_client_request(
                client,
                method,
                url_cs,
                std::ptr::null(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(gos_rt_result_disc(packed), 0);
        let resp = gos_rt_result_payload(packed) as *mut GosHttpResponse;
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let resp_ref = unsafe { &*resp };
        assert_eq!(resp_ref.status, 200);
        assert_eq!(resp_ref.body_bytes.as_deref(), Some(b"landed".as_slice()));
        free_response(resp);
        // SAFETY: the pointer is a box this test's constructor call answered, reclaimed once here
        // and not used again.
        drop(unsafe { Box::from_raw(client) });
        server.join().unwrap();
    }

    #[test]
    #[cfg_attr(miri, ignore)] // network round-trip: Miri has no socket syscalls
    fn client_request_max_redirects_zero_returns_raw_302_with_location() {
        let (base, server) = spawn_redirect_server(1);
        let b = gos_rt_http_client_builder_new();
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let b = unsafe { gos_rt_http_client_builder_max_redirects(b, 0) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let client = unsafe { gos_rt_http_client_builder_build(b) };
        let method = crate::c_abi::string::test_gos_str("GET");
        let url_cs = crate::c_abi::string::test_gos_str(&format!("{base}/one"));
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let packed = unsafe {
            gos_rt_http_client_request(
                client,
                method,
                url_cs,
                std::ptr::null(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(gos_rt_result_disc(packed), 0);
        let resp = gos_rt_result_payload(packed) as *mut GosHttpResponse;
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        assert_eq!(unsafe { (*resp).status }, 302);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let loc = unsafe { gos_rt_http_response_location(resp) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        assert_eq!(unsafe { CStr::from_ptr(loc) }.to_str().unwrap(), "/data");
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::string::gos_rt_str_free(loc) };
        free_response(resp);
        // SAFETY: the pointer is a box this test's constructor call answered, reclaimed once here
        // and not used again.
        drop(unsafe { Box::from_raw(client) });
        server.join().unwrap();
    }

    #[test]
    fn client_request_unknown_method_returns_err_naming_the_method() {
        let client = gos_rt_http_client_new();
        let method = crate::c_abi::string::test_gos_str("BREW");
        let url_cs = crate::c_abi::string::test_gos_str("http://127.0.0.1:1/never");
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let packed = unsafe {
            gos_rt_http_client_request(
                client,
                method,
                url_cs,
                std::ptr::null(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(gos_rt_result_disc(packed), 1);
        let err = gos_rt_result_payload(packed) as *mut crate::c_abi::errors::GosError;
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let msg_cs = unsafe { crate::c_abi::errors::gos_rt_error_message(err) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let msg = unsafe { CStr::from_ptr(msg_cs) }
            .to_str()
            .unwrap()
            .to_string();
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::string::gos_rt_str_free(msg_cs) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::rc::gos_rt_rc_release(err.cast()) };
        assert_eq!(msg, "Client::request: unknown method `BREW`");

        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let packed = unsafe {
            gos_rt_http_client_request_bytes(
                client,
                method,
                url_cs,
                std::ptr::null(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(gos_rt_result_disc(packed), 1);
        let err = gos_rt_result_payload(packed) as *mut crate::c_abi::errors::GosError;
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let msg_cs = unsafe { crate::c_abi::errors::gos_rt_error_message(err) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let msg = unsafe { CStr::from_ptr(msg_cs) }
            .to_str()
            .unwrap()
            .to_string();
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::string::gos_rt_str_free(msg_cs) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::rc::gos_rt_rc_release(err.cast()) };
        // SAFETY: the pointer is a box this test's constructor call answered, reclaimed once here
        // and not used again.
        drop(unsafe { Box::from_raw(client) });
        assert_eq!(msg, "Client::request_bytes: unknown method `BREW`");
    }

    #[test]
    fn with_header_answers_a_copy_and_leaves_the_receiver() {
        let header = |name: &str, value: &str, resp: *mut GosHttpResponse| {
            // SAFETY: `resp` is a live response this test holds, and the header
            // strings are test strings live for the call.
            unsafe {
                gos_rt_http_response_with_header(
                    resp,
                    crate::c_abi::string::test_gos_str(name),
                    crate::c_abi::string::test_gos_str(value),
                )
            }
        };
        let resp =
            // SAFETY: the body is a test string live for the call.
            unsafe { gos_rt_http_response_text_new(201, crate::c_abi::string::test_gos_str("ok")) };
        let r1 = header("x-a", "1", resp);
        let r2 = header("X-A", "2", r1);
        let r3 = header("x-b", "3", r2);
        assert_ne!(resp, r1, "each attach answers a response of its own");
        // SAFETY: every response is live until the frees below.
        let (original, last) = unsafe { (&(*resp).headers, &(*r3).headers) };
        assert!(original.is_empty(), "the receiver keeps its own headers");
        assert_eq!(
            last.as_slice(),
            &[
                ("X-A".to_string(), "2".to_string()),
                ("x-b".to_string(), "3".to_string()),
            ],
            "same-name attach replaces (case-insensitive), new name appends"
        );
        for r in [resp, r1, r2, r3] {
            // SAFETY: `r` is a live response this test holds the one share of.
            unsafe { gos_rt_http_response_free(r) };
        }
    }
}
