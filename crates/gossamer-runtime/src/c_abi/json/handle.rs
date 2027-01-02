//! The word compiled code holds for a `json::Value`.
//!
//! A value is a place in a shared tree: the tree's block and, for a parsed
//! document, the node read there. Both fit one word, so a handle is usually
//! the two packed together and reading a child allocates nothing. Every packed
//! word holds one reference to its block.
//!
//! A handle a word cannot hold is a box instead: a view into a
//! `serde_json::Value`, a node past [`PACKED_NODES`], and any handle made
//! while an `arena` region is open, which the region frees at its end.

use std::marker::PhantomData;
use std::mem::ManuallyDrop;
use std::ops::Deref;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering, fence};

use super::{GosVec, JsonNode, JsonRef, JsonTree, SyncRawPtr, built_node, read_at};
use crate::c_abi::{rc, vec};

/// A tree and the number of references to it. Aligned so that the low four
/// bits of its address are free for a packed handle.
#[repr(align(16))]
struct Block {
    refs: AtomicUsize,
    tree: JsonTree,
}

/// One reference to a shared tree. Handles to one document are made and
/// dropped in runs, so a run adds its references in one step
/// ([`TreeRef::add`]).
pub(super) struct TreeRef(NonNull<Block>);

// SAFETY: the count is atomic, and the tree is only read while it is shared:
// `get_mut` and `try_unwrap` need the one reference there is.
unsafe impl Send for TreeRef {}
// SAFETY: as for `Send`.
unsafe impl Sync for TreeRef {}

impl TreeRef {
    pub(super) fn new(tree: JsonTree) -> Self {
        let block = Box::new(Block {
            refs: AtomicUsize::new(1),
            tree,
        });
        Self(NonNull::from(Box::leak(block)))
    }

    fn block(&self) -> &Block {
        // SAFETY: this reference keeps the block alive.
        unsafe { self.0.as_ref() }
    }

    /// Adds `count` references, which the caller stores in packed handles.
    pub(super) fn add(&self, count: usize) {
        self.block().refs.fetch_add(count, Ordering::Relaxed);
    }

    /// The tree, when this is the only reference to it.
    pub(super) fn get_mut(&mut self) -> Option<&mut JsonTree> {
        if self.block().refs.load(Ordering::Acquire) != 1 {
            return None;
        }
        // SAFETY: a new reference is only made from an existing one, and this
        // is the only one, borrowed mutably.
        Some(unsafe { &mut self.0.as_mut().tree })
    }

    #[cfg(test)]
    pub(super) fn references(&self) -> usize {
        self.block().refs.load(Ordering::Relaxed)
    }
}

impl Deref for TreeRef {
    type Target = JsonTree;

    fn deref(&self) -> &JsonTree {
        &self.block().tree
    }
}

impl Clone for TreeRef {
    fn clone(&self) -> Self {
        self.add(1);
        Self(self.0)
    }
}

impl Drop for TreeRef {
    fn drop(&mut self) {
        // SAFETY: this reference is given up here, once.
        unsafe { release(self.0, 1) };
    }
}

/// Gives back `count` references to `block`, freeing it with the last.
///
/// # Safety
/// The caller holds `count` references and gives them up.
unsafe fn release(block: NonNull<Block>, count: usize) {
    // SAFETY: the caller's references keep the block alive.
    let refs = unsafe { &block.as_ref().refs };
    // A count equal to the caller's own references cannot grow: a new one is
    // made only from an existing one. No atomic subtraction is needed then.
    if refs.load(Ordering::Acquire) != count {
        if refs.fetch_sub(count, Ordering::Release) != count {
            return;
        }
        fence(Ordering::Acquire);
    }
    // SAFETY: no reference is left, and `TreeRef::new` boxed the block.
    drop(unsafe { Box::from_raw(block.as_ptr()) });
}

/// What a handle points at, as compiled code sees it. A handle is a word to
/// pass to this module and not an address to read: see [`json_handle`].
#[repr(C)]
pub struct GosJson {
    opaque: [u8; 0],
}

/// A `json::Value`: a place in a shared tree.
pub(crate) struct JsonPlace {
    pub(super) tree: TreeRef,
    /// A value below the root of a `JsonTree::Value`, or of the tree a built
    /// node reads as. Null for a whole tree and for a parsed document.
    pub(super) view: SyncRawPtr<serde_json::Value>,
    /// The node of a `JsonTree::Tape` this reads.
    pub(super) node: u32,
}

/// A handle that does not fit a word.
#[repr(C)]
struct Boxed {
    json: JsonPlace,
    /// How many variables, fields, and elements hold this box.
    owners: AtomicU32,
}

/// Set in a packed handle. A box is aligned, so its address has this bit clear.
const PACKED: usize = 1;
/// The node bits kept below the block's address, above [`PACKED`].
const LOW_NODE_BITS: u32 = 3;
/// User addresses take 48 bits on every 64-bit target. The node's other bits
/// go above them, leaving the sign bit clear.
const ADDRESS_BITS: u32 = 48;
/// Nodes below this fit a packed handle.
const PACKED_NODES: u32 = 1 << (LOW_NODE_BITS + 63 - ADDRESS_BITS);

/// Whether `p` is a packed handle and not the address of a box.
#[inline]
fn is_packed(p: *const GosJson) -> bool {
    cfg!(target_pointer_width = "64") && p.addr() & PACKED != 0
}

/// The word holding `block` and `node`, when they fit one.
#[inline]
fn pack(block: NonNull<Block>, node: u32) -> Option<*mut GosJson> {
    if !cfg!(target_pointer_width = "64") || node >= PACKED_NODES {
        return None;
    }
    let address = block.as_ptr().expose_provenance() as u64;
    if address >> ADDRESS_BITS != 0 {
        return None;
    }
    let low = u64::from(node) & ((1 << LOW_NODE_BITS) - 1);
    let high = u64::from(node) >> LOW_NODE_BITS;
    let word = address | low << 1 | PACKED as u64 | high << ADDRESS_BITS;
    Some(std::ptr::without_provenance_mut(word as usize))
}

/// The block and the node in the packed handle `p`.
///
/// # Safety
/// `p` is a live packed handle.
#[inline]
unsafe fn unpack(p: *const GosJson) -> (NonNull<Block>, u32) {
    let word = p.addr() as u64;
    let address = word & ((1 << ADDRESS_BITS) - 1) & !0xf;
    let low = (word >> 1) & ((1 << LOW_NODE_BITS) - 1);
    let node = (word >> ADDRESS_BITS) << LOW_NODE_BITS | low;
    let block = std::ptr::with_exposed_provenance_mut::<Block>(address as usize);
    // SAFETY: a live packed handle holds the address of its block.
    (unsafe { NonNull::new_unchecked(block) }, node as u32)
}

/// The handle compiled code holds for `json`: a word, or a box where a word
/// cannot hold it.
pub(super) fn json_box(json: JsonPlace) -> *mut GosJson {
    crate::c_abi::kind_ops::register(crate::c_abi::kind_ops::Kind::Json, JSON_OPS);
    if rc::region_depth() == 0
        && json.view.is_null()
        && let Some(word) = pack(json.tree.0, json.node)
    {
        // The word holds the reference now.
        std::mem::forget(json);
        return word;
    }
    let boxed = Boxed {
        json,
        owners: AtomicU32::new(1),
    };
    rc::region_alloc_handle(boxed, finalize_region_json)
        .unwrap_or_else(|boxed| Box::into_raw(Box::new(boxed)))
        .cast()
}

/// Handles onto nodes of one document, whose references are added together.
pub(super) struct HandleRun(NonNull<Block>);

impl HandleRun {
    /// A run of `count` handles onto nodes below `nodes` of the document
    /// `tree`, each to be made once with [`Self::handle`]. `None` where one of
    /// them would need a box.
    pub(super) fn new(tree: &TreeRef, nodes: usize, count: usize) -> Option<Self> {
        let last = u32::try_from(nodes).ok()?;
        if rc::region_depth() != 0 || pack(tree.0, last).is_none() {
            return None;
        }
        crate::c_abi::kind_ops::register(crate::c_abi::kind_ops::Kind::Json, JSON_OPS);
        tree.add(count);
        Some(Self(tree.0))
    }

    pub(super) fn handle(&self, node: u32) -> *mut GosJson {
        // `new` checked that every node of the run fits.
        pack(self.0, node).unwrap_or(std::ptr::null_mut())
    }
}

/// A `Vec<json::Value>` of `count` handles, which it owns.
pub(super) fn handle_list(
    count: usize,
    handles: impl Iterator<Item = *mut GosJson>,
) -> *mut GosVec {
    let capacity = i64::try_from(count).unwrap_or(i64::MAX);
    let list = vec::gos_rt_vec_with_capacity_typed(8, capacity, vec::vec_elem_kind::JSON);
    if rc::region_depth() == 0
        // SAFETY: `list` is null or the fresh vector made above, which nothing else reads.
        && let Some(header) = unsafe { list.as_mut() }
        && !header.ptr.is_null()
        && header.cap >= capacity
    {
        let mut len = 0;
        for handle in handles.take(count) {
            // SAFETY: slot `len` is below the capacity the vector was made with.
            unsafe {
                let slot = header.ptr.as_ptr().add(len * 8).cast::<u64>();
                slot.write_unaligned(handle.expose_provenance() as u64);
            }
            len += 1;
        }
        header.len = len as i64;
        return list;
    }
    for handle in handles {
        let word = handle.expose_provenance() as u64;
        // SAFETY: `list` is a live vector or null, which the push accepts, and `word` is one
        // 8-byte element.
        unsafe { vec::gos_rt_vec_push(list, (&raw const word).cast()) };
    }
    list
}

/// Packed handles kept as their words, each holding its reference.
pub(super) struct HandleWords(Vec<*mut GosJson>);

// SAFETY: a handle may be read and released from any goroutine, its tree's
// count being atomic.
unsafe impl Send for HandleWords {}
// SAFETY: as for `Send`.
unsafe impl Sync for HandleWords {}

impl HandleWords {
    /// The handles in `words`, which stay the caller's, with references of
    /// their own. `None` when one of them is null or a box. Handles onto one
    /// document that lie together get their references together.
    ///
    /// # Safety
    /// Each of `words` is null or a live JSON handle.
    pub(super) unsafe fn sharing(
        words: impl Iterator<Item = *const GosJson> + Clone,
    ) -> Option<Self> {
        if !words.clone().all(is_packed) {
            return None;
        }
        let words: Vec<*mut GosJson> = words.map(<*const GosJson>::cast_mut).collect();
        each_run(&words, |block, count| {
            // SAFETY: the caller's handles keep the block alive.
            unsafe { block.as_ref() }
                .refs
                .fetch_add(count, Ordering::Relaxed);
        });
        Some(Self(words))
    }

    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the words can go into a list as they are: not while an `arena`
    /// region is open, whose handles are boxes the region frees.
    pub(super) fn fit_a_list(&self) -> bool {
        rc::region_depth() == 0
    }

    /// The handles again, with a reference for each.
    pub(super) fn handles(&self) -> impl Iterator<Item = *mut GosJson> {
        each_run(&self.0, |block, count| {
            // SAFETY: the words keep the block alive.
            unsafe { block.as_ref() }
                .refs
                .fetch_add(count, Ordering::Relaxed);
        });
        self.0.iter().copied()
    }

    /// The value element `index` names, as one of its own.
    pub(super) fn place(&self, index: usize) -> Option<JsonPlace> {
        // SAFETY: each word is a live handle.
        self.0
            .get(index)
            .map(|&word| unsafe { share_json_handle(word) })
    }

    /// Calls `visit` with the value each word names.
    #[inline]
    pub(super) fn each(&self, mut visit: impl FnMut(&JsonPlace)) {
        for &word in &self.0 {
            // SAFETY: each word is a live handle.
            if let Some(held) = unsafe { json_handle(word) } {
                visit(&held);
            }
        }
    }

    /// The length of the first parsed document among the values.
    pub(super) fn document_len(&self) -> usize {
        let mut len = 0;
        for &word in &self.0 {
            // SAFETY: each word is a live handle.
            let held = unsafe { json_handle(word) };
            len = match held.as_ref().map(Held::tree) {
                Some(JsonTree::Tape(doc)) => doc.span(0).len(),
                Some(JsonTree::Built(built)) => built.node.document_len(),
                _ => 0,
            };
            if len > 0 {
                break;
            }
        }
        len
    }
}

impl Drop for HandleWords {
    fn drop(&mut self) {
        each_run(&self.0, |block, count| {
            // SAFETY: each word's reference is given up here, once.
            unsafe { release(block, count) };
        });
    }
}

/// Calls `visit` with each stretch of `words` that names one block, and how
/// many words it has. Every word is a live packed handle.
#[inline]
fn each_run(words: &[*mut GosJson], mut visit: impl FnMut(NonNull<Block>, usize)) {
    let mut run: Option<(NonNull<Block>, usize)> = None;
    for &word in words {
        // SAFETY: every word is a live packed handle.
        let (block, _) = unsafe { unpack(word) };
        match &mut run {
            Some((held, count)) if *held == block => *count += 1,
            _ => {
                if let Some((held, count)) = run.replace((block, 1)) {
                    visit(held, count);
                }
            }
        }
    }
    if let Some((held, count)) = run {
        visit(held, count);
    }
}

/// Releases the `count` handles in the slots from `slots` on. Handles onto one
/// document that lie together give their references back together.
///
/// # Safety
/// Each slot holds null or a live JSON handle whose reference is given up.
pub(crate) unsafe fn json_free_run(slots: *const u8, count: usize) {
    let mut run: Option<(NonNull<Block>, usize)> = None;
    for i in 0..count {
        // SAFETY: slot `i` is one of the `count` initialised slots.
        let p = unsafe { vec::slot_read_word(slots.add(i * 8)) }.cast::<GosJson>();
        if p.is_null() || !is_packed(p) {
            // SAFETY: the slot's handle is given up.
            unsafe { json_free(p) };
            continue;
        }
        // SAFETY: `p` is a live packed handle.
        let (block, _) = unsafe { unpack(p) };
        match &mut run {
            Some((held, pending)) if *held == block => *pending += 1,
            _ => {
                if let Some((held, pending)) = run.replace((block, 1)) {
                    // SAFETY: `pending` handles onto `held` were given up.
                    unsafe { release(held, pending) };
                }
            }
        }
    }
    if let Some((held, pending)) = run {
        // SAFETY: as above.
        unsafe { release(held, pending) };
    }
}

/// Drops a JSON handle its region placed, giving back its reference to the
/// tree.
///
/// # Safety
/// `p` is a handle `json_box` placed in a region, finalized once, at its pop.
unsafe fn finalize_region_json(p: *mut u8) {
    // SAFETY: the handle is dropped once, in place; its region reclaims the storage.
    unsafe { std::ptr::drop_in_place(p.cast::<Boxed>()) };
}

/// A value read through a handle that stays the caller's.
pub(super) struct Held<'a> {
    json: ManuallyDrop<JsonPlace>,
    tree: &'a JsonTree,
    handle: PhantomData<&'a GosJson>,
}

impl<'a> Held<'a> {
    /// The built node this reads, when it reads one whole.
    pub(super) fn built(&self) -> Option<&'a JsonNode> {
        built_node(self.tree, &self.json.view)
    }

    /// The value this reads.
    pub(super) fn json_ref(&self) -> JsonRef<'a> {
        read_at(self.tree, &self.json.view, self.json.node)
    }

    /// The tree this reads from.
    pub(super) fn tree(&self) -> &'a JsonTree {
        self.tree
    }
}

impl Deref for Held<'_> {
    type Target = JsonPlace;

    fn deref(&self) -> &JsonPlace {
        &self.json
    }
}

/// The value the handle `p` names, `None` for null.
///
/// # Safety
/// `p` is null or a JSON handle live for `'a`.
#[inline]
pub(super) unsafe fn json_handle<'a>(p: *const GosJson) -> Option<Held<'a>> {
    if p.is_null() {
        return None;
    }
    let json = if is_packed(p) {
        // SAFETY: `p` is a live packed handle.
        let (block, node) = unsafe { unpack(p) };
        JsonPlace {
            tree: TreeRef(block),
            view: SyncRawPtr::NULL,
            node,
        }
    } else {
        // SAFETY: `p` is a live box. The copy is never dropped, so the box
        // keeps its reference.
        unsafe { std::ptr::read(p.cast::<JsonPlace>()) }
    };
    let json = ManuallyDrop::new(json);
    // SAFETY: the handle keeps the block alive for `'a`.
    let tree = unsafe { &(*json.tree.0.as_ptr()).tree };
    Some(Held {
        json,
        tree,
        handle: PhantomData,
    })
}

/// A JSON handle's operations for the walks over every container kind.
pub(crate) const JSON_OPS: crate::c_abi::kind_ops::KindOps = crate::c_abi::kind_ops::KindOps {
    // SAFETY: the walks pass a live JSON handle (`KindOps`).
    clone: |handle| unsafe { json_clone_handle(handle.cast()).cast() },
    // SAFETY: the walks pass a live JSON handle (`KindOps`).
    free: |handle| unsafe { json_free(handle.cast()) },
    mark_shared: None,
};

/// Releases the handle `p`. Null-safe.
///
/// # Safety
/// `p` is null or a live JSON handle whose reference the caller gives up.
pub(super) unsafe fn json_free(p: *mut GosJson) {
    if p.is_null() {
        return;
    }
    if is_packed(p) {
        // SAFETY: `p` is a live packed handle, holding the reference given up.
        unsafe { release(unpack(p).0, 1) };
        return;
    }
    // A handle in region storage is dropped by its region's pop.
    if rc::in_region_arena(p.cast()) {
        return;
    }
    let boxed = p.cast::<Boxed>();
    // SAFETY: `p` is a live box the caller has counted.
    let owners = unsafe { &(*boxed).owners };
    // The caller's reference is the only one when the count is 1, and a new
    // one can only be made from an existing one, so nothing can add to the
    // count now and the atomic decrement is not needed.
    if owners.load(Ordering::Acquire) != 1 {
        if owners.fetch_sub(1, Ordering::Release) != 1 {
            return;
        }
        fence(Ordering::Acquire);
    }
    // SAFETY: this was the last reference to a box `json_box` made.
    drop(unsafe { Box::from_raw(boxed) });
}

/// Adds a reference to the handle `p`, which [`json_free`] releases. Null-safe.
///
/// # Safety
/// `p` is null or a live JSON handle.
pub(crate) unsafe fn json_retain(p: *const GosJson) {
    if p.is_null() {
        return;
    }
    if is_packed(p) {
        // SAFETY: `p` is a live packed handle.
        let (block, _) = unsafe { unpack(p) };
        // SAFETY: the handle keeps its block alive.
        unsafe { block.as_ref() }
            .refs
            .fetch_add(1, Ordering::Relaxed);
    } else if !rc::in_region_arena(p.cast()) {
        // A handle in region storage is dropped by its region's pop.
        // SAFETY: `p` is a live box outside a region.
        unsafe { &(*p.cast::<Boxed>()).owners }.fetch_add(1, Ordering::Relaxed);
    }
}

/// The handle `p` with one more reference, or a new handle onto the same value
/// while an `arena` region is open or when `p` was made in one: a region frees
/// its handles at its end, so none can be shared.
///
/// # Safety
/// `p` is null or a live JSON handle.
pub(crate) unsafe fn json_clone_handle(p: *const GosJson) -> *mut GosJson {
    if p.is_null() {
        return std::ptr::null_mut();
    }
    if rc::region_depth() == 0 && (is_packed(p) || !rc::in_region_arena(p.cast())) {
        // SAFETY: `p` is a live handle (the caller's contract).
        unsafe { json_retain(p) };
        return p.cast_mut();
    }
    // SAFETY: `p` is live (the caller's contract).
    json_box(unsafe { share_json_handle(p) })
}

/// How many references there are to the tree `p` reads, or to `p` itself when
/// it is a box.
///
/// # Safety
/// `p` is a live JSON handle.
#[cfg(test)]
pub(super) unsafe fn handle_references(p: *const GosJson) -> usize {
    if is_packed(p) {
        // SAFETY: `p` is a live packed handle.
        return unsafe { unpack(p).0.as_ref() }.refs.load(Ordering::Relaxed);
    }
    // SAFETY: `p` is a live box.
    unsafe { &(*p.cast::<Boxed>()).owners }.load(Ordering::Relaxed) as usize
}

/// The value the handle `p` holds, consuming the handle; `null` for none.
///
/// # Safety
/// `p` is null or a live handle the caller gives up.
pub(super) unsafe fn take_json_handle(p: *mut GosJson) -> JsonPlace {
    if p.is_null() {
        return JsonPlace::null();
    }
    if is_packed(p) {
        // SAFETY: `p` is a live packed handle whose reference moves out.
        let (block, node) = unsafe { unpack(p) };
        return JsonPlace {
            tree: TreeRef(block),
            view: SyncRawPtr::NULL,
            node,
        };
    }
    if rc::in_region_arena(p.cast()) {
        // Its region drops the handle at pop; the value is shared, not moved.
        // SAFETY: `p` is a live handle in region storage.
        return unsafe { share_json_handle(p) };
    }
    let boxed = p.cast::<Boxed>();
    // SAFETY: `p` is a live box.
    if unsafe { &(*boxed).owners }.load(Ordering::Acquire) > 1 {
        // SAFETY: `p` is live, and the caller passes the reference released here.
        return unsafe {
            let value = share_json_handle(p);
            json_free(p);
            value
        };
    }
    // SAFETY: the caller's reference is the only one to a box `json_box` made.
    unsafe { Box::from_raw(boxed) }.json
}

/// A value of its own at the place `p` names, `null` for none.
///
/// # Safety
/// `p` is null or a live JSON handle.
pub(super) unsafe fn share_json_handle(p: *const GosJson) -> JsonPlace {
    // SAFETY: the caller's contract.
    unsafe { json_handle(p) }.map_or_else(JsonPlace::null, |json| json.share())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document(text: &str) -> *mut GosJson {
        super::super::json_raw_handle(text)
    }

    #[test]
    fn a_child_of_a_parsed_document_is_a_word_and_holds_the_document() {
        let doc = document(r#"{"a":[1,2,3],"b":"x"}"#);
        assert!(is_packed(doc));
        // SAFETY: `doc` is live until it is freed below, and the child after it.
        unsafe {
            let child = {
                let json = json_handle(doc).expect("a value");
                let at = json.json_ref().get("a").expect("a member");
                json.child(at)
            };
            assert!(is_packed(child));
            assert_eq!(handle_references(doc), 2);
            json_free(doc);
            assert_eq!(handle_references(child), 1);
            let read = json_handle(child).expect("a value");
            assert_eq!(read.json_ref().to_value(), serde_json::json!([1, 2, 3]));
            json_free(child);
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)] // a quarter of a million nodes take Miri minutes
    fn every_node_reads_back_whether_or_not_it_fits_a_word() {
        let count = PACKED_NODES as usize / 2 + 50;
        let text = format!("[{}7]", "1,".repeat(count));
        let doc = document(&text);
        // SAFETY: `doc` is live until it is freed below, and each child until it is.
        unsafe {
            let json = json_handle(doc).expect("a value");
            let mut boxes = 0;
            for at in [
                0,
                1,
                2,
                7,
                8,
                9,
                4095,
                count / 2,
                count - 60,
                count - 1,
                count,
            ] {
                let child = json.child(json.json_ref().at(at).expect("an element"));
                boxes += usize::from(!is_packed(child));
                let read = json_handle(child).expect("a value").json_ref().to_value();
                assert_eq!(read, if at == count { 7 } else { 1 }, "element {at}");
                let other = json_clone_handle(child);
                json_free(child);
                assert_eq!(
                    json_handle(other).expect("a value").json_ref().to_value(),
                    read
                );
                json_free(other);
            }
            assert!(
                boxes > 0,
                "the last elements lie past the nodes a word holds"
            );
            assert_eq!(handle_references(doc), 1);
            json_free(doc);
        }
    }

    #[test]
    fn a_view_into_a_tree_is_a_box_with_a_count() {
        let doc = JsonPlace::into_raw(serde_json::json!({"a": [1, 2]}));
        // SAFETY: the handles are live until each is freed once below.
        unsafe {
            let child = {
                let json = json_handle(doc).expect("a value");
                let at = json.json_ref().get("a").expect("a member");
                json.child(at)
            };
            assert!(!is_packed(child));
            let same = json_clone_handle(child);
            assert_eq!(same, child);
            assert_eq!(handle_references(child), 2);
            json_free(doc);
            json_free(child);
            let taken = take_json_handle(same);
            assert_eq!(taken.json_ref().to_value(), serde_json::json!([1, 2]));
        }
    }

    #[test]
    fn handles_shared_by_threads_leave_one_reference_each() {
        let doc = document(r#"{"a":[1,2,3]}"#) as usize;
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..200 {
                        // SAFETY: `doc` is live for the scope, and each copy is freed once.
                        unsafe { json_free(json_clone_handle(doc as *const GosJson)) };
                    }
                });
            }
        });
        // SAFETY: every copy was freed, and `doc` is freed once here.
        unsafe {
            assert_eq!(handle_references(doc as *const GosJson), 1);
            json_free(doc as *mut GosJson);
        }
    }
}
