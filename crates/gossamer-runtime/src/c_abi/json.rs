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

use std::borrow::Cow;

use super::json_ref::{JsonRef, Num};
use super::*;

pub mod edit;

/// The serde_json tree of a document the language's parser read.
fn serde_from_core(value: gossamer_core::json::Value) -> serde_json::Value {
    use gossamer_core::json::Value as Core;
    match value {
        Core::Null => serde_json::Value::Null,
        Core::Bool(b) => serde_json::Value::Bool(b),
        Core::Int(n) => serde_json::Value::from(n),
        Core::Uint(n) => serde_json::Value::from(n),
        Core::Number(f) => {
            serde_json::Number::from_f64(f).map_or(serde_json::Value::Null, Into::into)
        }
        Core::String(s) => serde_json::Value::String(s),
        Core::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(serde_from_core).collect())
        }
        Core::Object(members) => serde_json::Value::Object(
            members
                .into_iter()
                .map(|(k, v)| (k, serde_from_core(v)))
                .collect(),
        ),
    }
}

// JSON runtime - wraps `serde_json::Value` behind a heap pointer
// so user code can do `json::parse(s)`, `value.field`, and
// `value.as_i64()` from compiled Gossamer. The MIR lowerer
// rewrites field access on a `json::Value` receiver into a
// `gos_rt_json_get(value, "field")` call before the cranelift
// backend sees it.
// ---------------------------------------------------------------

/// Heap-allocated JSON node. The compiled tier shuttles raw
/// `*mut GosJson` pointers through normal i64 slots; the runtime
/// owns every node exclusively (each helper that "returns" a value
/// boxes a fresh node). Lifetime tied to the next
/// `gos_rt_gc_reset` only for the cstring helpers - JSON nodes are
/// Heap-allocated JSON node. The compiled tier shuttles raw
/// `*mut GosJson` pointers through normal i64 slots; each handle
/// carries a shared `Arc<serde_json::Value>` keeping the parsed
/// tree alive plus a stable interior pointer naming the specific
/// sub-node this handle refers to.
///
/// Why this shape: `serde_json::Value::clone()` is O(N) on a
/// nested tree. Previously every `gos_rt_json_get` call deep-cloned
/// the matched child and `Box`-leaked the copy, so a single askq
/// chat round walked a 10-deep delta tree per chunk × 200 chunks
/// = thousands of multi-KB clones leaking permanently. The
/// `Arc<Value>`-shared model bumps a refcount instead of cloning;
/// child views are interior pointers into the same allocation.
/// Tree storage drops when the last GosJson referencing it is
/// freed (or, today, when the GC reclaims its leaked Box).
///
/// **Pointer stability:** `Arc::new(value)` allocates the Value on
/// the heap via the global allocator. The Value's address never
/// moves while any `Arc` referencing it lives, so the
/// `view: *const Value` field is stable for the GosJson's
/// lifetime. This is the same trick `Pin<Arc<T>>` uses;
/// formalising it via `Pin` would not change the layout.
///
/// See `~/dev/contexts/lang/fix_architecture_ownership.md`
/// Stage 2 (final form).
enum JsonTree {
    Value(serde_json::Value),
    /// A parsed document, read where it lies.
    Tape(super::json_ref::ParsedTape),
    /// An array or object built from other values.
    Built(BuiltNode),
}

/// An array or object built from other values, each read where it already
/// lies: building one costs a handle per child, not a copy of the child, so a
/// value rebuilt level by level costs its size once and not once per level.
pub(crate) enum JsonNode {
    Array(Vec<GosJson>),
    /// Members in key order, one per key.
    Object(Vec<(JsonKey, GosJson)>),
}

/// The name of a built object's member.
pub(crate) enum JsonKey {
    Owned(String),
    /// The key string of a parsed document, read where it lies.
    Parsed(GosJson),
}

impl JsonKey {
    fn text(&self) -> Cow<'_, str> {
        match self {
            Self::Owned(name) => Cow::Borrowed(name.as_str()),
            Self::Parsed(key) => key.json_ref().string().unwrap_or_default(),
        }
    }

    fn share(&self) -> Self {
        match self {
            Self::Owned(name) => Self::Owned(name.clone()),
            Self::Parsed(key) => Self::Parsed(key.share()),
        }
    }
}

impl JsonNode {
    /// An object of `pairs`, the last of a repeated key kept, as inserting
    /// them into a map in turn leaves it.
    fn object(mut pairs: Vec<(String, GosJson)>) -> Self {
        // A stable sort keeps equal keys in the order they were given.
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        let mut members: Vec<(JsonKey, GosJson)> = Vec::with_capacity(pairs.len());
        for (name, value) in pairs {
            match members.last_mut() {
                Some(last) if last.0.text() == name => last.1 = value,
                _ => members.push((JsonKey::Owned(name), value)),
            }
        }
        Self::Object(members)
    }

    /// The member `key` of an object.
    fn member(&self, key: &str) -> Option<&GosJson> {
        let Self::Object(members) = self else {
            return None;
        };
        members
            .binary_search_by(|(name, _)| name.text().as_ref().cmp(key))
            .ok()
            .map(|at| &members[at].1)
    }

    /// Element `index` of an array.
    fn element(&self, index: usize) -> Option<&GosJson> {
        match self {
            Self::Array(items) => items.get(index),
            Self::Object(_) => None,
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Array(items) => items.len(),
            Self::Object(members) => members.len(),
        }
    }

    /// A second node with the same children, each read where it lies.
    fn share(&self) -> Self {
        match self {
            Self::Array(items) => Self::Array(items.iter().map(GosJson::share).collect()),
            Self::Object(members) => Self::Object(
                members
                    .iter()
                    .map(|(name, value)| (name.share(), value.share()))
                    .collect(),
            ),
        }
    }

    /// The node as a tree of its own.
    fn to_value(&self) -> serde_json::Value {
        match self {
            Self::Array(items) => serde_json::Value::Array(
                items
                    .iter()
                    .map(|item| item.json_ref().to_value())
                    .collect(),
            ),
            Self::Object(members) => serde_json::Value::Object(
                members
                    .iter()
                    .map(|(name, value)| (name.text().into_owned(), value.json_ref().to_value()))
                    .collect(),
            ),
        }
    }
}

/// A built node, and the tree it reads as for a read that wants one. The
/// tree is made the first time such a read happens; walking the node's
/// children, counting them, and rendering it never need it.
struct BuiltNode {
    node: JsonNode,
    tree: std::sync::OnceLock<serde_json::Value>,
}

pub struct GosJson {
    /// Owning shared reference to the tree or document. Kept alive for the
    /// duration of the GosJson; cloning a GosJson only bumps this refcount
    /// (not a deep copy).
    tree: std::sync::Arc<JsonTree>,
    /// View into a `JsonTree::Value`'s subtree, null for its root. Always
    /// points to a sub-Value of `tree`'s root. Stable as long as `tree` is
    /// alive.
    view: SyncRawPtr<serde_json::Value>,
    /// The node of a `JsonTree::Tape` this handle reads.
    node: u32,
    /// How many variables, fields, and elements hold this handle.
    owners: std::sync::atomic::AtomicU32,
}

/// The owner count of a handle one place holds.
const fn one_owner() -> std::sync::atomic::AtomicU32 {
    std::sync::atomic::AtomicU32::new(1)
}

impl GosJson {
    /// Wraps a fresh `serde_json::Value` as the root of its own
    /// tree. Allocates one `Arc<Value>` and one `Box<GosJson>`.
    pub(crate) fn into_raw(value: serde_json::Value) -> *mut GosJson {
        json_box(GosJson {
            tree: std::sync::Arc::new(JsonTree::Value(value)),
            view: SyncRawPtr::NULL,
            node: 0,
            owners: one_owner(),
        })
    }

    /// A handle onto `text`, a document [`gossamer_core::json::validate`]
    /// accepted, read into `tape` (`None` for one too long for a tape).
    fn parsed(text: &str, tape: Option<gossamer_core::json::Tape>) -> *mut GosJson {
        let tree = match tape {
            Some(tape) => JsonTree::Tape(super::json_ref::ParsedTape::new(text, tape)),
            // `text` passed the validator, so the language's own parser
            // reads it, keeping the last of a repeated key as a tape does.
            None => JsonTree::Value(serde_from_core(
                gossamer_core::json::parse_with(text, gossamer_core::json::DuplicateKeys::UseLast)
                    .expect("validated JSON must reparse"),
            )),
        };
        json_box(GosJson {
            tree: std::sync::Arc::new(tree),
            view: SyncRawPtr::NULL,
            node: 0,
            owners: one_owner(),
        })
    }

    /// Builds a child handle that shares the same tree as `self` and reads
    /// `child`, which a read of `self` answered.
    fn child(&self, child: JsonRef<'_>) -> *mut GosJson {
        let (view, node) = match child {
            JsonRef::Value(v) => (SyncRawPtr::new(std::ptr::from_ref(v).cast_mut()), 0),
            JsonRef::Tape(_, node) => (SyncRawPtr::NULL, node),
        };
        json_box(GosJson {
            tree: std::sync::Arc::clone(&self.tree),
            view,
            node,
            owners: one_owner(),
        })
    }

    /// Wraps a built node as the root of its own tree.
    fn from_node(node: JsonNode) -> *mut GosJson {
        json_box(GosJson {
            tree: std::sync::Arc::new(JsonTree::Built(BuiltNode {
                node,
                tree: std::sync::OnceLock::new(),
            })),
            view: SyncRawPtr::NULL,
            node: 0,
            owners: one_owner(),
        })
    }

    /// A second handle onto the value this one reads.
    fn share(&self) -> GosJson {
        GosJson {
            tree: std::sync::Arc::clone(&self.tree),
            view: SyncRawPtr::new(self.view.as_const_ptr().cast_mut()),
            node: self.node,
            owners: one_owner(),
        }
    }

    /// A handle of its own onto JSON `null`.
    fn null() -> GosJson {
        GosJson {
            tree: std::sync::Arc::new(JsonTree::Value(serde_json::Value::Null)),
            view: SyncRawPtr::NULL,
            node: 0,
            owners: one_owner(),
        }
    }

    /// The built node this handle reads, when it reads one whole.
    fn built(&self) -> Option<&JsonNode> {
        match &*self.tree {
            JsonTree::Built(built) if self.view.is_null() => Some(&built.node),
            _ => None,
        }
    }

    /// The value this handle reads.
    fn json_ref(&self) -> JsonRef<'_> {
        match &*self.tree {
            JsonTree::Value(root) if self.view.is_null() => JsonRef::Value(root),
            JsonTree::Built(built) if self.view.is_null() => {
                JsonRef::Value(built.tree.get_or_init(|| built.node.to_value()))
            }
            JsonTree::Value(_) | JsonTree::Built(_) => {
                // SAFETY: a non-null `view` points into the subtree of `tree`, or of the tree
                // a built node reads as, which this handle keeps alive.
                JsonRef::Value(unsafe { &*self.view.as_const_ptr() })
            }
            JsonTree::Tape(tape) => JsonRef::Tape(tape, self.node),
        }
    }

    fn null_ptr() -> *mut GosJson {
        Self::into_raw(serde_json::Value::Null)
    }
}

/// A JSON handle's operations for the walks over every container kind.
pub(crate) const JSON_OPS: crate::c_abi::kind_ops::KindOps = crate::c_abi::kind_ops::KindOps {
    // SAFETY: the walks pass a live JSON handle (`KindOps`).
    clone: |handle| unsafe { json_clone_handle(handle.cast()).cast() },
    // SAFETY: the walks pass a live JSON handle (`KindOps`).
    free: |handle| unsafe { gos_rt_json_free(handle.cast()) },
    mark_shared: None,
};

/// Boxes a JSON handle, or places it in the innermost open region, which
/// drops it at its pop.
fn json_box(handle: GosJson) -> *mut GosJson {
    crate::c_abi::kind_ops::register(crate::c_abi::kind_ops::Kind::Json, JSON_OPS);
    crate::c_abi::rc::region_alloc_handle(handle, finalize_region_json)
        .unwrap_or_else(|handle| Box::into_raw(Box::new(handle)))
}

/// Drops a JSON handle its region placed, giving back its share of the tree.
///
/// # Safety
///
/// `p` is a handle `json_box` placed in a region, finalized once, at its pop.
unsafe fn finalize_region_json(p: *mut u8) {
    // SAFETY: the handle is dropped once, in place; its region reclaims the storage.
    unsafe { std::ptr::drop_in_place(p.cast::<GosJson>()) };
}

pub(crate) unsafe fn json_borrow<'a>(p: *const GosJson) -> Option<JsonRef<'a>> {
    if p.is_null() {
        return None;
    }
    // SAFETY: `p` is non-null (checked above), and this `unsafe fn`'s caller passes a live JSON
    // value.
    let json = unsafe { &*p };
    Some(json.json_ref())
}

/// The built node `p` reads whole, when it reads one: its children are
/// reached without the tree a built node reads as.
///
/// # Safety
/// `p` is null or a live JSON handle.
unsafe fn json_built<'a>(p: *const GosJson) -> Option<&'a JsonNode> {
    // SAFETY: the caller's contract.
    unsafe { json_handle(p) }.and_then(GosJson::built)
}

/// The `serde_json::Value` a `GosJson` handle reads, for sibling runtime
/// modules (e.g. yaml encoding) that project a JSON value onto another
/// format. `None` for a null/None handle.
pub(crate) unsafe fn json_value_ref<'a>(p: *const GosJson) -> Option<Cow<'a, serde_json::Value>> {
    // SAFETY: this `unsafe fn`'s caller passes `p` live or null, which `json_borrow` accepts.
    unsafe { json_borrow(p) }.map(JsonRef::as_value)
}

/// Structural equality of two `json::Value` handles, a null handle reading
/// as JSON `null`: objects compare by their entries in any order.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_eq(a: *const GosJson, b: *const GosJson) -> i64 {
    ffi_entry!({
        // SAFETY: `a` and `b` are this shim's arguments, live for the call or null (C-ABI
        // contract), which `json_value_ref` accepts.
        let (a, b) = unsafe { (json_value_ref(a), json_value_ref(b)) };
        let null = serde_json::Value::Null;
        i64::from(a.as_deref().unwrap_or(&null) == b.as_deref().unwrap_or(&null))
    })
}

/// Resolves `p` and returns the GosJson struct itself so the
/// caller can construct child handles via `Self::child`. Returns
/// `None` only for null inputs.
unsafe fn json_handle<'a>(p: *const GosJson) -> Option<&'a GosJson> {
    if p.is_null() {
        return None;
    }
    // SAFETY: `p` is non-null (checked above), and this `unsafe fn`'s caller passes a live JSON
    // value.
    Some(unsafe { &*p })
}

/// `json::parse(text) -> Result<json::Value, String>` runtime
/// `json::set_max_size(bytes)`: the cap every later parse and decode in the
/// process applies.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_json_set_max_size(bytes: i64) {
    ffi_entry!({
        gossamer_core::json::set_max_size(gossamer_core::json::cap_from_program(bytes));
    });
}

/// `json::set_max_depth(levels)`: the nesting cap every later parse and
/// decode in the process applies.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_json_set_max_depth(levels: i64) {
    ffi_entry!({
        gossamer_core::json::set_max_depth(gossamer_core::json::cap_from_program(levels));
    });
}

/// `json::is_valid(text) -> bool` - true when `text` parses as
/// well-formed JSON. Mirrors the interp `json::is_valid` builtin.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_valid(text: *const c_char) -> i8 {
    ffi_entry!({
        let bytes: &[u8] = if text.is_null() {
            b""
        } else {
            // SAFETY: `text` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_bytes(text) }
        };
        i8::from(gossamer_core::json::validate(bytes).is_ok())
    })
}

/// `json::parse(text) -> Result<json::Value, Error>`, refusing a key an
/// object repeats. Returns a real `GosResult` so `match` and `?` work across
/// function boundaries in compiled code.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_parse(text: *const c_char) -> i128 {
    // SAFETY: the caller's contract is this one's.
    unsafe { gos_rt_json_parse_with(text, 0) }
}

/// `json::parse(text, duplicate_keys: ..)`: [`gos_rt_json_parse`], reading
/// a key an object repeats as the `json::DuplicateKeys` policy index says.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_parse_with(text: *const c_char, duplicates: i64) -> i128 {
    ffi_entry!({
        let bytes: &[u8] = if text.is_null() {
            b""
        } else {
            // SAFETY: `text` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_bytes(text) }
        };
        // The same validator the VM's parser is, so every tier accepts,
        // rejects, and describes a document alike.
        let duplicates = gossamer_core::json::DuplicateKeys::from_index(duplicates);
        match gossamer_core::json::parse_to_tape(bytes, duplicates) {
            // Every reading of a tape takes the last of equal keys, so a
            // document that repeats one and keeps the first is read as a tree.
            Ok((text, tape))
                if duplicates == gossamer_core::json::DuplicateKeys::UseFirst
                    && gossamer_core::json::has_duplicate_key(text, tape.as_ref()) =>
            {
                let value = gossamer_core::json::parse_with(text, duplicates).map(serde_from_core);
                match value {
                    Ok(value) => gos_rt_result_new(0, GosJson::into_raw(value) as i64),
                    Err(error) => {
                        let message = error.to_string();
                        let err = crate::c_abi::errors::error_new_from_bytes(message.as_bytes());
                        gos_rt_result_new(1, err as i64)
                    }
                }
            }
            Ok((text, tape)) => {
                let ptr = GosJson::parsed(text, tape);
                gos_rt_result_new(0, ptr as i64)
            }
            Err(error) => {
                let message = error.to_string();
                let err = crate::c_abi::errors::error_new_from_bytes(message.as_bytes());
                gos_rt_result_new(1, err as i64)
            }
        }
    })
}

/// Frees a `GosJson` handle (drops its `Arc` share of the parsed
/// tree; the tree itself dies with its last handle). Null-safe.
/// Emitted by the drop pass for provably single-owner JSON locals.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_free(j: *mut GosJson) {
    // A handle in region storage is dropped by its region's pop.
    if j.is_null() || crate::c_abi::rc::in_region_arena(j.cast()) {
        return;
    }
    // SAFETY: `j` is non-null (checked above), a live handle the caller has counted.
    let owners = unsafe { &(*j).owners };
    // The caller's reference is the only one when the count is 1, and a new
    // one can only be made from an existing one, so nothing can add to the
    // count now and the atomic decrement is not needed.
    if owners.load(std::sync::atomic::Ordering::Acquire) != 1 {
        if owners.fetch_sub(1, std::sync::atomic::Ordering::Release) != 1 {
            return;
        }
        std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
    }
    // SAFETY: this was the last reference to `j`, a handle a constructor boxed.
    drop(unsafe { Box::from_raw(j) });
}

/// Adds a reference to the handle `j`. [`gos_rt_json_free`] releases it.
/// Null-safe.
///
/// # Safety
/// `j` is null or a live JSON handle.
pub(crate) unsafe fn json_retain(j: *const GosJson) {
    // A handle in region storage is dropped by its region's pop.
    if !j.is_null() && !crate::c_abi::rc::in_region_arena(j.cast_mut().cast()) {
        // SAFETY: `j` is non-null (checked above) and live (the caller's contract).
        unsafe { &(*j).owners }.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Whether another place uses the live handle `j`.
///
/// # Safety
/// `j` is a live JSON handle outside a region.
unsafe fn json_has_other_owners(j: *const GosJson) -> bool {
    // SAFETY: the caller's contract.
    unsafe { &(*j).owners }.load(std::sync::atomic::Ordering::Acquire) > 1
}

/// `carrier`, with the `json::Value` its `Some` / `Ok` arm holds replaced by a
/// new handle onto the same value, for an element read out of a container as an
/// `Option`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_own_payload(carrier: i128) -> i128 {
    if crate::c_abi::result::result_disc_of(carrier) != 0 {
        return carrier;
    }
    let payload = crate::c_abi::result::result_payload_of(carrier) as *const GosJson;
    // SAFETY: the `Some` / `Ok` payload of a carrier of `json::Value` is a live handle or null
    // (C-ABI contract).
    let own = unsafe { gos_rt_json_clone(payload) };
    gos_rt_result_new(0, own as i64)
}

/// Takes the handle a builder box holds, consuming the box: the child of a
/// built node, read where it lies.
///
/// # Safety
/// `p` is null or a builder box the caller hands over.
unsafe fn take_json_handle(p: *mut GosJson) -> GosJson {
    if p.is_null() {
        return GosJson::null();
    }
    if crate::c_abi::rc::in_region_arena(p.cast()) {
        // Its region drops the handle at pop; the value is shared, not moved.
        // SAFETY: `p` is a live handle in region storage.
        return unsafe { &*p }.share();
    }
    // SAFETY: `p` is non-null and outside a region (checked above).
    if unsafe { json_has_other_owners(p) } {
        // SAFETY: `p` is live, and the caller passes the reference released here.
        return unsafe {
            let value = (*p).share();
            gos_rt_json_free(p);
            value
        };
    }
    // SAFETY: `p` is non-null (checked above), a builder box this `unsafe fn`'s caller hands
    // over.
    *unsafe { Box::from_raw(p) }
}

/// A handle of its own onto the value `p` reads, `null` for none.
///
/// # Safety
/// `p` is null or a live JSON handle.
unsafe fn share_json_handle(p: *const GosJson) -> GosJson {
    // SAFETY: the caller's contract.
    unsafe { json_handle(p) }.map_or_else(GosJson::null, GosJson::share)
}

/// `json::Value::Array` over a builder vector whose element boxes it consumes.
///
/// The borrowing form copies every child into the array and leaves the boxes
/// to the caller, which is a deep copy of the whole subtree at each level of a
/// nested value. This one moves each child in and frees its box, so building
/// an array of objects costs the objects and nothing more.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_value_array_owned(vec: *mut GosVec) -> *mut GosJson {
    ffi_entry!({
        let mut out: Vec<GosJson> = Vec::new();
        if !vec.is_null() {
            // SAFETY: `vec` is non-null (checked above) and live for the call (C-ABI contract).
            let header = unsafe { &*vec };
            let len = usize::try_from(header.len.max(0)).unwrap_or(0);
            if !header.ptr.is_null() && len > 0 {
                out.reserve(len);
                let base = header.ptr;
                for i in 0..len {
                    // SAFETY: `i` is below the vec's length, and a builder vector holds one
                    // 8-byte handle per element.
                    let elem = unsafe { crate::c_abi::vec::slot_read_word(base.add(i * 8)) }
                        .cast::<GosJson>();
                    // SAFETY: each element is a builder box the vector hands over with it (this
                    // shim's contract).
                    out.push(unsafe { take_json_handle(elem) });
                }
            }
        }
        // SAFETY: `vec` is this shim's argument, consumed here with the boxes already taken, or
        // null, which `gos_rt_vec_free` accepts.
        unsafe { crate::c_abi::gos_rt_vec_free(vec) };
        GosJson::from_node(JsonNode::Array(out))
    })
}

/// The name/value pairs a builder vector holds: a vector of `(name, value)`
/// tuples stores one pair per 16-byte element, and the flat vector the
/// encoder builds stores a name word and a value word in alternate 8-byte
/// elements.
fn object_pair_count(header: &GosVec) -> usize {
    let len = usize::try_from(header.len.max(0)).unwrap_or(0);
    if header.ptr.is_null() {
        return 0;
    }
    match header.elem_bytes {
        16 => len,
        8 => len / 2,
        _ => 0,
    }
}

/// `json::Value::Object` over a name/value builder vector whose value boxes it
/// consumes. The name slots are borrowed C strings; only the values move.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_value_object_owned(vec: *mut GosVec) -> *mut GosJson {
    // SAFETY: `vec` is this shim's argument, live for the call (C-ABI contract) or null, which
    // `gos_rt_json_value_object_owned_keyed` accepts.
    unsafe { gos_rt_json_value_object_owned_keyed(vec, 0) }
}

/// [`gos_rt_json_value_object_owned`] over pairs whose key words are of the
/// kind `object_member_name` names.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_value_object_owned_keyed(
    vec: *mut GosVec,
    key_kind: i64,
) -> *mut GosJson {
    ffi_entry!({
        let mut out: Vec<(String, GosJson)> = Vec::new();
        if !vec.is_null() {
            // SAFETY: `vec` is non-null (checked above) and live for the call (C-ABI contract).
            let header = unsafe { &*vec };
            let pair_count = object_pair_count(header);
            if pair_count > 0 {
                // SAFETY: `object_pair_count` answers a non-zero count only for a non-null
                // buffer holding that many name/value word pairs.
                let pairs = unsafe {
                    std::slice::from_raw_parts(header.ptr.cast::<[i64; 2]>(), pair_count)
                };
                out.reserve(pair_count);
                for pair in pairs {
                    let val_ptr = pair[1] as *mut GosJson;
                    // SAFETY: a pair's name word is of the kind `key_kind` names (this shim's
                    // contract).
                    let key = unsafe { object_member_name(pair[0], key_kind) };
                    // SAFETY: each value word is a builder box the vector hands over with it
                    // (this shim's contract).
                    out.push((key, unsafe { take_json_handle(val_ptr) }));
                }
            }
        }
        // SAFETY: `vec` is this shim's argument, consumed here with the boxes already taken, or
        // null, which `gos_rt_vec_free` accepts.
        unsafe { crate::c_abi::gos_rt_vec_free(vec) };
        GosJson::from_node(JsonNode::object(out))
    })
}

/// The handle `p` with one more owner, or a new handle onto the same value
/// while an `arena` region is open or when `p` was made in one: a region frees
/// its handles at its end, so none can be shared.
///
/// # Safety
/// `p` is null or a live JSON handle.
pub(crate) unsafe fn json_clone_handle(p: *const GosJson) -> *mut GosJson {
    if p.is_null() {
        return std::ptr::null_mut();
    }
    if crate::c_abi::rc::region_depth() == 0
        && !crate::c_abi::rc::in_region_arena(p.cast_mut().cast())
    {
        // SAFETY: `p` is a live handle (the caller's contract).
        unsafe { json_retain(p) };
        return p.cast_mut();
    }
    // SAFETY: `p` is non-null (checked above) and live (the caller's contract).
    json_box(unsafe { &*p }.share())
}

/// Returns an independently owned handle onto the same JSON document.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_clone(p: *const GosJson) -> *mut GosJson {
    ffi_entry!({
        // SAFETY: `p` is the shim's live JSON argument, or null.
        unsafe { json_clone_handle(p) }
    })
}

/// Replaces a copied aggregate's JSON field with its own handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_field_clone(slot: *mut *mut GosJson) {
    ffi_entry!({
        if slot.is_null() {
            return;
        }
        // SAFETY: `slot` is the shim's live JSON field storage.
        let value = unsafe { slot.read_unaligned() };
        // SAFETY: the copied field contains a live handle or null.
        let cloned = unsafe { json_clone_handle(value) };
        // SAFETY: `slot` is the field storage read above.
        unsafe { slot.write_unaligned(cloned) };
    });
}

/// Releases and clears the JSON handle an aggregate field owns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_field_release(slot: *mut *mut GosJson) {
    ffi_entry!({
        if slot.is_null() || crate::c_abi::rc::in_region_arena(slot.cast()) {
            return;
        }
        // SAFETY: `slot` is the shim's live JSON field storage.
        let value = unsafe { slot.read_unaligned() };
        // SAFETY: clearing this field makes repeated cleanup null-safe.
        unsafe { slot.write_unaligned(std::ptr::null_mut()) };
        // SAFETY: the field owns the handle just removed, or null.
        unsafe { gos_rt_json_free(value) };
    });
}

/// Frees the `GosJson` handles a builder vector holds, then the vector.
///
/// A container constructor copies every child it is handed, so the boxes the
/// walk built are the caller's to reclaim. `first` is the index of the first
/// owned slot and `stride` the step between them: a value array owns every
/// slot, an object's name/value pairs own every second one.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_free_slots(vec: *mut GosVec, first: i64, stride: i64) {
    if vec.is_null() {
        return;
    }
    // SAFETY: `vec` is a handle from compiled code, checked non-null above and live for the whole call.
    let header = unsafe { &*vec };
    let len = usize::try_from(header.len.max(0)).unwrap_or(0);
    let first = usize::try_from(first.max(0)).unwrap_or(0);
    let stride = usize::try_from(stride.max(1)).unwrap_or(1);
    if !header.ptr.is_null() {
        let base = header.ptr;
        let mut i = first;
        while i < len {
            let child =
                // SAFETY: `i` is below the vec's length, and a builder vector holds one 8-byte
                // handle per element.
                unsafe { crate::c_abi::vec::slot_read_word(base.add(i * 8)) }.cast::<GosJson>();
            // SAFETY: each owned slot holds a handle the walk built, null or live, which
            // `gos_rt_json_free` accepts.
            unsafe { gos_rt_json_free(child) };
            i += stride;
        }
    }
    // SAFETY: `vec` is non-null (checked above), the builder vector this call consumes (C-ABI
    // contract).
    unsafe { crate::c_abi::gos_rt_vec_free(vec) };
}

/// `serde_json::to_writer` sink that gathers a document's bytes and makes one
/// runtime string of them when it finishes, so each token costs a slice copy
/// rather than a runtime-string append. HTML-sensitive characters are escaped
/// inline, so no whole-document replacement buffer is needed afterwards.
struct RuntimeJsonWriter {
    bytes: Vec<u8>,
}

impl RuntimeJsonWriter {
    fn new(capacity: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(capacity),
        }
    }

    #[inline]
    fn append(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
    }

    fn finish(self) -> *mut c_char {
        alloc_cstring(&self.bytes)
    }
}

/// Offset of the first byte that may need a JSON escape sequence: one of the
/// three HTML-significant ASCII bytes, or the lead byte of U+2028 / U+2029.
#[inline]
fn first_escape_candidate(bytes: &[u8]) -> Option<usize> {
    /// The bytes an HTML-safe rendering may have to replace, or that start a
    /// character it may.
    const CANDIDATE: [bool; 256] = {
        let mut table = [false; 256];
        table[b'<' as usize] = true;
        table[b'>' as usize] = true;
        table[b'&' as usize] = true;
        table[0xe2] = true;
        table
    };
    bytes.iter().position(|&b| CANDIDATE[usize::from(b)])
}

/// Appends the decimal digits of `n`.
fn push_u64(out: &mut Vec<u8>, mut n: u64) {
    // `u64::MAX` has 20 digits.
    let mut digits = [0u8; 20];
    let mut at = digits.len();
    loop {
        at -= 1;
        digits[at] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(&digits[at..]);
}

/// Appends `n` in decimal.
fn push_i64(out: &mut Vec<u8>, n: i64) {
    if n < 0 {
        out.push(b'-');
    }
    push_u64(out, n.unsigned_abs());
}

impl std::io::Write for RuntimeJsonWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.write_escaped(bytes);
        Ok(bytes.len())
    }

    // Every write takes all of its bytes, so the default loop that retries a
    // short write has nothing to do; serde_json writes through this.
    fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.write_escaped(bytes);
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl RuntimeJsonWriter {
    /// Appends `bytes`, escaping the characters JSON output keeps HTML-safe.
    fn write_escaped(&mut self, bytes: &[u8]) {
        write_html_safe(bytes, |part| self.append(part));
    }
}

/// Hands `bytes` to `append` in pieces, with the characters JSON output keeps
/// HTML-safe (`<`, `>`, `&`, U+2028, U+2029) replaced by their `\u` escapes.
fn write_html_safe(bytes: &[u8], mut append: impl FnMut(&[u8])) {
    let Some(first) = first_escape_candidate(bytes) else {
        append(bytes);
        return;
    };
    let mut start = 0;
    let mut offset = first;
    while offset < bytes.len() {
        let (source_len, replacement): (usize, Option<&[u8]>) = match bytes[offset] {
            b'<' => (1, Some(b"\\u003c")),
            b'>' => (1, Some(b"\\u003e")),
            b'&' => (1, Some(b"\\u0026")),
            0xe2 if bytes.get(offset + 1) == Some(&0x80) => match bytes.get(offset + 2) {
                Some(0xa8) => (3, Some(b"\\u2028")),
                Some(0xa9) => (3, Some(b"\\u2029")),
                _ => (1, None),
            },
            _ => (1, None),
        };
        let Some(replacement) = replacement else {
            let rest = offset + source_len;
            offset = match first_escape_candidate(&bytes[rest..]) {
                Some(next) => rest + next,
                None => bytes.len(),
            };
            continue;
        };
        append(&bytes[start..offset]);
        append(replacement);
        offset += source_len;
        start = offset;
    }
    append(&bytes[start..]);
}

/// Writes a JSON float the way the language writes the same value, so a
/// number inside a document reads as the one `{}` shows for it. A magnitude
/// whose decimal is mostly zeros takes an exponent, which every JSON reader
/// accepts. A value with no fractional part keeps a `.0` so it stays a float
/// on the way back in, and NaN or an infinity, which JSON cannot spell, is
/// written `null`.
fn write_language_float<W: std::io::Write + ?Sized>(
    writer: &mut W,
    value: f64,
) -> std::io::Result<()> {
    if !value.is_finite() {
        return writer.write_all(b"null");
    }
    if crate::builtins::json_float_takes_exponent(value) {
        return write!(writer, "{value:e}");
    }
    let mut text = crate::builtins::FloatText::new();
    writer.write_all(crate::builtins::f64_display(value, &mut text))?;
    if value.fract() == 0.0 {
        writer.write_all(b".0")?;
    }
    Ok(())
}

/// Compact JSON with the language's own float spelling. Every method but the
/// float writers is serde's compact default.
struct LanguageFloatsCompact;

impl serde_json::ser::Formatter for LanguageFloatsCompact {
    fn write_f32<W: std::io::Write + ?Sized>(
        &mut self,
        writer: &mut W,
        value: f32,
    ) -> std::io::Result<()> {
        write_language_float(writer, f64::from(value))
    }

    fn write_f64<W: std::io::Write + ?Sized>(
        &mut self,
        writer: &mut W,
        value: f64,
    ) -> std::io::Result<()> {
        write_language_float(writer, value)
    }
}

/// Indented JSON with the language's own float spelling: serde's pretty
/// layout for structure, [`write_language_float`] for numbers.
struct LanguageFloatsPretty<'a>(serde_json::ser::PrettyFormatter<'a>);

impl serde_json::ser::Formatter for LanguageFloatsPretty<'_> {
    fn write_f32<W: std::io::Write + ?Sized>(
        &mut self,
        writer: &mut W,
        value: f32,
    ) -> std::io::Result<()> {
        write_language_float(writer, f64::from(value))
    }

    fn write_f64<W: std::io::Write + ?Sized>(
        &mut self,
        writer: &mut W,
        value: f64,
    ) -> std::io::Result<()> {
        write_language_float(writer, value)
    }

    fn begin_array<W: std::io::Write + ?Sized>(&mut self, writer: &mut W) -> std::io::Result<()> {
        self.0.begin_array(writer)
    }

    fn end_array<W: std::io::Write + ?Sized>(&mut self, writer: &mut W) -> std::io::Result<()> {
        self.0.end_array(writer)
    }

    fn begin_array_value<W: std::io::Write + ?Sized>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> std::io::Result<()> {
        self.0.begin_array_value(writer, first)
    }

    fn end_array_value<W: std::io::Write + ?Sized>(
        &mut self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        self.0.end_array_value(writer)
    }

    fn begin_object<W: std::io::Write + ?Sized>(&mut self, writer: &mut W) -> std::io::Result<()> {
        self.0.begin_object(writer)
    }

    fn end_object<W: std::io::Write + ?Sized>(&mut self, writer: &mut W) -> std::io::Result<()> {
        self.0.end_object(writer)
    }

    fn begin_object_key<W: std::io::Write + ?Sized>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> std::io::Result<()> {
        self.0.begin_object_key(writer, first)
    }

    fn begin_object_value<W: std::io::Write + ?Sized>(
        &mut self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        self.0.begin_object_value(writer)
    }

    fn end_object_value<W: std::io::Write + ?Sized>(
        &mut self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        self.0.end_object_value(writer)
    }
}

/// Serializes `value` into `sink` in the language's number spelling.
fn serialize_language_json<W: std::io::Write>(
    sink: W,
    value: &serde_json::Value,
    pretty: bool,
) -> Result<(), serde_json::Error> {
    use serde::Serialize as _;
    if pretty {
        let formatter = LanguageFloatsPretty(serde_json::ser::PrettyFormatter::new());
        let mut serializer = serde_json::Serializer::with_formatter(sink, formatter);
        value.serialize(&mut serializer)
    } else {
        let mut serializer = serde_json::Serializer::with_formatter(sink, LanguageFloatsCompact);
        value.serialize(&mut serializer)
    }
}

fn render_json_direct_bytes(value: &serde_json::Value, pretty: bool) -> Vec<u8> {
    // A recursive exact-size pass formats every number and walks the complete
    // tree before serde immediately repeats the work. Start large enough to
    // avoid churn for ordinary documents and let the builder double for large
    // payloads. Peak growth stays bounded while serialization remains one pass.
    let mut writer = RuntimeJsonWriter::new(64 * 1024);
    let result = serialize_language_json(&mut writer, value, pretty);
    if result.is_err() {
        return Vec::new();
    }
    writer.bytes
}

/// Renders a document in the language's one JSON form - keys in order,
/// numbers and strings as `json::encode` writes them - whatever text it was
/// parsed from, so every tier renders a parsed document identically.
fn render_json_handle(json: &GosJson, pretty: bool) -> *mut c_char {
    alloc_cstring(&render_json_bytes(json, pretty))
}

/// The JSON text of the value `j` names, for a typed decode of it: a value
/// read from a document as the document spells it, a built one rendered,
/// and `null` for none.
///
/// # Safety
///
/// `j` is null or a live JSON handle for the whole call.
pub(crate) unsafe fn json_value_text(j: *const GosJson) -> String {
    // SAFETY: the caller's contract.
    let Some(json) = (unsafe { json_handle(j) }) else {
        return "null".to_owned();
    };
    match json.json_ref().source_text() {
        Some(text) => text.to_owned(),
        None => String::from_utf8_lossy(&render_json_bytes(json, false)).into_owned(),
    }
}

/// The bytes [`render_json_handle`] makes its string of.
pub(crate) fn render_json_bytes(json: &GosJson, pretty: bool) -> Vec<u8> {
    if !pretty && json.built().is_some() {
        let mut out = Vec::with_capacity(4096);
        render_handle_compact(json, &mut out);
        return out;
    }
    render_ref_bytes(json.json_ref(), pretty)
}

/// Appends the compact rendering of the value `json` reads: a built node
/// renders its children where they lie, in the form its tree would take.
fn render_handle_compact(json: &GosJson, out: &mut Vec<u8>) {
    match json.built() {
        Some(JsonNode::Array(items)) => {
            out.push(b'[');
            for (at, item) in items.iter().enumerate() {
                if at > 0 {
                    out.push(b',');
                }
                render_handle_compact(item, out);
            }
            out.push(b']');
        }
        Some(JsonNode::Object(members)) => {
            out.push(b'{');
            for (at, (name, value)) in members.iter().enumerate() {
                if at > 0 {
                    out.push(b',');
                }
                match name {
                    JsonKey::Owned(name) => render_string_compact(name, out),
                    JsonKey::Parsed(key) => render_handle_compact(key, out),
                }
                out.push(b':');
                render_handle_compact(value, out);
            }
            out.push(b'}');
        }
        None => render_ref_compact(json.json_ref(), out),
    }
}

/// Appends `text` as a JSON string, escaped as a tree's rendering escapes it.
fn render_string_compact(text: &str, out: &mut Vec<u8>) {
    use serde::Serialize as _;
    let mut serializer =
        serde_json::Serializer::with_formatter(HtmlSafeVec(out), LanguageFloatsCompact);
    // Writing to a vector cannot fail.
    let _ = text.serialize(&mut serializer);
}

/// Appends the compact rendering of one value that is not a built node.
fn render_ref_compact(value: JsonRef<'_>, out: &mut Vec<u8>) {
    match value {
        JsonRef::Tape(doc, index) => {
            let mark = out.len();
            if render_tape_compact(doc, index, out) {
                return;
            }
            out.truncate(mark);
            out.extend_from_slice(&render_ref_bytes(value, false));
        }
        JsonRef::Value(tree) => {
            // Writing to a vector cannot fail.
            let _ = serialize_language_json(HtmlSafeVec(out), tree, false);
        }
    }
}

/// The rendering of one value: a value read from a document streams from
/// its text, a built one serializes its tree.
fn render_ref_bytes(value: JsonRef<'_>, pretty: bool) -> Vec<u8> {
    let Some(text) = value.source_text() else {
        return render_json_direct_bytes(&value.as_value(), pretty);
    };
    if !pretty && let JsonRef::Tape(doc, index) = value {
        let mut out = Vec::with_capacity(text.len());
        if render_tape_compact(doc, index, &mut out) {
            return out;
        }
    }
    // The transcoder reads numbers as serde_json does, for which `-0` is a
    // float; the document's own tree holds it as the integer it is.
    if text.as_bytes().windows(2).any(|pair| pair == b"-0") {
        return render_json_direct_bytes(&value.as_value(), pretty);
    }
    let rendered = if pretty {
        transcode_canonical(
            text,
            LanguageFloatsPretty(serde_json::ser::PrettyFormatter::new()),
        )
    } else {
        transcode_canonical(text, LanguageFloatsCompact)
    };
    rendered.unwrap_or_default()
}

/// Writes the compact canonical rendering of node `index` of `doc` to `out`,
/// as [`transcode_canonical`] spells it: each object's members in key order
/// with the last of a repeated key kept, and strings HTML-safe. Answers
/// `false`, leaving `out` partly written, for a node of a kind it does not
/// know.
fn render_tape_compact(doc: &super::json_ref::ParsedTape, index: u32, out: &mut Vec<u8>) -> bool {
    use gossamer_core::json::TapeKind;
    let quoted = |index: u32, out: &mut Vec<u8>| {
        let span = doc.span(index).as_bytes();
        out.push(b'"');
        write_html_safe(&span[1..span.len() - 1], |part| out.extend_from_slice(part));
        out.push(b'"');
    };
    match doc.node(index).kind() {
        TapeKind::Null => out.extend_from_slice(b"null"),
        TapeKind::False => out.extend_from_slice(b"false"),
        TapeKind::True => out.extend_from_slice(b"true"),
        TapeKind::Int => push_i64(out, doc.tape().word(index).cast_signed()),
        TapeKind::Uint => push_u64(out, doc.tape().word(index)),
        TapeKind::Str => quoted(index, out),
        TapeKind::StrEscaped => render_string_compact(&doc.string(index), out),
        TapeKind::Float => {
            // Writing to a vector cannot fail.
            let _ = write_language_float(out, f64::from_bits(doc.tape().word(index)));
        }
        TapeKind::Array => {
            out.push(b'[');
            for (at, element) in doc.children(index).enumerate() {
                if at > 0 {
                    out.push(b',');
                }
                if !render_tape_compact(doc, element, out) {
                    return false;
                }
            }
            out.push(b']');
        }
        TapeKind::Object => {
            out.push(b'{');
            for (at, &key) in doc.members(index).iter().enumerate() {
                if at > 0 {
                    out.push(b',');
                }
                if doc.node(key).kind() == TapeKind::Str {
                    quoted(key, out);
                } else {
                    render_string_compact(&doc.string(key), out);
                }
                out.push(b':');
                if !render_tape_compact(doc, doc.tape().extent(key), out) {
                    return false;
                }
            }
            out.push(b'}');
        }
    }
    true
}

/// A handle onto `text`, a document [`gossamer_core::json::validate`]
/// accepted, read as `json::parse` reads one.
pub(crate) fn json_raw_handle(text: &str) -> *mut GosJson {
    // `text` passed the validator once, and a value inside a document is
    // within every limit the document was.
    let (text, tape) = gossamer_core::json::validate_to_tape(text.as_bytes())
        .expect("validated JSON must validate again");
    GosJson::parsed(text, tape)
}

/// Renders validated JSON `text` in the form serializing its
/// `serde_json::Value` writes - keys sorted with the last duplicate kept,
/// numbers and strings as that value holds them - streaming from the text
/// instead of building the tree, so rendering costs the output, not a tree
/// several times the document's size.
fn transcode_canonical<F: serde_json::ser::Formatter>(
    text: &str,
    formatter: F,
) -> Result<Vec<u8>, serde_json::Error> {
    use serde::de::DeserializeSeed as _;

    let mut sink = CanonicalSink {
        out: Vec::with_capacity(text.len()),
        formatter,
    };
    let mut deserializer = serde_json::Deserializer::from_str(text);
    deserializer.disable_recursion_limit();
    Transcode(&mut sink).deserialize(&mut deserializer)?;
    deserializer.end()?;
    Ok(sink.out)
}

/// Output of [`transcode_canonical`] and the formatter whose state (the
/// pretty form's indentation) spans the whole document.
struct CanonicalSink<F> {
    out: Vec<u8>,
    formatter: F,
}

/// `io::Write` over the output that keeps it HTML-safe, as
/// [`RuntimeJsonWriter`] does for a tree's rendering.
struct HtmlSafeVec<'a>(&'a mut Vec<u8>);

impl std::io::Write for HtmlSafeVec<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        write_html_safe(bytes, |part| self.0.extend_from_slice(part));
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<F: serde_json::ser::Formatter> CanonicalSink<F> {
    /// Applies one formatter step to the output.
    fn emit(
        &mut self,
        step: impl FnOnce(&mut F, &mut HtmlSafeVec<'_>) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        step(&mut self.formatter, &mut HtmlSafeVec(&mut self.out))
    }

    /// Writes `value` as a JSON string. Every formatter here escapes strings
    /// with serde_json's defaults, which a compact serializer applies.
    fn string(&mut self, value: &str) -> Result<(), serde_json::Error> {
        use serde::Serializer as _;
        (&mut serde_json::Serializer::new(HtmlSafeVec(&mut self.out))).serialize_str(value)
    }
}

/// One object member already written: its key, and the byte range of its
/// `key: value` text in the output.
struct Member<'de> {
    key: std::borrow::Cow<'de, str>,
    start: usize,
    end: usize,
}

/// Rewrites the members of the object whose text ends the output in key
/// order, keeping the last of equal keys, as a `serde_json::Map` holds them.
fn sort_members(out: &mut Vec<u8>, mut members: Vec<Member<'_>>) {
    let in_order = members.windows(2).all(|pair| pair[0].key < pair[1].key);
    if in_order {
        return;
    }
    let base = members[0].start;
    let separator = out[members[0].end..members[1].start].to_vec();
    let region = out.split_off(base);
    members.sort_by(|a, b| a.key.cmp(&b.key));
    let last_of_each = members
        .iter()
        .enumerate()
        .filter(|&(i, m)| members.get(i + 1).is_none_or(|next| next.key != m.key))
        .map(|(_, m)| m);
    for (i, member) in last_of_each.enumerate() {
        if i > 0 {
            out.extend_from_slice(&separator);
        }
        out.extend_from_slice(&region[member.start - base..member.end - base]);
    }
}

/// Deserializes one value from the text and writes it to the sink.
struct Transcode<'s, F>(&'s mut CanonicalSink<F>);

impl<'de, F: serde_json::ser::Formatter> serde::de::DeserializeSeed<'de> for Transcode<'_, F> {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

/// An object key, borrowed from the text unless it holds an escape.
struct KeySeed;

impl<'de> serde::de::DeserializeSeed<'de> for KeySeed {
    type Value = std::borrow::Cow<'de, str>;

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl<'de> serde::de::Visitor<'de> for KeySeed {
    type Value = std::borrow::Cow<'de, str>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("an object key")
    }

    fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E> {
        Ok(std::borrow::Cow::Borrowed(v))
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
        Ok(std::borrow::Cow::Owned(v.to_owned()))
    }
}

impl<'de, F: serde_json::ser::Formatter> serde::de::Visitor<'de> for Transcode<'_, F> {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<(), E> {
        self.0.emit(|f, w| f.write_null(w)).map_err(E::custom)
    }

    fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<(), E> {
        self.0.emit(|f, w| f.write_bool(w, v)).map_err(E::custom)
    }

    fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<(), E> {
        self.0.emit(|f, w| f.write_i64(w, v)).map_err(E::custom)
    }

    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<(), E> {
        self.0.emit(|f, w| f.write_u64(w, v)).map_err(E::custom)
    }

    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<(), E> {
        self.0.emit(|f, w| f.write_f64(w, v)).map_err(E::custom)
    }

    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<(), E> {
        self.0.string(v).map_err(E::custom)
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        use serde::de::Error as _;
        let sink = self.0;
        sink.emit(|f, w| f.begin_array(w))
            .map_err(A::Error::custom)?;
        let mut first = true;
        loop {
            // The separator goes out before the element is known to exist;
            // formatters keep no state for it, so an end takes it back.
            let separator_at = sink.out.len();
            sink.emit(|f, w| f.begin_array_value(w, first))
                .map_err(A::Error::custom)?;
            if seq.next_element_seed(Transcode(&mut *sink))?.is_none() {
                sink.out.truncate(separator_at);
                break;
            }
            sink.emit(|f, w| f.end_array_value(w))
                .map_err(A::Error::custom)?;
            first = false;
        }
        sink.emit(|f, w| f.end_array(w)).map_err(A::Error::custom)
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        use serde::de::Error as _;
        let sink = self.0;
        sink.emit(|f, w| f.begin_object(w))
            .map_err(A::Error::custom)?;
        let mut members = Vec::new();
        loop {
            let separator_at = sink.out.len();
            sink.emit(|f, w| f.begin_object_key(w, members.is_empty()))
                .map_err(A::Error::custom)?;
            let start = sink.out.len();
            let Some(key) = map.next_key_seed(KeySeed)? else {
                sink.out.truncate(separator_at);
                break;
            };
            sink.string(&key).map_err(A::Error::custom)?;
            sink.emit(|f, w| f.end_object_key(w))
                .map_err(A::Error::custom)?;
            sink.emit(|f, w| f.begin_object_value(w))
                .map_err(A::Error::custom)?;
            map.next_value_seed(Transcode(&mut *sink))?;
            sink.emit(|f, w| f.end_object_value(w))
                .map_err(A::Error::custom)?;
            members.push(Member {
                key,
                start,
                end: sink.out.len(),
            });
        }
        if members.len() > 1 {
            sort_members(&mut sink.out, members);
        }
        sink.emit(|f, w| f.end_object(w)).map_err(A::Error::custom)
    }
}

/// `json::render(value) -> String`. Always returns a non-null
/// C-string (empty on null input) into the GC arena.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_render(j: *const GosJson) -> *mut c_char {
    ffi_entry!({
        // SAFETY: `j` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `json_handle` accepts.
        let Some(json) = (unsafe { json_handle(j) }) else {
            return alloc_cstring(b"");
        };
        render_json_handle(json, false)
    })
}

/// `json::encode_pretty(value) -> String`. Two-space indented form of
/// `gos_rt_json_render`; the same HTML-safe escaping applies. Always
/// returns a non-null C-string (empty on null input) into the GC arena.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_render_pretty(j: *const GosJson) -> *mut c_char {
    ffi_entry!({
        // SAFETY: `j` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `json_handle` accepts.
        let Some(json) = (unsafe { json_handle(j) }) else {
            return alloc_cstring(b"");
        };
        render_json_handle(json, true)
    })
}

/// Display form of a `json::Value` for `println!("{}", val)`.
/// Strings are shown without JSON quotes; all other values use
/// their JSON representation so they stay machine-readable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_display(j: *const GosJson) -> *mut c_char {
    ffi_entry!({
        // SAFETY: `j` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `json_borrow` accepts.
        let Some(v) = (unsafe { json_borrow(j) }) else {
            return alloc_cstring(b"null");
        };
        // A top-level string or float displays as the plain value does,
        // which is how the bytecode VM carries a scalar read from a document.
        if let Some(s) = v.string() {
            return alloc_cstring(s.as_bytes());
        }
        if let Some(Num::Float(x)) = v.number() {
            return alloc_cstring(crate::builtins::f64_display(
                x,
                &mut crate::builtins::FloatText::new(),
            ));
        }
        alloc_cstring(&render_ref_bytes(v, false))
    })
}

/// Debug form of a `json::Value` for `{:?}` inside an `Option`/`Result`
/// payload: strings keep their JSON quotes, matching the VM's Debug
/// rendering, where Display strips them from a top-level string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_debug(j: *const GosJson) -> *mut c_char {
    ffi_entry!({
        // SAFETY: `j` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `json_borrow` accepts.
        let Some(v) = (unsafe { json_borrow(j) }) else {
            return alloc_cstring(b"null");
        };
        alloc_cstring(&render_ref_bytes(v, false))
    })
}

/// `value.get(key) -> json::Value`. Returns a fresh `GosJson*`
/// holding the field's value, or a JSON-null node when the
/// receiver is not an object or the field is missing. Nested
/// chains (`root.latency.low_ms`) work because each call returns
/// a real handle the next call can dereference. The child handle
/// shares the parent's `Arc<Value>` tree (no deep clone).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_get(j: *const GosJson, key: *const c_char) -> *mut GosJson {
    ffi_entry!({
        // SAFETY: `j` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `json_handle` accepts.
        let Some(parent) = (unsafe { json_handle(j) }) else {
            return GosJson::null_ptr();
        };
        let key_bytes: &[u8] = if key.is_null() {
            b""
        } else {
            // SAFETY: `key` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_bytes(key) }
        };
        let Ok(key_str) = std::str::from_utf8(key_bytes) else {
            return GosJson::null_ptr();
        };
        if let Some(node) = parent.built() {
            return node
                .member(key_str)
                .map_or_else(GosJson::null_ptr, |child| json_box(child.share()));
        }
        match parent.json_ref().get(key_str) {
            Some(child) => parent.child(child),
            None => GosJson::null_ptr(),
        }
    })
}

/// `value.at(idx) -> json::Value`. Sub-array index; child handle
/// shares the parent's tree.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_at(j: *const GosJson, idx: i64) -> *mut GosJson {
    ffi_entry!({
        // SAFETY: `j` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `json_handle` accepts.
        let Some(parent) = (unsafe { json_handle(j) }) else {
            return GosJson::null_ptr();
        };
        if idx < 0 {
            return GosJson::null_ptr();
        }
        if let Some(node) = parent.built() {
            return node
                .element(idx as usize)
                .map_or_else(GosJson::null_ptr, |child| json_box(child.share()));
        }
        match parent.json_ref().at(idx as usize) {
            Some(child) => parent.child(child),
            None => GosJson::null_ptr(),
        }
    })
}

/// `json::at(value, index) -> Option<json::Value>`: the element, sharing the
/// parent's tree, or `None` past the end and for a value that is not an
/// array.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_at_opt(j: *const GosJson, idx: i64) -> i128 {
    ffi_entry!({
        // SAFETY: `j` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `json_handle` accepts.
        let Some(parent) = (unsafe { json_handle(j) }) else {
            return gos_rt_result_new(1, 0);
        };
        if let Some(node) = parent.built() {
            let element = usize::try_from(idx).ok().and_then(|idx| node.element(idx));
            return match element {
                Some(child) => gos_rt_result_new(0, json_box(child.share()) as i64),
                None => gos_rt_result_new(1, 0),
            };
        }
        let element = usize::try_from(idx)
            .ok()
            .filter(|_| parent.json_ref().is_array())
            .and_then(|idx| parent.json_ref().at(idx));
        match element {
            Some(child) => gos_rt_result_new(0, parent.child(child) as i64),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// `json::len(value) -> Option<i64>`: the element or member count of an
/// array or object, `None` for any other value, as `json::keys` answers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_len_opt(j: *const GosJson) -> i128 {
    ffi_entry!({
        // SAFETY: `j` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `json_borrow` accepts.
        // SAFETY: as above.
        if let Some(node) = unsafe { json_built(j) } {
            return gos_rt_result_new(0, i64::try_from(node.len()).unwrap_or(i64::MAX));
        }
        // SAFETY: as above.
        match unsafe { json_borrow(j) } {
            Some(v) if v.is_array() || v.keys().is_some() => {
                gos_rt_result_new(0, i64::try_from(v.len()).unwrap_or(i64::MAX))
            }
            _ => gos_rt_result_new(1, 0),
        }
    })
}

/// `value.len() -> i64` for arrays and objects; 0 elsewhere.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_len(j: *const GosJson) -> i64 {
    ffi_entry!({
        // SAFETY: `j` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `json_borrow` accepts.
        if let Some(node) = unsafe { json_built(j) } {
            return node.len() as i64;
        }
        // SAFETY: as above.
        let Some(v) = (unsafe { json_borrow(j) }) else {
            return 0;
        };
        v.len() as i64
    })
}

/// `value.is_null() -> bool` (returns 1/0 i32, the codegen ABI).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_is_null(j: *const GosJson) -> i32 {
    ffi_entry!({
        // SAFETY: `j` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `json_borrow` accepts.
        if unsafe { json_built(j) }.is_some() {
            return 0;
        }
        // SAFETY: as above.
        match unsafe { json_borrow(j) } {
            Some(v) => i32::from(v.is_null()),
            None => 1,
        }
    })
}

/// `value.as_i64() -> i64`. JSON numbers convert; everything else
/// returns 0 (matches the interpreter's `unwrap_or(0)` shape).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_as_i64(j: *const GosJson) -> i64 {
    ffi_entry!({
        // SAFETY: `j` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `json_borrow` accepts.
        let Some(v) = (unsafe { json_borrow(j) }) else {
            return 0;
        };
        if let Some(n) = v.number() {
            n.as_i64().unwrap_or_else(|| n.as_f64() as i64)
        } else if let Some(b) = v.as_bool() {
            i64::from(b)
        } else {
            v.string().and_then(|s| s.parse::<i64>().ok()).unwrap_or(0)
        }
    })
}

/// `value.as_f64() -> f64`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_as_f64(j: *const GosJson) -> f64 {
    ffi_entry!({
        // SAFETY: `j` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `json_borrow` accepts.
        let Some(v) = (unsafe { json_borrow(j) }) else {
            return 0.0;
        };
        if let Some(n) = v.number() {
            n.as_f64()
        } else if let Some(b) = v.as_bool() {
            f64::from(u8::from(b))
        } else {
            v.string()
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0)
        }
    })
}

/// `value.as_str() -> String`. Strings round-trip; non-string
/// values render through serde_json::to_string so users can still
/// log them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_as_str(j: *const GosJson) -> *mut c_char {
    ffi_entry!({
        // SAFETY: `j` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `json_borrow` accepts.
        let Some(v) = (unsafe { json_borrow(j) }) else {
            return alloc_cstring(b"");
        };
        if let Some(s) = v.string() {
            alloc_cstring(s.as_bytes())
        } else {
            let rendered = serde_json::to_string(&v.as_value()).unwrap_or_default();
            alloc_cstring(rendered.as_bytes())
        }
    })
}

/// `value.as_i64() -> Option<i64>` - strict: `Some` only for a JSON
/// integer (or integer-valued number), `None` otherwise. This is the
/// shape the auto-derived `from_json` relies on (`match json::as_i64(x)
/// { Some(v) => v, None => Err }`); a coercing i64 return made every
/// non-integer field silently parse, so type validation never failed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_as_i64_opt(j: *const GosJson) -> i128 {
    ffi_entry!({
        // SAFETY: `j` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `json_borrow` accepts.
        match unsafe { json_borrow(j) }.and_then(JsonRef::number) {
            Some(n) => {
                match n
                    .as_i64()
                    .or_else(|| gossamer_core::json::integral_i64(n.as_f64()))
                {
                    Some(i) => gos_rt_result_new(0, i),
                    None => gos_rt_result_new(1, 0),
                }
            }
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// `json::as_u64(value) -> Option<u64>`: the integer when it is non-negative
/// and fits a `u64`, the payload word holding its bits.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_as_u64_opt(j: *const GosJson) -> i128 {
    ffi_entry!({
        // SAFETY: `j` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `json_borrow` accepts.
        let n = unsafe { json_borrow(j) }
            .and_then(JsonRef::number)
            .and_then(|n| {
                n.as_u64()
                    .or_else(|| gossamer_core::json::integral_u64(n.as_f64()))
            });
        match n {
            Some(n) => gos_rt_result_new(0, n as i64),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// `value.as_f64() -> Option<f64>` - `Some` for any JSON number,
/// `None` otherwise.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_as_f64_opt(j: *const GosJson) -> i128 {
    ffi_entry!({
        // SAFETY: `j` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `json_borrow` accepts.
        match unsafe { json_borrow(j) }.and_then(JsonRef::number) {
            Some(n) => gos_rt_result_new_f64(0, n.as_f64()),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// `value.as_str() -> Option<String>` - `Some` only for a JSON
/// string, `None` otherwise.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_as_str_opt(j: *const GosJson) -> i128 {
    ffi_entry!({
        // SAFETY: `j` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `json_borrow` accepts.
        match unsafe { json_borrow(j) }.and_then(JsonRef::string) {
            Some(s) => {
                let cs = alloc_cstring(s.as_bytes());
                gos_rt_result_new(0, cs as i64)
            }
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// `value.as_bool() -> bool`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_as_bool(j: *const GosJson) -> i32 {
    ffi_entry!({
        // SAFETY: `j` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `json_borrow` accepts.
        let Some(v) = (unsafe { json_borrow(j) }) else {
            return 0;
        };
        let truthy = v.as_bool().unwrap_or(false)
            || v.number().is_some_and(|n| n.as_f64() != 0.0)
            || v.string_is_empty() == Some(false);
        i32::from(truthy)
    })
}

/// `json::as_bool(value) -> Option<bool>` - `Some(b)` only when the
/// value is a JSON boolean, else `None`. Result-shaped (disc 0 =
/// Some, disc 1 = None) to match the bytecode VM's `Option<bool>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_as_bool_opt(j: *const GosJson) -> i128 {
    ffi_entry!({
        // SAFETY: `j` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `json_borrow` accepts.
        match unsafe { json_borrow(j) }.and_then(JsonRef::as_bool) {
            Some(b) => gos_rt_result_new(0, i64::from(b)),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// Identity helper for `json::as_array` / similar type
/// assertions - the runtime doesn't keep separate array vs
/// object handles, so the as_* coercions just thread the
/// receiver through unchanged. Lets MIR lowering route these
/// names without special-casing them at the call site.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_identity(j: *mut GosJson) -> *mut GosJson {
    ffi_entry!({ j })
}

/// `json::get(value, key) -> Option<json::Value>`. Wraps
/// `gos_rt_json_get`'s null-on-miss result in the standard
/// `*mut GosResult` Option shape (`disc 0 = Some, disc 1 = None`)
/// so user-level `match` / `if let` / `is_some` reads the right
/// discriminant. The bare `gos_rt_json_get` survives for the MIR
/// field-access lowering of `root.a.b.c`, which threads raw
/// `*mut GosJson` pointers through chained calls.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_get_opt(j: *const GosJson, key: *const c_char) -> i128 {
    ffi_entry!({
        // SAFETY: `j` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `json_handle` accepts.
        let Some(parent) = (unsafe { json_handle(j) }) else {
            return gos_rt_result_new(1, 0);
        };
        let key_bytes: &[u8] = if key.is_null() {
            b""
        } else {
            // SAFETY: `key` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_bytes(key) }
        };
        let Ok(key_str) = std::str::from_utf8(key_bytes) else {
            return gos_rt_result_new(1, 0);
        };
        if let Some(node) = parent.built() {
            return match node.member(key_str) {
                Some(child) => gos_rt_result_new(0, json_box(child.share()) as i64),
                None => gos_rt_result_new(1, 0),
            };
        }
        match parent.json_ref().get(key_str) {
            Some(child) => gos_rt_result_new(0, parent.child(child) as i64),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// `json::pointer(value, pointer) -> Option<json::Value>`: the value an RFC
/// 6901 JSON Pointer names, sharing the parent's tree.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_pointer_opt(
    j: *const GosJson,
    pointer: *const c_char,
) -> i128 {
    ffi_entry!({
        // SAFETY: `j` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `json_handle` accepts.
        let Some(parent) = (unsafe { json_handle(j) }) else {
            return gos_rt_result_new(1, 0);
        };
        let bytes: &[u8] = if pointer.is_null() {
            b""
        } else {
            // SAFETY: `pointer` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_bytes(pointer) }
        };
        let Ok(pointer) = std::str::from_utf8(bytes) else {
            return gos_rt_result_new(1, 0);
        };
        match parent.json_ref().pointer(pointer) {
            Some(child) => gos_rt_result_new(0, parent.child(child) as i64),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// `json::keys(value) -> Option<[String]>`. Returns `Some(vec)`
/// for objects (keys in declaration order), `None` for any other
/// shape - pinned by `malformed_json_returns_none_not_segfault`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_keys_opt(j: *const GosJson) -> i128 {
    ffi_entry!({
        // SAFETY: `j` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `json_borrow` accepts.
        let keys = match unsafe { json_built(j) } {
            Some(JsonNode::Object(members)) => Some(
                members
                    .iter()
                    .map(|(name, _)| name.text())
                    .collect::<Vec<_>>(),
            ),
            Some(JsonNode::Array(_)) => None,
            // SAFETY: as above.
            None => match unsafe { json_borrow(j) } {
                Some(v) => v.keys(),
                None => return gos_rt_result_new(1, 0),
            },
        };
        match keys {
            Some(keys) => {
                // STRING-typed 8-byte slots (cstring pointers): the vec
                // owns each fresh key string, so `gos_rt_vec_free`
                // reclaims them even when a consumer loop breaks early.
                // `serde_json::Map::len` is exact, so build the runtime
                // vector at its final capacity. This avoids repeated copies
                // of key pointers and extra arena/global allocations for
                // object-heavy JSON responses.
                let vec_ptr = {
                    crate::c_abi::vec::gos_rt_vec_with_capacity_typed(
                        8,
                        keys.len().min(i64::MAX as usize) as i64,
                        crate::c_abi::vec::vec_elem_kind::STRING,
                    )
                };
                for k in keys {
                    let cs = alloc_cstring(k.as_bytes()) as i64;
                    // SAFETY: `vec_ptr` is the fresh key vector made above, or null, which
                    // `gos_rt_vec_push` accepts, and `cs` is one 8-byte element.
                    unsafe {
                        gos_rt_vec_push(vec_ptr, std::ptr::addr_of!(cs).cast::<u8>());
                    }
                }
                gos_rt_result_new(0, vec_ptr as i64)
            }
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// `json::as_array(value) -> Option<[json::Value]>`. Returns
/// `Some(vec)` of element-pointers for an array node, `None`
/// otherwise. Each element is materialised as a fresh `GosJson*`
/// so the receiver can be dropped independently.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_as_array_opt(j: *const GosJson) -> i128 {
    ffi_entry!({
        // SAFETY: `j` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `json_handle` accepts.
        let Some(parent) = (unsafe { json_handle(j) }) else {
            return gos_rt_result_new(1, 0);
        };
        if let Some(node) = parent.built() {
            let JsonNode::Array(items) = node else {
                return gos_rt_result_new(1, 0);
            };
            let vec_ptr = crate::c_abi::vec::gos_rt_vec_with_capacity_typed(
                8,
                items.len().min(i64::MAX as usize) as i64,
                crate::c_abi::vec::vec_elem_kind::JSON,
            );
            for item in items {
                let elem = json_box(item.share()) as i64;
                // SAFETY: `vec_ptr` is the fresh element vector made above, or null, which
                // `gos_rt_vec_push` accepts, and `elem` is one 8-byte element.
                unsafe {
                    gos_rt_vec_push(vec_ptr, std::ptr::addr_of!(elem).cast::<u8>());
                }
            }
            return gos_rt_result_new(0, vec_ptr as i64);
        }
        match parent.json_ref().items() {
            Some(items) => {
                // Each returned child handle needs one pointer slot. Reserve
                // once from the source array's exact length instead of
                // growing through every capacity tier.
                let vec_ptr = {
                    crate::c_abi::vec::gos_rt_vec_with_capacity_typed(
                        8,
                        items.len().min(i64::MAX as usize) as i64,
                        crate::c_abi::vec::vec_elem_kind::JSON,
                    )
                };
                for item in items {
                    // Each element shares the parent's `Arc<Value>`
                    // tree - no deep clone, no per-element leak of a
                    // freshly-boxed Value.
                    let elem = parent.child(item) as i64;
                    // SAFETY: `vec_ptr` is the fresh element vector made above, or null, which
                    // `gos_rt_vec_push` accepts, and `elem` is one 8-byte element.
                    unsafe {
                        gos_rt_vec_push(vec_ptr, std::ptr::addr_of!(elem).cast::<u8>());
                    }
                }
                gos_rt_result_new(0, vec_ptr as i64)
            }
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// `json::Value::String(s)` constructor.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_value_string(s: *const c_char) -> *mut GosJson {
    ffi_entry!({
        let text = if s.is_null() {
            String::new()
        } else {
            // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
            unsafe { crate::c_abi::gos_str_arg_string(s) }
        };
        GosJson::into_raw(serde_json::Value::String(text))
    })
}

/// `json::Value::Int(n)` constructor.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_json_value_int(n: i64) -> *mut GosJson {
    ffi_entry!({ GosJson::into_raw(serde_json::Value::Number(n.into())) })
}

/// `json::Value` integer constructor for a word declared `u64` / `usize`,
/// which reads as unsigned.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_json_value_uint(n: i64) -> *mut GosJson {
    ffi_entry!({ GosJson::into_raw(serde_json::Value::Number((n as u64).into())) })
}

/// The `json::Value` of a 128-bit integer's `bits`: a number when it fits
/// 64 bits, else a string of its digits, as the typed encoder writes it.
fn wide_json_value(bits: u128, unsigned: bool) -> serde_json::Value {
    if unsigned {
        u64::try_from(bits).map_or_else(
            |_| serde_json::Value::String(bits.to_string()),
            |n| serde_json::Value::Number(n.into()),
        )
    } else {
        let value = bits.cast_signed();
        if let Ok(n) = i64::try_from(value) {
            serde_json::Value::Number(n.into())
        } else if let Ok(n) = u64::try_from(value) {
            serde_json::Value::Number(n.into())
        } else {
            serde_json::Value::String(value.to_string())
        }
    }
}

/// `json::Value` constructor for an `i128`, passed as its low and high words.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_json_value_i128(low: i64, high: i64) -> *mut GosJson {
    ffi_entry!({
        let bits = super::concat::wide_from_words(low.cast_unsigned(), high.cast_unsigned());
        GosJson::into_raw(wide_json_value(bits, false))
    })
}

/// `json::Value` constructor for a `u128`, passed as its low and high words.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_json_value_u128(low: i64, high: i64) -> *mut GosJson {
    ffi_entry!({
        let bits = super::concat::wide_from_words(low.cast_unsigned(), high.cast_unsigned());
        GosJson::into_raw(wide_json_value(bits, true))
    })
}

/// `json::Value::Bool(b)` constructor.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_json_value_bool(b: i32) -> *mut GosJson {
    ffi_entry!({ GosJson::into_raw(serde_json::Value::Bool(b != 0)) })
}

/// `json::Value::Float(x)` constructor used by `json::render` on
/// struct fields of type `f64`.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_json_value_float(x: f64) -> *mut GosJson {
    ffi_entry!({
        // JSON has no NaN or infinity, so such a float is `null`.
        let value = serde_json::Number::from_f64(x)
            .map_or(serde_json::Value::Null, serde_json::Value::Number);
        GosJson::into_raw(value)
    })
}

/// A JSON number from an `f32` held at double width, spelled with the
/// single-precision value's digits.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_value_float32(x: f64) -> *mut GosJson {
    gos_rt_json_value_float(crate::builtins::f32_as_decimal_double(x))
}

/// `json::Value::Null` constructor.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_json_value_null() -> *mut GosJson {
    ffi_entry!({ GosJson::null_ptr() })
}

/// `json::Value::Array(vec)` constructor. Takes a `*mut GosVec` of
/// `*mut GosJson` element pointers and rebuilds a real
/// `serde_json::Value::Array`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_value_array(vec: *const GosVec) -> *mut GosJson {
    ffi_entry!({
        // SAFETY: `vec` is this shim's argument, null or a live `Vec<json::Value>` (C-ABI
        // contract).
        let items = unsafe { crate::c_abi::vec::VecView::of(vec) };
        let out: Vec<GosJson> = items.map_or_else(Vec::new, |items| {
            (0..items.len())
                .map(|i| {
                    // SAFETY: each element of a `Vec<json::Value>` is a live handle or null
                    // (C-ABI contract), which `share_json_handle` accepts.
                    unsafe { share_json_handle(items.pointer_at::<GosJson>(i)) }
                })
                .collect()
        });
        GosJson::from_node(JsonNode::Array(out))
    })
}

/// Builds a `json::Value::Array` from a Gossamer `Vec` of scalar
/// elements. `kind` selects how each 8-byte slot is read:
/// 0 = i64, 1 = f64 (bit pattern), 2 = String (`*const c_char`),
/// 3 = bool, 4 = an integer declared `u64` / `usize`, 5 = an `f32` at double
/// width. Used by `json::encode([…])` on a scalar array, where
/// the MIR has a typed scalar `*GosVec` rather than a Vec of
/// pre-boxed `*GosJson` pointers (the shape `gos_rt_json_value_array`
/// expects).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_array_from_scalar_vec(
    vec: *const GosVec,
    kind: i64,
) -> *mut GosJson {
    ffi_entry!({
        let out: Vec<serde_json::Value> = if kind == 2 {
            // SAFETY: a kind-2 `vec` is this shim's argument, null or a live `Vec<String>` (C-ABI
            // contract).
            unsafe { crate::c_abi::vec::StrVecView::of(vec) }.map_or_else(Vec::new, |items| {
                items.texts().map(serde_json::Value::String).collect()
            })
        } else {
            // SAFETY: `vec` is this shim's argument, null or a live `Vec` (C-ABI contract). Each
            // element reads at the width its header declares, so a byte-packed `Vec<u8>` or
            // `Vec<bool>` answers its own values.
            unsafe { crate::c_abi::vec::VecView::of(vec) }.map_or_else(Vec::new, |items| {
                items.words().map(|word| scalar_json(kind, word)).collect()
            })
        };
        GosJson::into_raw(serde_json::Value::Array(out))
    })
}

/// The JSON value a scalar slot word spells under `kind`: `1` an `f64`'s bits,
/// `3` a `bool`, `4` a `u64`, `5` an `f32` at double width, anything else an
/// `i64`.
fn scalar_json(kind: i64, word: i64) -> serde_json::Value {
    match kind {
        1 => serde_json::Number::from_f64(f64::from_bits(word as u64))
            .map_or(serde_json::Value::Null, serde_json::Value::Number),
        3 => serde_json::Value::Bool(word != 0),
        4 => serde_json::Value::Number((word as u64).into()),
        5 => serde_json::Number::from_f64(crate::builtins::f32_as_decimal_double(f64::from_bits(
            word as u64,
        )))
        .map_or(serde_json::Value::Null, serde_json::Value::Number),
        _ => serde_json::Value::Number(word.into()),
    }
}

/// A JSON object of the `n` pairs in the flat `[k0, v0, k1, v1, ..]` words at
/// `pairs`, each value copied out of its handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_value_object_n(n: i64, pairs: *const i64) -> *mut GosJson {
    ffi_entry!({
        let mut out = serde_json::Map::new();
        let n = usize::try_from(n.max(0)).unwrap_or(0);
        if !pairs.is_null() && n > 0 {
            // SAFETY: `pairs` is non-null (checked above) and addresses `n` name/value word pairs
            // (C-ABI contract).
            let slice = unsafe { std::slice::from_raw_parts(pairs, n * 2) };
            for chunk in slice.chunks_exact(2) {
                let key_ptr = chunk[0] as *const c_char;
                let val_ptr = chunk[1] as *mut GosJson;
                let key = if key_ptr.is_null() {
                    String::new()
                } else {
                    // SAFETY: `key_ptr` is a non-null name word, a live string body (C-ABI
                    // contract).
                    unsafe { crate::c_abi::gos_str_arg_string(key_ptr) }
                };
                // SAFETY: each value word is a live handle or null (C-ABI contract), which
                // `json_borrow` accepts.
                let v = if let Some(v) = unsafe { json_borrow(val_ptr) } {
                    v.to_value()
                } else {
                    serde_json::Value::Null
                };
                out.insert(key, v);
            }
        }
        GosJson::into_raw(serde_json::Value::Object(out))
    })
}

/// `json::Value::object(pairs)`: a JSON object of a vector of
/// `(String, json::Value)` pairs, each value copied out of its handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_value_object(vec: *const GosVec) -> *mut GosJson {
    // SAFETY: `vec` is this shim's argument, live for the call (C-ABI contract) or null, which
    // `gos_rt_json_value_object_keyed` accepts.
    unsafe { gos_rt_json_value_object_keyed(vec, 0) }
}

/// Spells a builder pair's key word as an object member name, the way a map
/// of that key type renders its keys: `0` a borrowed C string, `1` an `i64`,
/// `2` a word declared `u64` / `usize`, `3` a `bool`, `4` a `char`.
///
/// # Safety
/// For kind `0`, `word` must be null or a live NUL-terminated string.
unsafe fn object_member_name(word: i64, key_kind: i64) -> String {
    match key_kind {
        1 => word.to_string(),
        2 => (word as u64).to_string(),
        3 => (word != 0).to_string(),
        4 => u32::try_from(word)
            .ok()
            .and_then(char::from_u32)
            .map_or_else(String::new, String::from),
        _ => {
            let key_ptr = word as *const c_char;
            if key_ptr.is_null() {
                String::new()
            } else {
                // SAFETY: `key_ptr` is non-null (checked above), and this `unsafe fn`'s caller
                // passes a live string for kind `0`.
                unsafe { crate::c_abi::gos_str_arg_string(key_ptr) }
            }
        }
    }
}

/// [`gos_rt_json_value_object`] over pairs whose key words are of the kind
/// `object_member_name` names.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_value_object_keyed(
    vec: *const GosVec,
    key_kind: i64,
) -> *mut GosJson {
    ffi_entry!({
        let mut out: Vec<(String, GosJson)> = Vec::new();
        if !vec.is_null() {
            // SAFETY: `vec` is non-null (checked above) and live for the call (C-ABI contract).
            let header = unsafe { &*vec };
            let pair_count = object_pair_count(header);
            if pair_count > 0 {
                // SAFETY: `object_pair_count` answers a non-zero count only for a non-null
                // buffer holding that many name/value word pairs.
                let pairs = unsafe {
                    std::slice::from_raw_parts(header.ptr.cast::<[i64; 2]>(), pair_count)
                };
                out.reserve(pair_count);
                for pair in pairs {
                    let val_ptr = pair[1] as *const GosJson;
                    // SAFETY: a pair's name word is of the kind `key_kind` names (this shim's
                    // contract).
                    let key = unsafe { object_member_name(pair[0], key_kind) };
                    // SAFETY: each value word is a live handle or null (C-ABI contract), which
                    // `share_json_handle` accepts.
                    out.push((key, unsafe { share_json_handle(val_ptr) }));
                }
            }
        }
        GosJson::from_node(JsonNode::object(out))
    })
}

/// A compact JSON document written one token at a time by the compiled
/// encoder of a typed value: the sink and escaping are the tree renderer's,
/// so the bytes are the ones `gos_rt_json_render` answers for the same
/// value, and the open containers are tracked here so each token knows
/// whether a comma precedes it.
pub struct JsonTokenWriter {
    sink: RuntimeJsonWriter,
    /// One entry per open container: whether it is an array, and whether its
    /// next member is the first.
    open: Vec<(bool, bool)>,
    /// Indented form, matching `serde_json::to_writer_pretty`: two spaces per
    /// level, a newline before every member, and an empty container written
    /// without one.
    pretty: bool,
}

impl JsonTokenWriter {
    /// Writes the newline and indent that precede a member at the current
    /// depth. Nothing in compact form.
    fn newline_indent(&mut self) {
        if !self.pretty {
            return;
        }
        self.sink.append(b"\n");
        for _ in 0..self.open.len() {
            self.sink.append(b"  ");
        }
    }

    /// Separates a value from the one before it inside an array. An object
    /// member's separator is written with its key.
    fn begin_value(&mut self) {
        if let Some((true, first)) = self.open.last_mut() {
            let separate = !*first;
            *first = false;
            if separate {
                self.sink.append(b",");
            }
            self.newline_indent();
        }
    }

    /// Closes the innermost container: an empty one keeps its delimiters
    /// together, a populated one puts the closer on its own line.
    fn end_container(&mut self, close: &[u8]) {
        let was_empty = matches!(self.open.last(), Some(&(_, first)) if first);
        self.open.pop();
        if self.pretty && !was_empty {
            self.sink.append(b"\n");
            for _ in 0..self.open.len() {
                self.sink.append(b"  ");
            }
        }
        self.sink.append(close);
    }

    fn write_escaped(&mut self, text: &str) {
        self.sink.append(b"\"");
        crate::c_abi::json_escape::json_escape_with(text.as_bytes(), |run| self.sink.append(run));
        self.sink.append(b"\"");
    }
}

/// The writer `w` names, or `None` for null.
///
/// # Safety
/// `w` is null or a live writer nothing else accesses for `'a`.
unsafe fn token_writer<'a>(w: *mut JsonTokenWriter) -> Option<&'a mut JsonTokenWriter> {
    if w.is_null() {
        None
    } else {
        // SAFETY: `w` is non-null (checked above), and this `unsafe fn`'s caller passes a live
        // writer nothing else accesses meanwhile.
        Some(unsafe { &mut *w })
    }
}

/// Opens a compact JSON document for the token writers below; closed by
/// `gos_rt_json_writer_finish`.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_json_writer_new() -> *mut JsonTokenWriter {
    ffi_entry!({
        Box::into_raw(Box::new(JsonTokenWriter {
            sink: RuntimeJsonWriter::new(64 * 1024),
            open: Vec::new(),
            pretty: false,
        }))
    })
}

/// Opens an indented JSON document, in the form
/// `gos_rt_json_render_pretty` answers.
#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_json_writer_new_pretty() -> *mut JsonTokenWriter {
    ffi_entry!({
        Box::into_raw(Box::new(JsonTokenWriter {
            sink: RuntimeJsonWriter::new(64 * 1024),
            open: Vec::new(),
            pretty: true,
        }))
    })
}

/// Writes `{` as the next value and opens the object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_writer_begin_object(w: *mut JsonTokenWriter) {
    ffi_entry!({
        // SAFETY: `w` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `token_writer` accepts.
        if let Some(writer) = unsafe { token_writer(w) } {
            writer.begin_value();
            writer.sink.append(b"{");
            writer.open.push((false, true));
        }
    });
}

/// Closes the innermost object with `}`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_writer_end_object(w: *mut JsonTokenWriter) {
    ffi_entry!({
        // SAFETY: `w` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `token_writer` accepts.
        if let Some(writer) = unsafe { token_writer(w) } {
            writer.end_container(b"}");
        }
    });
}

/// Writes `[` as the next value and opens the array.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_writer_begin_array(w: *mut JsonTokenWriter) {
    ffi_entry!({
        // SAFETY: `w` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `token_writer` accepts.
        if let Some(writer) = unsafe { token_writer(w) } {
            writer.begin_value();
            writer.sink.append(b"[");
            writer.open.push((true, true));
        }
    });
}

/// Closes the innermost array with `]`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_writer_end_array(w: *mut JsonTokenWriter) {
    ffi_entry!({
        // SAFETY: `w` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `token_writer` accepts.
        if let Some(writer) = unsafe { token_writer(w) } {
            writer.end_container(b"]");
        }
    });
}

/// Writes the name of the next member of the innermost object, with the
/// comma that separates it from the member before.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_writer_key(w: *mut JsonTokenWriter, key: *const c_char) {
    ffi_entry!({
        // SAFETY: `w` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `token_writer` accepts.
        let Some(writer) = (unsafe { token_writer(w) }) else {
            return;
        };
        if let Some((false, first)) = writer.open.last_mut() {
            let separate = !*first;
            *first = false;
            if separate {
                writer.sink.append(b",");
            }
            writer.newline_indent();
        }
        // SAFETY: `key` is a String argument from compiled code, null or a live string body for the whole call.
        let text = unsafe { crate::c_abi::gos_str_arg_lossy(key) };
        writer.write_escaped(&text);
        writer.sink.append(if writer.pretty { b": " } else { b":" });
    });
}

/// Writes a string value.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_writer_str(w: *mut JsonTokenWriter, s: *const c_char) {
    ffi_entry!({
        // SAFETY: `w` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `token_writer` accepts.
        if let Some(writer) = unsafe { token_writer(w) } {
            writer.begin_value();
            // SAFETY: `s` is a String argument from compiled code, null or a live string body for the whole call.
            let text = unsafe { crate::c_abi::gos_str_arg_lossy(s) };
            writer.write_escaped(&text);
        }
    });
}

/// Writes an integer value.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_writer_i64(w: *mut JsonTokenWriter, n: i64) {
    ffi_entry!({
        // SAFETY: `w` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `token_writer` accepts.
        if let Some(writer) = unsafe { token_writer(w) } {
            writer.begin_value();
            let _ = serde_json::to_writer(&mut writer.sink, &n);
        }
    });
}

/// Writes an integer declared `u64` / `usize`, whose word reads as unsigned.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_writer_u64(w: *mut JsonTokenWriter, n: i64) {
    ffi_entry!({
        // SAFETY: `w` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `token_writer` accepts.
        if let Some(writer) = unsafe { token_writer(w) } {
            writer.begin_value();
            let _ = serde_json::to_writer(&mut writer.sink, &(n as u64));
        }
    });
}

/// Writes a float value; a non-finite one renders as `0`, as the tree
/// constructor stores it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_writer_f64(w: *mut JsonTokenWriter, x: f64) {
    ffi_entry!({
        // SAFETY: `w` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `token_writer` accepts.
        if let Some(writer) = unsafe { token_writer(w) } {
            writer.begin_value();
            let _ = write_language_float(&mut writer.sink, x);
        }
    });
}

/// Writes an `f32` held at double width as its single-precision digits.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_writer_f32(w: *mut JsonTokenWriter, x: f64) {
    // SAFETY: `w` is this shim's argument, null or a live writer (C-ABI contract), which
    // `gos_rt_json_writer_f64` accepts.
    unsafe { gos_rt_json_writer_f64(w, crate::builtins::f32_as_decimal_double(x)) }
}

/// Writes a boolean value.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_writer_bool(w: *mut JsonTokenWriter, b: i32) {
    ffi_entry!({
        // SAFETY: `w` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `token_writer` accepts.
        if let Some(writer) = unsafe { token_writer(w) } {
            writer.begin_value();
            writer.sink.append(if b != 0 { b"true" } else { b"false" });
        }
    });
}

/// Writes `null`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_writer_null(w: *mut JsonTokenWriter) {
    ffi_entry!({
        // SAFETY: `w` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `token_writer` accepts.
        if let Some(writer) = unsafe { token_writer(w) } {
            writer.begin_value();
            writer.sink.append(b"null");
        }
    });
}

/// Writes a `json::Value` the caller keeps, as the tree renderer would
/// render it in place.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_writer_value(w: *mut JsonTokenWriter, j: *const GosJson) {
    ffi_entry!({
        // SAFETY: `w` is this shim's argument, live for the call (C-ABI contract) or null, which
        // `token_writer` accepts.
        if let Some(writer) = unsafe { token_writer(w) } {
            writer.begin_value();
            // SAFETY: `j` is this shim's argument, live for the call (C-ABI contract) or null,
            // which `json_handle` accepts.
            match unsafe { json_handle(j) } {
                Some(json) if writer.pretty => {
                    // `to_writer_pretty` always indents from column zero, so
                    // the rendered lines are shifted to the depth this value
                    // sits at before they are appended.
                    let nested = render_json_bytes(json, true);
                    if !nested.is_empty() {
                        let depth = writer.open.len();
                        let text = String::from_utf8_lossy(&nested).into_owned();
                        for (i, line) in text.split('\n').enumerate() {
                            if i > 0 {
                                writer.sink.append(b"\n");
                                for _ in 0..depth {
                                    writer.sink.append(b"  ");
                                }
                            }
                            writer.sink.append(line.as_bytes());
                        }
                    }
                }
                Some(json) => writer.sink.append(&render_json_bytes(json, false)),
                None => writer.sink.append(b"null"),
            }
        }
    });
}

/// Closes the document and answers its text as a `String`; the writer is
/// released.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_json_writer_finish(w: *mut JsonTokenWriter) -> *mut c_char {
    ffi_entry!({
        if w.is_null() {
            return alloc_cstring(b"");
        }
        // SAFETY: `w` is non-null (checked above), the writer `gos_rt_json_writer_new` boxed,
        // which this call consumes (C-ABI contract).
        let writer = unsafe { Box::from_raw(w) };
        writer.sink.finish()
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    #[test]
    fn a_parsed_document_renders_from_its_tape_as_the_transcoder_does() {
        let samples = [
            r#"{"name":"Alice","age":30,"email":"alice@example.com"}"#,
            r#"[1,-2,0,true,false,null,"x",{"b":[],"a":{"":1,"c":2}}]"#,
            r#"{ "a" : 1 , "b":[ 1, 2 ] }"#,
            r#"{"a":1,"a":2,"b":3}"#,
            "{\"a\":\"<b>&\u{2028}\"}",
            r"[18446744073709551615,-9223372036854775808,0,-7]",
            r#"{"a":1.5}"#,
            r#"{"a":"q\"t"}"#,
            r#"{"A":1}"#,
            "\"caf\u{e9}\"",
            r#"[[],{},[{}],""]"#,
        ];
        let mut rendered = 0;
        for text in samples {
            let expected = transcode_canonical(text, LanguageFloatsCompact).expect("valid");
            let (source, tape) =
                gossamer_core::json::validate_to_tape(text.as_bytes()).expect("valid");
            let doc = super::super::json_ref::ParsedTape::new(source, tape.expect("short"));
            let mut out = Vec::new();
            if render_tape_compact(&doc, 0, &mut out) {
                rendered += 1;
                assert_eq!(
                    String::from_utf8_lossy(&out),
                    String::from_utf8_lossy(&expected),
                    "{text}"
                );
            }
        }
        assert_eq!(
            rendered,
            samples.len(),
            "a tape renders every kind of value"
        );
    }

    #[test]
    fn minus_zero_is_the_integer_zero_in_every_rendering() {
        for (text, compact, pretty) in [
            ("-0", "0", "0"),
            ("[-0,1.5]", "[0,1.5]", "[\n  0,\n  1.5\n]"),
            (
                r#"{"n":-0,"s":"a\nb"}"#,
                r#"{"n":0,"s":"a\nb"}"#,
                "{\n  \"n\": 0,\n  \"s\": \"a\\nb\"\n}",
            ),
            ("-0.0", "-0.0", "-0.0"),
        ] {
            let handle = json_raw_handle(text);
            // SAFETY: `handle` is the live handle made above.
            let json = unsafe { &*handle };
            assert_eq!(
                String::from_utf8_lossy(&render_json_bytes(json, false)),
                compact,
                "{text}"
            );
            assert_eq!(
                String::from_utf8_lossy(&render_json_bytes(json, true)),
                pretty,
                "{text}"
            );
            assert_eq!(
                json.json_ref().number().and_then(Num::as_i64).is_some(),
                text != "-0.0" && text.starts_with('-')
            );
            // SAFETY: `handle` is the live handle made above, freed once.
            unsafe { gos_rt_json_free(handle) };
        }
    }

    use super::*;
    use std::ffi::CStr;

    /// A handle onto the document `text` parses to.
    fn parsed_handle(text: &str) -> *mut GosJson {
        json_raw_handle(text)
    }

    /// The compact rendering of the value `handle` reads.
    fn compact(handle: *const GosJson) -> String {
        // SAFETY: every caller passes a live handle.
        String::from_utf8(render_json_bytes(unsafe { &*handle }, false)).expect("JSON is UTF-8")
    }

    #[test]
    fn an_array_built_from_handles_shares_them_and_renders_as_its_tree() {
        let doc = parsed_handle(r#"{"a":[1,2.5,"x\ny"],"b":{"c":null}}"#);
        // SAFETY: `doc` is the live handle made above; each child handle made
        // here is freed once below.
        unsafe {
            let a = json_box(
                (*doc)
                    .json_ref()
                    .get("a")
                    .map(|v| (*doc).child(v))
                    .map(|p| *Box::from_raw(p))
                    .expect("a"),
            );
            let b = json_box(
                (*doc)
                    .json_ref()
                    .get("b")
                    .map(|v| (*doc).child(v))
                    .map(|p| *Box::from_raw(p))
                    .expect("b"),
            );
            let holders = std::sync::Arc::strong_count(&(*doc).tree);
            let built = GosJson::from_node(JsonNode::Array(vec![(*b).share(), (*a).share()]));
            // Building it took a handle per child and copied neither.
            assert_eq!(std::sync::Arc::strong_count(&(*doc).tree), holders + 2);
            assert_eq!(compact(built), r#"[{"c":null},[1,2.5,"x\ny"]]"#);
            assert_eq!((*built).built().map(JsonNode::len), Some(2));
            // A read that wants a tree gets the same value.
            assert_eq!(
                (*built).json_ref().to_value(),
                serde_json::json!([{"c": null}, [1, 2.5, "x\ny"]])
            );
            assert_eq!(
                String::from_utf8(render_json_bytes(&*built, true)).expect("UTF-8"),
                serde_json::to_string_pretty(&serde_json::json!([{"c": null}, [1, 2.5, "x\ny"]]))
                    .expect("renders")
            );
            gos_rt_json_free(a);
            gos_rt_json_free(b);
            gos_rt_json_free(doc);
            // The built value keeps what it reads alive on its own.
            assert_eq!(compact(built), r#"[{"c":null},[1,2.5,"x\ny"]]"#);
            gos_rt_json_free(built);
        }
    }

    #[test]
    fn an_object_built_from_pairs_orders_its_keys_and_keeps_the_last_of_a_repeat() {
        let one = GosJson::into_raw(serde_json::json!(1));
        let two = GosJson::into_raw(serde_json::json!([2, "<&>"]));
        let three = GosJson::into_raw(serde_json::json!({"k": 3}));
        // SAFETY: the three handles above are live and freed once below.
        unsafe {
            let node = JsonNode::object(vec![
                ("b".to_string(), (*one).share()),
                ("a\"q".to_string(), (*two).share()),
                ("b".to_string(), (*three).share()),
                (String::new(), (*one).share()),
            ]);
            assert_eq!(node.len(), 3);
            assert!(
                node.member("b")
                    .is_some_and(|b| b.json_ref().get("k").is_some())
            );
            assert!(node.member("missing").is_none());
            assert!(node.element(0).is_none());
            let built = GosJson::from_node(node);
            let expected = serde_json::json!({"": 1, "a\"q": [2, "<&>"], "b": {"k": 3}});
            assert_eq!(
                compact(built),
                String::from_utf8(render_json_direct_bytes(&expected, false)).expect("UTF-8")
            );
            assert_eq!((*built).json_ref().to_value(), expected);
            // A built value nested in another renders in place too.
            let outer =
                GosJson::from_node(JsonNode::Array(vec![(*built).share(), GosJson::null()]));
            assert_eq!(
                compact(outer),
                String::from_utf8(render_json_direct_bytes(
                    &serde_json::json!([expected, null]),
                    false
                ))
                .expect("UTF-8")
            );
            for handle in [one, two, three, built, outer] {
                gos_rt_json_free(handle);
            }
        }
    }

    #[test]
    fn aggregate_json_fields_count_an_owner_and_release_once() {
        let original = GosJson::into_raw(serde_json::json!({"kept": true}));
        let mut field = original;
        // SAFETY: the field contains the live original handle, and each release
        // below releases one reference or reads the cleared null field.
        unsafe {
            let owners = |handle: *mut GosJson| (*handle).owners.load(Ordering::Relaxed);
            gos_rt_json_field_clone(&raw mut field);
            assert_eq!(original, field);
            assert_eq!(owners(field), 2);
            gos_rt_json_free(original);
            assert_eq!(
                (*field).json_ref().to_value(),
                serde_json::json!({"kept": true})
            );
            assert_eq!(owners(field), 1);
            gos_rt_json_field_release(&raw mut field);
            assert!(field.is_null());
            gos_rt_json_field_release(&raw mut field);
        }
    }

    #[test]
    fn copied_aggregate_metadata_owns_its_json_child() {
        use gossamer_abi::rc::{RC_CHILD_JSON, RC_CHILD_KIND_SHIFT, RC_KIND_STRUCT};
        let original = GosJson::into_raw(serde_json::json!({"kept": true}));
        let meta = [
            RC_KIND_STRUCT,
            1,
            0,
            1,
            RC_CHILD_JSON << RC_CHILD_KIND_SHIFT,
        ];
        let source = [original as usize];
        // SAFETY: the one-word source contains a live JSON handle, exactly as
        // the metadata describes. The returned blob and original are freed once.
        unsafe {
            let copy =
                crate::c_abi::rc::gos_rt_enum_box_aggr(8, meta.as_ptr(), source.as_ptr().cast());
            let child = copy.cast::<*mut GosJson>().read_unaligned();
            assert_eq!(child, original);
            assert_eq!((*original).owners.load(Ordering::Relaxed), 2);
            crate::c_abi::rc::gos_rt_rc_release(copy);
            assert_eq!((*original).owners.load(Ordering::Relaxed), 1);
            gos_rt_json_free(original);
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "two hundred thousand formatted floats compare text, which Miri interprets far too slowly to finish"
    )]
    fn a_json_float_reads_as_the_language_spells_it() {
        let reference = |value: f64| {
            if !value.is_finite() {
                "null".to_string()
            } else if value != 0.0 && (value.abs() >= 1e21 || value.abs() < 1e-6) {
                format!("{value:e}")
            } else if value.fract() == 0.0 {
                format!("{value}.0")
            } else {
                format!("{value}")
            }
        };
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        let specials = [
            0.0,
            -0.0,
            1.0,
            -1.5,
            0.1,
            1e21,
            1e-7,
            123.25,
            f64::MAX,
            f64::MIN_POSITIVE,
            5e-324,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            0.30000000000000004,
        ];
        let randoms = (0..200_000).map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            f64::from_bits(state)
        });
        for value in specials.into_iter().chain(randoms) {
            let mut written = Vec::new();
            write_language_float(&mut written, value).expect("writes to a Vec");
            assert_eq!(
                String::from_utf8(written).unwrap(),
                reference(value),
                "{value:e}"
            );
        }
    }

    /// Refcount word of an `alloc_cstring` builder-layout string:
    /// `[rc:u32][cap:u32][len:u32][tag][content][NUL]`, body at +13.
    unsafe fn str_rc(s: *const c_char) -> u32 {
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let hdr = unsafe { s.cast::<u8>().sub(13) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        u32::from_le_bytes(unsafe { [*hdr, *hdr.add(1), *hdr.add(2), *hdr.add(3)] })
    }

    #[test]
    fn json_keys_vec_is_string_typed_and_deep_frees_unvisited_keys() {
        let text = crate::c_abi::string::test_gos_str(r#"{"alpha":1,"beta":2}"#);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let pr = unsafe { gos_rt_json_parse(text) };
        assert_eq!(crate::c_abi::result::gos_rt_result_disc(pr), 0);
        let j = crate::c_abi::result::gos_rt_result_payload(pr) as *mut GosJson;
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let kr = unsafe { gos_rt_json_keys_opt(j) };
        assert_eq!(crate::c_abi::result::gos_rt_result_disc(kr), 0);
        let v = crate::c_abi::result::gos_rt_result_payload(kr) as *mut crate::c_abi::vec::GosVec;
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let vec = unsafe { &*v };
        assert_eq!(vec.len, 2);
        assert_eq!(vec.elem_kind, crate::c_abi::vec::vec_elem_kind::STRING);
        // Probe-share key 0, free the vec WITHOUT iterating (the
        // early-break consumer shape): deep-free must release exactly
        // the vec's share - rc 2 -> 1, not 2 (leak), not 0 (double free).
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let k0 = unsafe { crate::c_abi::vec::slot_read_word(vec.ptr.as_ptr()).cast::<c_char>() };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::string::gos_rt_str_retain(k0) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        assert_eq!(unsafe { str_rc(k0) }, 2);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::map::gos_rt_vec_free(v) };
        assert_eq!(
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe { str_rc(k0) },
            1,
            "deep-free must release the vec's share once"
        );
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        assert_eq!(unsafe { CStr::from_ptr(k0) }.to_str().unwrap(), "alpha");
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::string::gos_rt_str_free(k0) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { gos_rt_json_free(j) };
    }

    #[test]
    fn json_input_limits_match_vm_defaults_and_ignore_string_brackets() {
        let depth = gossamer_core::json::DEFAULT_MAX_DEPTH;
        assert!(gossamer_core::json::validate(br#"{"brackets":"[{]}"}"#).is_ok());
        let at_limit = format!("{}0{}", "[".repeat(depth), "]".repeat(depth));
        let at_limit = crate::c_abi::string::test_gos_str(&at_limit);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let parsed = unsafe { gos_rt_json_parse(at_limit) };
        assert_eq!(crate::c_abi::result::gos_rt_result_disc(parsed), 0);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe {
            gos_rt_json_free(crate::c_abi::result::gos_rt_result_payload(parsed) as *mut GosJson);
        }
        let nested = format!("{}0{}", "[".repeat(depth + 1), "]".repeat(depth + 1));
        let refused = gossamer_core::json::validate(nested.as_bytes()).unwrap_err();
        assert_eq!(refused.message, "nesting depth exceeds max_depth (128)");
    }

    #[test]
    fn streamed_render_matches_the_tree_render() {
        let documents = [
            r#"{"b":1,"a":[true,null,{"z":"<&>","y":{}}],"c":[]}"#,
            r#"{"k":1,"k":2,"a":0,"k":3}"#,
            r#"{"a\"b":"x\u2028y","a":"\u00e9\n","\u0041":1.50,"n":-7}"#,
            r"[1e3,18446744073709551615,-9223372036854775808,99999999999999999999,0.1]",
            r#"  { "nested" : { "b" : [ { "d":1, "c":2 } ], "a" : [ ] } }  "#,
            r#""top""#,
            "{}",
        ];
        for text in documents {
            let tree = serde_from_core(
                gossamer_core::json::parse_with(text, gossamer_core::json::DuplicateKeys::UseLast)
                    .unwrap(),
            );
            let expected_compact = {
                let mut out = Vec::new();
                serialize_language_json(HtmlSafeVec(&mut out), &tree, false).unwrap();
                out
            };
            let expected_pretty = {
                let mut out = Vec::new();
                serialize_language_json(HtmlSafeVec(&mut out), &tree, true).unwrap();
                out
            };
            let compact = transcode_canonical(text, LanguageFloatsCompact).unwrap();
            let pretty = transcode_canonical(
                text,
                LanguageFloatsPretty(serde_json::ser::PrettyFormatter::new()),
            )
            .unwrap();
            assert_eq!(
                String::from_utf8(compact).unwrap(),
                String::from_utf8(expected_compact).unwrap()
            );
            assert_eq!(
                String::from_utf8(pretty).unwrap(),
                String::from_utf8(expected_pretty).unwrap()
            );
        }
    }

    #[test]
    fn json_render_keeps_every_parsed_double() {
        let text =
            crate::c_abi::string::test_gos_str(r#"{"score":12.100000000000001,"short":20.9}"#);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let parsed = unsafe { gos_rt_json_parse(text) };
        assert_eq!(crate::c_abi::result::gos_rt_result_disc(parsed), 0);
        let json = crate::c_abi::result::gos_rt_result_payload(parsed) as *mut GosJson;
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let rendered_ptr = unsafe { gos_rt_json_render(json) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let rendered = unsafe { CStr::from_ptr(rendered_ptr) }.to_str().unwrap();
        assert!(
            rendered.contains("\"score\":12.100000000000001"),
            "a parsed number renders as the double it parsed to: {rendered}"
        );
        assert!(rendered.contains("\"short\":20.9"));
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::string::gos_rt_str_free(rendered_ptr) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { gos_rt_json_free(json) };
    }

    #[test]
    fn a_parsed_document_is_read_from_its_tape_and_renders_canonically() {
        let text = crate::c_abi::string::test_gos_str(" { \"value\" : 7 } ");
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let parsed = unsafe { gos_rt_json_parse(text) };
        let json = crate::c_abi::result::gos_rt_result_payload(parsed) as *mut GosJson;
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let handle = unsafe { &*json };
        assert!(matches!(&*handle.tree, JsonTree::Tape(_)));
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let rendered_ptr = unsafe { gos_rt_json_render(json) };
        assert_eq!(
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe { CStr::from_ptr(rendered_ptr) }.to_bytes(),
            br#"{"value":7}"#
        );
        let key = c"value";
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let child = unsafe { gos_rt_json_get(json, crate::c_abi::string::test_gos_ptr(key)) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        assert_eq!(unsafe { gos_rt_json_as_i64(child) }, 7);
        assert!(matches!(&*handle.tree, JsonTree::Tape(_)));
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe {
            gos_rt_str_free(rendered_ptr);
            gos_rt_json_free(child);
            gos_rt_json_free(json);
        }
    }

    #[test]
    fn direct_json_render_keeps_html_safe_escaping() {
        let text = crate::c_abi::string::test_gos_str(r#"{"x":"<>&\u2028\u2029"}"#);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let parsed = unsafe { gos_rt_json_parse(text) };
        let json = crate::c_abi::result::gos_rt_result_payload(parsed) as *mut GosJson;
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let rendered_ptr = unsafe { gos_rt_json_render(json) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let rendered = unsafe { CStr::from_ptr(rendered_ptr) }.to_str().unwrap();
        assert_eq!(rendered, r#"{"x":"\u003c\u003e\u0026\u2028\u2029"}"#);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::string::gos_rt_str_free(rendered_ptr) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { gos_rt_json_free(json) };
    }

    #[test]
    fn json_collection_projections_reserve_the_source_length() {
        let text = crate::c_abi::string::test_gos_str(
            r#"{"k0":0,"k1":1,"k2":2,"k3":3,"k4":4,"k5":5,"k6":6,"k7":7,"k8":8}"#,
        );
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let parsed = unsafe { gos_rt_json_parse(text) };
        let json = crate::c_abi::result::gos_rt_result_payload(parsed) as *mut GosJson;

        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let keys = unsafe { gos_rt_json_keys_opt(json) };
        let keys = crate::c_abi::result::gos_rt_result_payload(keys) as *mut GosVec;
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        assert_eq!(unsafe { (*keys).len }, 9);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        assert!(unsafe { (*keys).cap } >= 9);

        let array_text = crate::c_abi::string::test_gos_str("[0,1,2,3,4,5,6,7,8]");
        let array_result =
            // SAFETY: every pointer argument is a value this test built above and still holds
            // live; a null one is accepted by the callee.
            unsafe { gos_rt_json_parse(array_text) };
        let array = crate::c_abi::result::gos_rt_result_payload(array_result) as *mut GosJson;
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        let items = unsafe { gos_rt_json_as_array_opt(array) };
        let items = crate::c_abi::result::gos_rt_result_payload(items) as *mut GosVec;
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        assert_eq!(unsafe { (*items).len }, 9);
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        assert!(unsafe { (*items).cap } >= 9);

        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::map::gos_rt_vec_free(keys) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { crate::c_abi::map::gos_rt_vec_free(items) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { gos_rt_json_free(json) };
        // SAFETY: every pointer argument is a value this test built above and still holds live; a
        // null one is accepted by the callee.
        unsafe { gos_rt_json_free(array) };
    }
}
