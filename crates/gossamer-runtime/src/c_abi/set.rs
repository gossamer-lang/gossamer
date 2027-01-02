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

use crate::c_abi::GosVec;
use crate::c_abi::map::KeyOrder;
use crate::c_abi::set_table::OrdTable;
use crate::c_abi::slot_key::{CountedWord, UserCmp};
use std::ops::{Deref, DerefMut};
use std::os::raw::c_char;
use std::sync::Arc;

/// A membership table keyed by content: in the order elements were added for
/// a `Set`, in element order for a `BTreeSet`.
type SetTable<T> = OrdTable<T, ()>;
/// The aggregate family's canonical-bytes to stored-slots table.
type AggregateTable = OrdTable<Box<[u8]>, Box<[u8]>>;

// ---------------------------------------------------------------
// Sets - one heap table per element family, with the pointer to the
// table being the value user code sees. Each family stores its
// elements in their own representation: text keys as `String`,
// integer keys as `i64`, and struct/tuple keys by their canonical
// slot bytes.
//
// A `Set` traverses in no particular order: the tables keep the order
// elements were added until one is removed, when the last takes its place.
// Every tier reproduces that order, and no program may rely on it. A `BTreeSet` sorts, and carries `ordered` to say so.
// ---------------------------------------------------------------

/// A set's elements and how they read; the part of a set its copies share.
#[derive(Default)]
pub struct SetBody {
    inner: SetTable<String>,
    /// Integer elements keep their numeric representation: a decimal-text
    /// encoding would cost a formatting pass and an allocation per membership
    /// test, and store roughly twice the bytes per live element.
    i64_inner: SetTable<i64>,
    /// Aggregate elements are keyed by their canonical slot bytes and retain
    /// an owned copy of those slots for `iter()` / set algebra.
    struct_inner: AggregateTable,
    /// Each aggregate element is one enum node, held in its single slot.
    node_elements: bool,
    /// The slot descriptor the aggregate elements were keyed under, kept so a
    /// sorted read orders them by field value rather than by the bytes their
    /// canonical encoding happens to spell.
    skey_desc: Option<Box<[u8]>>,
    /// A `BTreeSet` reads its elements in sorted order; a `Set` reads them in
    /// the table's own order. Set algebra carries the flag onto its result, so
    /// `a.union(b)` reads the way `a` does.
    ordered: bool,
    /// The element type's own `cmp` for a `BTreeSet` whose element writes one,
    /// which its tables then order by.
    user_cmp: Option<UserCmp>,
    /// How the scalar elements order: by sign, unsigned, or as floats.
    word_order: KeyOrder,
}

/// A set: its elements, held alone or shared with the copies made of it until
/// one of them writes. Reads go through [`Deref`] to whichever body the set
/// reads, and a write through [`DerefMut`] gives the set a body of its own
/// first.
#[derive(Default)]
pub struct GosSet {
    /// The elements while this set holds them alone; empty while `shared`.
    own: SetBody,
    /// The body this set shares with its copies.
    shared: Option<Arc<SetBody>>,
    /// Owners beyond the first: a closure environment sharing the set with
    /// the frame that built it. The set is freed when the last one lets go.
    extra_holders: std::sync::atomic::AtomicU32,
}

impl From<SetBody> for GosSet {
    fn from(body: SetBody) -> Self {
        Self {
            own: body,
            shared: None,
            extra_holders: std::sync::atomic::AtomicU32::new(0),
        }
    }
}

impl Deref for GosSet {
    type Target = SetBody;
    #[inline]
    fn deref(&self) -> &SetBody {
        match &self.shared {
            Some(body) => body,
            None => &self.own,
        }
    }
}

impl DerefMut for GosSet {
    #[inline]
    fn deref_mut(&mut self) -> &mut SetBody {
        if let Some(body) = self.shared.take() {
            self.own = Arc::unwrap_or_clone(body);
        }
        &mut self.own
    }
}

impl GosSet {
    /// The count [`crate::c_abi::map::gos_rt_set_retain`] raises.
    pub(crate) fn extra_holders(&self) -> &std::sync::atomic::AtomicU32 {
        &self.extra_holders
    }

    /// Puts the elements in the form copies share, so that a copy only takes
    /// a share of them.
    fn make_shareable(&mut self) {
        if self.shared.is_none() {
            self.shared = Some(Arc::new(std::mem::take(&mut self.own)));
        }
    }

    /// A copy of this set, sharing its elements until either side writes.
    fn share(&mut self) -> Self {
        self.make_shareable();
        Self {
            own: SetBody::default(),
            shared: self.shared.clone(),
            extra_holders: std::sync::atomic::AtomicU32::new(0),
        }
    }
}

impl Clone for SetBody {
    fn clone(&self) -> Self {
        let copy = Self {
            inner: self.inner.clone(),
            i64_inner: self.i64_inner.clone(),
            struct_inner: self.struct_inner.clone(),
            node_elements: self.node_elements,
            skey_desc: self.skey_desc.clone(),
            ordered: self.ordered,
            user_cmp: self.user_cmp,
            word_order: self.word_order,
        };
        copy.retain_all_elements();
        copy
    }
}

impl Drop for SetBody {
    fn drop(&mut self) {
        for slots in self.struct_inner.values() {
            // SAFETY: every stored element holds a share of each counted word.
            unsafe { self.release_element(slots) };
        }
    }
}

impl SetBody {
    /// Makes this a `BTreeSet`: every element family moves into the ordered
    /// tree. The aggregate family takes its order once the first element
    /// names its descriptor.
    fn make_ordered(&mut self) {
        use crate::c_abi::map_table::TableOrder;
        self.ordered = true;
        let user = self.user_cmp.map(TableOrder::User);
        let reorder = |table: &mut SetTable<String>, order: TableOrder| {
            let mut tree = SetTable::ordered(order);
            for k in table.keys() {
                tree.add(k.clone());
            }
            *table = tree;
        };
        if !self.inner.is_ordered() {
            reorder(&mut self.inner, user.clone().unwrap_or(TableOrder::Bytes));
        }
        if !self.i64_inner.is_ordered() {
            let mut tree =
                SetTable::ordered(user.clone().unwrap_or(TableOrder::Word(self.word_order)));
            for k in self.i64_inner.keys() {
                tree.add(*k);
            }
            self.i64_inner = tree;
        }
        self.order_aggregates();
    }

    /// Moves a `BTreeSet`'s aggregate elements into the tree once their order
    /// is known: field by field under the descriptor, or by canonical bytes
    /// for enum nodes.
    fn order_aggregates(&mut self) {
        use crate::c_abi::map_table::TableOrder;
        if !self.ordered || self.struct_inner.is_ordered() {
            return;
        }
        let order = match (self.user_cmp, &self.skey_desc, self.node_elements) {
            // The element type's own order reads the slots the set stores,
            // whatever shape they hold.
            (Some(cmp), _, _) => TableOrder::User(cmp),
            (None, Some(desc), _) => TableOrder::Skey(desc.clone()),
            (None, None, true) => TableOrder::Bytes,
            (None, None, false) => return,
        };
        let mut tree = AggregateTable::ordered(order);
        for (k, v) in self.struct_inner.iter() {
            tree.insert(k.clone(), v.clone());
        }
        self.struct_inner = tree;
    }

    /// The counted words an aggregate element's slots hold, under this set's
    /// element shape.
    fn counted_words(&self, slots: &[u8]) -> Vec<(*mut u8, CountedWord)> {
        crate::c_abi::slot_key::counted_words(slots, self.skey_desc.as_deref(), self.node_elements)
    }

    /// Takes a share of every counted word `slots` holds.
    ///
    /// # Safety
    /// `slots` holds live words of this set's element shape.
    unsafe fn retain_element(&self, slots: &[u8]) {
        // SAFETY: this `unsafe fn`'s caller passes `slots` holding live words of this set's
        // element shape.
        unsafe {
            crate::c_abi::slot_key::retain_slots(
                slots,
                self.skey_desc.as_deref(),
                self.node_elements,
            );
        }
    }

    /// Gives back a share of every counted word `slots` holds.
    ///
    /// # Safety
    /// As [`SetBody::retain_element`], for a share this set took.
    unsafe fn release_element(&self, slots: &[u8]) {
        // SAFETY: this `unsafe fn`'s caller passes `slots` holding live words of this set's
        // element shape, with a share this set took.
        unsafe {
            crate::c_abi::slot_key::release_slots(
                slots,
                self.skey_desc.as_deref(),
                self.node_elements,
            );
        }
    }

    /// Takes a share of every counted word of every aggregate element, for a
    /// table whose slots were copied from another set.
    fn retain_all_elements(&self) {
        for slots in self.struct_inner.values() {
            // SAFETY: the copied slots name words the source set keeps alive.
            unsafe { self.retain_element(slots) };
        }
    }

    /// The layout a vec of this set's aggregate elements owns.
    fn element_slot_children(&self) -> Box<[crate::c_abi::vec::VecSlotChild]> {
        let Some(desc) = &self.skey_desc else {
            return Box::new([]);
        };
        crate::c_abi::slot_key::slot_children(desc).into()
    }

    /// Orders the aggregate table's keys the way their fields compare, which
    /// is the order the interpreter reads the same elements in.
    fn sorted_aggregate_keys(&self) -> Vec<&[u8]> {
        let mut keys: Vec<&[u8]> = self.struct_inner.keys().map(AsRef::as_ref).collect();
        // A tree seats each element as it arrives, so its walk is already the
        // set's order - the element type's own `cmp` included.
        if self.struct_inner.is_ordered() {
            return keys;
        }
        match &self.skey_desc {
            Some(desc) => {
                keys.sort_by_cached_key(|key| crate::c_abi::map::skey_order(key, desc));
            }
            None => keys.sort_unstable(),
        }
        keys
    }
}

/// Structural equality of two sets: equal when they hold the same elements,
/// whatever order those were added in. Each element family compares on its own
/// terms - text by its bytes, integers by value, and an aggregate by the
/// canonical slot bytes it is keyed under - so two sets built differently but
/// holding the same members compare equal, as they do in Rust.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_eq(a: *const GosSet, b: *const GosSet) -> i64 {
    ffi_entry!({
        if std::ptr::eq(a, b) {
            return 1;
        }
        if a.is_null() || b.is_null() {
            return 0;
        }
        // SAFETY: `a` and `b` are non-null (checked above) and live for the call (C-ABI
        // contract).
        let (x, y) = unsafe { (&*a, &*b) };
        let same = x.inner == y.inner
            && x.i64_inner == y.i64_inner
            && x.struct_inner.len() == y.struct_inner.len()
            && x.struct_inner
                .keys()
                .all(|key| y.struct_inner.contains_key(key));
        i64::from(same)
    })
}

/// Marks every counted word a set's aggregate elements hold as shared, before
/// the set is reached from another thread. Text and integer elements are owned
/// copies with no count of their own.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_mark_shared(set: *mut GosSet) {
    ffi_entry!({
        if set.is_null() {
            return;
        }
        // SAFETY: `set` is a handle from compiled code, checked non-null above and live for the
        // whole call, marked by the goroutine holding it before another thread reaches it.
        let set = unsafe { &mut *set };
        // Copies made from now on, on any thread, only count one more holder.
        set.make_shareable();
        let set = &*set;
        // SAFETY: `set` is live, so the words its elements hold are.
        unsafe {
            visit_held(set, |kind, word| {
                crate::c_abi::rc::mark_shared_child(kind, word);
            });
        }
    });
}

/// Calls `f` with each heap value in `set` and its child kind
/// ([`gossamer_abi::rc`]).
///
/// # Safety
/// `set` is live and not written during the call.
pub(crate) unsafe fn visit_held(set: &GosSet, mut f: impl FnMut(i64, *mut u8)) {
    for slots in set.struct_inner.values() {
        for (word, kind) in set.counted_words(slots) {
            match kind {
                CountedWord::Rc => f(gossamer_abi::rc::RC_CHILD_RC, word),
                CountedWord::Vec => f(gossamer_abi::rc::RC_CHILD_VEC, word),
                // SAFETY: `word` is a payload word a stored element holds, probed before it is
                // taken for a copy blob.
                CountedWord::Blob if unsafe { crate::c_abi::rc::copy_blob::is_copy_blob(word) } => {
                    f(gossamer_abi::rc::RC_CHILD_RC, word);
                }
                CountedWord::Blob => {}
            }
        }
    }
}

/// A set's operations for the walks over every container kind.
pub(crate) const SET_OPS: crate::c_abi::kind_ops::KindOps = crate::c_abi::kind_ops::KindOps {
    // SAFETY: the walks pass a live set handle (`KindOps`).
    clone: |handle| unsafe { gos_rt_set_clone(handle.cast()).cast() },
    // SAFETY: the walks pass a live set handle (`KindOps`).
    free: |handle| unsafe { crate::c_abi::map::gos_rt_set_free(handle.cast()) },
    // SAFETY: the walks pass a live set handle (`KindOps`).
    mark_shared: Some(|handle| unsafe { gos_rt_set_mark_shared(handle.cast()) }),
};

/// Boxes `set` as a runtime handle, or places it in the innermost open
/// region, counted by the leak ledger until
/// [`gos_rt_set_free`](crate::c_abi::map::gos_rt_set_free) or the region's pop
/// reclaims it.
fn set_handle(set: GosSet) -> *mut GosSet {
    crate::c_abi::kind_ops::register(crate::c_abi::kind_ops::Kind::Set, SET_OPS);
    crate::c_abi::ledger::set_inc();
    crate::c_abi::rc::region_alloc_handle(set, finalize_region_set)
        .unwrap_or_else(|set| Box::into_raw(Box::new(set)))
}

/// Drops a set its region placed, in place.
///
/// # Safety
///
/// `p` is a set `set_handle` placed in a region, finalized once, at its pop.
unsafe fn finalize_region_set(p: *mut u8) {
    crate::c_abi::ledger::set_dec();
    // SAFETY: the set is dropped once, in place; its region reclaims the storage.
    unsafe { std::ptr::drop_in_place(p.cast::<GosSet>()) };
}

#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_set_new() -> *mut GosSet {
    ffi_entry!({ set_handle(GosSet::default()) })
}

#[unsafe(no_mangle)]
pub extern "C" fn gos_rt_btree_set_new() -> *mut GosSet {
    ffi_entry!({
        let mut set = GosSet::default();
        set.make_ordered();
        set_handle(set)
    })
}

/// Makes `s` a `BTreeSet` in the order of its element type: the type's own
/// `cmp`, at `cmp_addr`, or the description there, or the order of a scalar,
/// as `form` ([`gossamer_abi::cmp_form`]) says. Emitted by the MIR lowering right after construction. Null-safe.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_ordered_by(s: *mut GosSet, cmp_addr: i64, form: i64) {
    ffi_entry!({
        if s.is_null() {
            return;
        }
        // SAFETY: `s` is a handle from compiled code, checked non-null above and live for the whole call.
        let set = unsafe { &mut *s };
        match form {
            gossamer_abi::cmp_form::UNSIGNED => set.word_order = KeyOrder::Unsigned,
            gossamer_abi::cmp_form::FLOAT => set.word_order = KeyOrder::Float,
            _ => set.user_cmp = UserCmp::new(cmp_addr.max(0) as usize, form),
        }
        // The constructor built an empty tree in the signed order.
        if set.word_order != KeyOrder::Signed && set.i64_inner.len() == 0 {
            set.i64_inner = SetTable::default();
        }
        set.make_ordered();
    });
}

/// Marks a set as reading in sorted order (the `BTreeSet` contract).
///
/// # Safety
///
/// `set` is null or a live `Set`.
unsafe fn mark_ordered(set: *mut GosSet) -> *mut GosSet {
    if !set.is_null() {
        // SAFETY: `set` is non-null (checked above) and, per this `unsafe fn`'s contract, a live
        // `Set`.
        unsafe { &mut *set }.make_ordered();
    }
    set
}

/// `xs.clone()` for a `Set` / `BTreeSet` receiver, and the primitive a
/// `let` binding or by-value call argument uses to give the binding an
/// independent table instead of aliasing the source. Every element `GosSet`
/// stores is owned content (a `String`, or a struct's canonical slot bytes)
/// rather than an RC pointer, so a structural `Clone` deep-copies the whole
/// table with no child retain pass needed - unlike `gos_rt_map_clone`.
///
/// `GosSet` carries no refcount of its own (unlike `GosVec` / strings) - a
/// plain pointer copy at a `let` binding either double-frees the table once
/// both bindings' drop points run, or leaves both bindings mutating the
/// same live table.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_clone(src: *const GosSet) -> *mut GosSet {
    ffi_entry!({
        if src.is_null() {
            return gos_rt_set_new();
        }
        // SAFETY: `src` is a handle from compiled code, checked non-null above and live for the
        // whole call. Only the goroutine holding a set writes its header here: one reached from
        // another thread was made shareable when it was marked shared, so sharing it again only
        // counts one more holder of its body.
        set_handle(unsafe { &mut *src.cast_mut() }.share())
    })
}

/// Replaces the set a by-value aggregate field holds with its own clone.
///
/// `slot` is the field's storage address. Emitted after a copy that would
/// otherwise leave two aggregates naming one table: a `GosSet` has no
/// reference count, so a copied field takes a value of its own the way a set
/// binding does. Null-safe.
///
/// # Safety
/// `slot` addresses a `*mut GosSet` field, or is null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_field_clone(slot: *mut *mut GosSet) {
    ffi_entry!({
        if slot.is_null() {
            return;
        }
        // SAFETY: `slot` is non-null (checked above) and addresses a set field (this shim's
        // contract).
        let s = unsafe { slot.read_unaligned() };
        if s.is_null() {
            return;
        }
        // SAFETY: `s` is the field's non-null set, live while the field holds it.
        let cloned = unsafe { gos_rt_set_clone(s) };
        // SAFETY: `slot` is non-null (checked above) and addresses a set field (this shim's
        // contract).
        unsafe { slot.write_unaligned(cloned) };
    });
}

/// Frees the set a by-value aggregate field owns and nulls the slot.
///
/// Nulling makes the release idempotent, so the drop pass may book it at more
/// than one exit edge of the same field without the second booking touching a
/// freed table. Null-safe.
///
/// # Safety
/// `slot` addresses a `*mut GosSet` field, or is null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_field_release(slot: *mut *mut GosSet) {
    ffi_entry!({
        // A field of an aggregate in region storage is reclaimed by its
        // region's pop, which may already have run.
        if slot.is_null() || crate::c_abi::rc::in_region_arena(slot.cast()) {
            return;
        }
        // SAFETY: `slot` is non-null (checked above) and addresses a set field (this shim's
        // contract).
        let s = unsafe { slot.read_unaligned() };
        if s.is_null() {
            return;
        }
        // SAFETY: `slot` is non-null (checked above) and addresses a set field (this shim's
        // contract).
        unsafe { slot.write_unaligned(std::ptr::null_mut()) };
        // SAFETY: `s` is the set the field owned, which the nulled slot no longer names.
        unsafe { crate::c_abi::gos_rt_set_free(s) };
    });
}

/// `*dst = src` through a `&mut Set`: the table every holder of the
/// reference names keeps its identity and takes a copy of `src`'s elements.
///
/// # Safety
/// `dst` and `src` are live `GosSet`s or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_assign(dst: *mut GosSet, src: *const GosSet) {
    ffi_entry!({
        if dst.is_null() || src.is_null() || std::ptr::addr_eq(dst.cast_const(), src) {
            return;
        }
        // SAFETY: `src` and `dst` are this shim's `Set` arguments, non-null (checked above), live
        // for the call, and only the goroutine holding a set writes its header (see
        // `gos_rt_set_clone`).
        let copy = unsafe { &mut *src.cast_mut() }.share();
        // SAFETY: as above.
        let target = unsafe { &mut *dst };
        target.own = copy.own;
        target.shared = copy.shared;
    });
}

/// Builds a set from a `GosVec` of scalar slots. `Set::from(values)` where
/// `values` is a runtime sequence rather than a literal list; the literal
/// form is unrolled into individual inserts at lowering time.
///
/// # Safety
/// `v` must be null or a live `GosVec` whose slots hold `i64` elements.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_from_vec_i64(v: *const GosVec) -> *mut GosSet {
    ffi_entry!({
        let mut set = GosSet::default();
        // SAFETY: `v` is this shim's argument, null or a live `Vec` (C-ABI contract).
        if let Some(vec) = unsafe { crate::c_abi::vec::VecView::of(v) } {
            // Each element reads at the width the header declares, so a byte-packed `Vec<u8>` or
            // `Vec<bool>` answers its own values.
            for word in vec.words() {
                set.i64_inner.add(word);
            }
        }
        set_handle(set)
    })
}

/// Builds a set from a `GosVec` of string slots.
///
/// # Safety
/// `v` must be null or a live `GosVec` whose slots hold `*const c_char`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_from_vec_str(v: *const GosVec) -> *mut GosSet {
    ffi_entry!({
        let mut set = GosSet::default();
        // SAFETY: `v` is this shim's argument, null or a live `Vec<String>` (C-ABI contract).
        if let Some(vec) = unsafe { crate::c_abi::vec::StrVecView::of(v) } {
            for i in (0..vec.len()).filter(|&i| !vec.is_null(i)) {
                set.inner.add(vec.text(i));
            }
        }
        set_handle(set)
    })
}

/// `BTreeSet::from(values)`; the ordered set shares this representation and
/// sorts on iteration.
///
/// # Safety
/// Same contract as [`gos_rt_set_from_vec_i64`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_btree_set_from_vec_i64(v: *const GosVec) -> *mut GosSet {
    // SAFETY: `v` is this shim's argument under the contract the builder states,
    // and the set `mark_ordered` receives is the one it just built, or null.
    unsafe { mark_ordered(gos_rt_set_from_vec_i64(v)) }
}

/// # Safety
/// Same contract as [`gos_rt_set_from_vec_str`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_btree_set_from_vec_str(v: *const GosVec) -> *mut GosSet {
    // SAFETY: `v` is this shim's argument under the contract the builder states,
    // and the set `mark_ordered` receives is the one it just built, or null.
    unsafe { mark_ordered(gos_rt_set_from_vec_str(v)) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_insert(s: *mut GosSet, key: *const c_char) -> i64 {
    ffi_entry!({
        if s.is_null() || key.is_null() {
            return 0;
        }
        // SAFETY: `key` is a String argument from compiled code, null or a live string body for the whole call.
        let k = unsafe { crate::c_abi::gos_str_arg_string(key) };
        // SAFETY: `s` is a handle from compiled code, checked non-null above and live for the whole call.
        let s = unsafe { &mut *s };
        let added = s.inner.add(k);
        // The set keeps a copy of the text, so the share the consuming call
        // handed over goes back.
        // SAFETY: `key` arrived as a consuming-call argument, so this call owns the share it
        // releases (C-ABI contract).
        unsafe { crate::c_abi::string::consume_moved_string_typed(key.cast_mut()) };
        i64::from(added)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_contains(s: *const GosSet, key: *const c_char) -> i64 {
    ffi_entry!({
        if s.is_null() || key.is_null() {
            return 0;
        }
        // SAFETY: `key` is a String argument from compiled code, null or a live string body for the whole call.
        let bytes = unsafe { crate::c_abi::gos_str_arg_bytes(key) };
        // Gossamer strings are always valid UTF-8 at the source level.
        // SAFETY: a live string body holds valid UTF-8 (C-ABI contract).
        let k: &str = unsafe { std::str::from_utf8_unchecked(bytes) };
        // SAFETY: `s` is a handle from compiled code, checked non-null above and live for the whole call.
        let s = unsafe { &*s };
        i64::from(s.inner.contains_key(k))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_remove(s: *mut GosSet, key: *const c_char) -> i64 {
    ffi_entry!({
        if s.is_null() || key.is_null() {
            return 0;
        }
        // SAFETY: `key` is a String argument from compiled code, null or a live string body for the whole call.
        let bytes = unsafe { crate::c_abi::gos_str_arg_bytes(key) };
        // Gossamer strings are always valid UTF-8 at the source level.
        // SAFETY: a live string body holds valid UTF-8 (C-ABI contract).
        let k: &str = unsafe { std::str::from_utf8_unchecked(bytes) };
        // SAFETY: `s` is a handle from compiled code, checked non-null above and live for the whole call.
        let s = unsafe { &mut *s };
        i64::from(s.inner.remove(k).is_some())
    })
}

// `HashSet<i64>` keeps its own numeric table. The MIR dispatch routes
// i64-element sets to these entry points and routes `to_vec` to the i64
// reader, which sorts numerically to match the VM's `MapKey::Int` ordering.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_insert_i64(s: *mut GosSet, key: i64) -> i64 {
    ffi_entry!({
        if s.is_null() {
            return 0;
        }
        // SAFETY: `s` is a handle from compiled code, checked non-null above and live for the whole call.
        let s = unsafe { &mut *s };
        i64::from(s.i64_inner.add(key))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_contains_i64(s: *const GosSet, key: i64) -> i64 {
    ffi_entry!({
        if s.is_null() {
            return 0;
        }
        // SAFETY: `s` is a handle from compiled code, checked non-null above and live for the whole call.
        let s = unsafe { &*s };
        i64::from(s.i64_inner.contains_key(&key))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_remove_i64(s: *mut GosSet, key: i64) -> i64 {
    ffi_entry!({
        if s.is_null() {
            return 0;
        }
        // SAFETY: `s` is a handle from compiled code, checked non-null above and live for the whole call.
        let s = unsafe { &mut *s };
        i64::from(s.i64_inner.remove(&key).is_some())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_len(s: *const GosSet) -> i64 {
    ffi_entry!({
        if s.is_null() {
            return 0;
        }
        // SAFETY: `s` is a handle from compiled code, checked non-null above and live for the whole call.
        let s = unsafe { &*s };
        (s.inner.len() + s.i64_inner.len() + s.struct_inner.len()) as i64
    })
}

/// Return 1 when the set holds no elements, 0 otherwise.
///
/// # Safety
/// `s` is null or a live `GosSet`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_is_empty(s: *const GosSet) -> i32 {
    // SAFETY: `s` is this shim's argument, live for the call (C-ABI contract) or null, which
    // `gos_rt_set_len` accepts.
    ffi_entry!({ i32::from(unsafe { gos_rt_set_len(s) } <= 0) })
}

/// How a set opens when it is rendered: its own literal spelling, the
/// same one a program writes to build it. A `Set` and a `BTreeSet` are
/// both written `#{..}`, so both render that way.
fn set_format_open() -> &'static str {
    "#{"
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_format_i64(s: *const GosSet, _ordered: i32) -> *mut c_char {
    ffi_entry!({
        let mut out = String::from(set_format_open());
        if !s.is_null() {
            // SAFETY: `s` is non-null (checked above) and live for the call (C-ABI contract).
            let set = unsafe { &*s };
            let mut keys: Vec<i64> = set.i64_inner.keys().copied().collect();
            keys.sort_unstable();
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                out.push_str(&crate::builtins::format_int(*key));
            }
        }
        out.push('}');
        crate::c_abi::string::alloc_cstring(out.as_bytes())
    })
}

/// Renders a set of `bool`, `char`, or float words, in the order of their
/// values, each read through `tag`.
///
/// # Safety
/// `s` is null or a live set whose elements are words of the kind `tag` names.
unsafe fn render_set_words(out: &mut String, s: *const GosSet, tag: u8) {
    out.push_str(set_format_open());
    // SAFETY: `s` is null or live (this `unsafe fn`'s caller).
    if let Some(set) = unsafe { s.as_ref() } {
        let mut keys: Vec<i64> = set.i64_inner.keys().copied().collect();
        // Tag 2 is `f64` (see `render_tagged_word`).
        let order = match tag {
            2 | gossamer_abi::TUPLE_TAG_F32 => KeyOrder::Float,
            _ => KeyOrder::Signed,
        };
        keys.sort_unstable_by_key(|key| order.rank(*key));
        for (index, key) in keys.iter().enumerate() {
            if index > 0 {
                out.push_str(", ");
            }
            // SAFETY: `tag` names the scalar element type, so the word renders as a value and
            // is never read as a handle.
            unsafe { crate::c_abi::desc_format::render_tagged_word(out, *key, tag) };
        }
    }
    out.push('}');
}

/// Renders a set whose element descriptor starts at `elem_desc` in `tags`, in
/// the set's order. `stored` is the [`gossamer_abi::set_storage`] its
/// elements are held in.
///
/// # Safety
/// `s` is null or a live set of the elements `tags` describes, held as
/// `stored` says.
pub(crate) unsafe fn render_set_elements(
    out: &mut String,
    s: *const GosSet,
    tags: crate::c_abi::desc_format::DescStream,
    elem_desc: usize,
    stored: u8,
) {
    use crate::c_abi::desc_format::{Storage, render_desc_storage};
    if stored == gossamer_abi::set_storage::WORD {
        // SAFETY: `s` holds words of the kind the element's one-byte descriptor names.
        return unsafe { render_set_words(out, s, tags.byte(elem_desc)) };
    }
    let storage = if stored == gossamer_abi::set_storage::NODE {
        Storage::ByWord
    } else {
        Storage::Inline
    };
    out.push_str(set_format_open());
    // SAFETY: `s` is null or live (this `unsafe fn`'s caller).
    if let Some(set) = unsafe { s.as_ref() } {
        let elements = set
            .sorted_aggregate_keys()
            .into_iter()
            .filter_map(|key| set.struct_inner.get(key));
        for (index, slots) in elements.enumerate() {
            if index > 0 {
                out.push_str(", ");
            }
            let mut cursor = elem_desc;
            // SAFETY: `slots` is a stored element laid out as `tags` describes.
            unsafe { render_desc_storage(out, slots.as_ptr(), tags, &mut cursor, storage) };
        }
        // An enum with no payload is held as its variant's index, a one-word slot.
        let mut words: Vec<i64> = set.i64_inner.keys().copied().collect();
        words.sort_unstable();
        for (index, word) in words.iter().enumerate() {
            if index > 0 {
                out.push_str(", ");
            }
            let mut cursor = elem_desc;
            // SAFETY: the word is one slot of the element `tags` describes.
            unsafe {
                render_desc_storage(
                    out,
                    std::ptr::from_ref(word).cast(),
                    tags,
                    &mut cursor,
                    Storage::Inline,
                );
            }
        }
    }
    out.push('}');
}

/// Renders an integer-table set whose elements were declared `bool`, `char`,
/// or `f64`: the same slots as [`gos_rt_set_format_i64`], read through the
/// element's own tag so each reads as the value it holds.
///
/// # Safety
/// `s` is a live `GosSet` or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_format_tagged(
    s: *const GosSet,
    _ordered: i32,
    tag: i32,
) -> *mut c_char {
    ffi_entry!({
        let mut out = String::new();
        // SAFETY: `s` is null or a live set of `tag` words (this shim's contract).
        unsafe { render_set_words(&mut out, s, tag as u8) };
        crate::c_abi::string::alloc_cstring(out.as_bytes())
    })
}

/// Renders a set whose elements are aggregates, each stored as its canonical
/// slot bytes and rendered through the descriptor `tags` addresses.
///
/// # Safety
/// `s` is a live `GosSet` and `tags` addresses a descriptor for its elements.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_set_format_desc(
    s: *const GosSet,
    _ordered: i32,
    tags: *const u8,
) -> *mut c_char {
    ffi_entry_passthrough!({
        let mut out = String::new();
        // SAFETY: `s` is null or live and `tags`, when non-null, addresses the descriptor of its
        // elements (this shim's contract).
        unsafe {
            let tags = (!tags.is_null()).then(|| crate::c_abi::desc_format::DescStream::new(tags));
            let s = if tags.is_some() { s } else { std::ptr::null() };
            let tags =
                tags.unwrap_or(crate::c_abi::desc_format::DescStream::bare(std::ptr::null()));
            render_set_elements(&mut out, s, tags, 0, gossamer_abi::set_storage::SLOTS);
        }
        crate::c_abi::string::alloc_cstring(out.as_bytes())
    })
}

/// Renders an integer set whose elements were declared `u64` / `usize`: the
/// same slots as [`gos_rt_set_format_i64`], read as unsigned so an element at
/// or above `i64::MAX` shows its own decimal.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_format_u64(s: *const GosSet, _ordered: i32) -> *mut c_char {
    ffi_entry!({
        let mut out = String::from(set_format_open());
        if !s.is_null() {
            // SAFETY: `s` is non-null (checked above) and live for the call (C-ABI contract).
            let set = unsafe { &*s };
            let mut keys: Vec<u64> = set.i64_inner.keys().map(|n| *n as u64).collect();
            keys.sort_unstable();
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                out.push_str(&crate::builtins::format_uint(*key));
            }
        }
        out.push('}');
        crate::c_abi::string::alloc_cstring(out.as_bytes())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_format_string(s: *const GosSet, _ordered: i32) -> *mut c_char {
    ffi_entry!({
        let mut out = String::from(set_format_open());
        if !s.is_null() {
            // SAFETY: `s` is non-null (checked above) and live for the call (C-ABI contract).
            let set = unsafe { &*s };
            let mut keys: Vec<&str> = set.inner.keys().map(String::as_str).collect();
            keys.sort_unstable();
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                crate::c_abi::desc_format::push_quoted_str(&mut out, key);
            }
        }
        out.push('}');
        crate::c_abi::string::alloc_cstring(out.as_bytes())
    })
}

/// Snapshots a string set's keys into a fresh `Vec<String>`: sorted for a
/// `BTreeSet`, and otherwise in the table's own order, which a `Set` gives no
/// meaning to beyond being the same on every tier.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_to_vec(s: *const GosSet) -> *mut crate::c_abi::vec::GosVec {
    ffi_entry!({
        let out = {
            crate::c_abi::vec::gos_rt_vec_new_typed(8, crate::c_abi::vec::vec_elem_kind::STRING)
        };
        if s.is_null() {
            return out;
        }
        // SAFETY: `s` is a handle from compiled code, checked non-null above and live for the whole call.
        let s = unsafe { &*s };
        let mut keys: Vec<&str> = s.inner.keys().map(String::as_str).collect();
        if s.ordered {
            keys.sort_unstable();
        }
        for k in keys {
            let cstr = crate::c_abi::string::alloc_cstring(k.as_bytes());
            let slot = (cstr as usize as i64).to_ne_bytes();
            // SAFETY: `out` is the fresh vec made above, or null, which `gos_rt_vec_push`
            // accepts, and `slot` is one 8-byte element.
            unsafe { crate::c_abi::vec::gos_rt_vec_push(out, slot.as_ptr()) };
        }
        out
    })
}

/// Snapshots an i64 set's keys into a fresh `Vec<i64>`: sorted numerically for
/// a `BTreeSet`, and otherwise in the table's own order.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_to_vec_i64(s: *const GosSet) -> *mut crate::c_abi::vec::GosVec {
    ffi_entry!({
        // SAFETY: `s` is this shim's argument, null or live for the call (C-ABI contract), which
        // `set_to_vec_ordered` accepts.
        unsafe { set_to_vec_ordered(s, crate::c_abi::map::KeyOrder::Signed) }
    })
}

/// [`gos_rt_set_to_vec_i64`] for a set whose elements were declared `u64` /
/// `usize`: a `BTreeSet` of them reads in unsigned order.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_to_vec_u64(s: *const GosSet) -> *mut crate::c_abi::vec::GosVec {
    ffi_entry!({
        // SAFETY: `s` is this shim's argument, null or live for the call (C-ABI contract), which
        // `set_to_vec_ordered` accepts.
        unsafe { set_to_vec_ordered(s, crate::c_abi::map::KeyOrder::Unsigned) }
    })
}

/// The integer elements of `s` as a fresh `Vec`, in `order` for a `BTreeSet`.
///
/// # Safety
/// `s` is null or a live `GosSet`.
unsafe fn set_to_vec_ordered(
    s: *const GosSet,
    order: crate::c_abi::map::KeyOrder,
) -> *mut crate::c_abi::vec::GosVec {
    {
        let out = {
            crate::c_abi::vec::gos_rt_vec_new_typed(8, crate::c_abi::vec::vec_elem_kind::PRIMITIVE)
        };
        if s.is_null() {
            return out;
        }
        // SAFETY: `s` is non-null (checked above), and this `unsafe fn`'s caller passes a live
        // `Set`.
        let s = unsafe { &*s };
        let mut keys: Vec<i64> = s.i64_inner.keys().copied().collect();
        if s.ordered {
            let order = match s.word_order {
                KeyOrder::Signed => order,
                declared => declared,
            };
            keys.sort_unstable_by_key(|key| order.rank(*key));
        }
        for k in keys {
            // SAFETY: `out` is the fresh vec made above, or null, which `gos_rt_vec_push_i64`
            // accepts.
            unsafe { crate::c_abi::vec::gos_rt_vec_push_i64(out, k) };
        }
        out
    }
}

/// Snapshots the intersection of two string sets without first allocating a
/// temporary `HashSet`. This is the native lowering for
/// `left.intersection(right).iter()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_intersection_to_vec(
    a: *const GosSet,
    b: *const GosSet,
) -> *mut crate::c_abi::vec::GosVec {
    ffi_entry!({
        let out = {
            crate::c_abi::vec::gos_rt_vec_new_typed(8, crate::c_abi::vec::vec_elem_kind::STRING)
        };
        // SAFETY: `a`, `b` are this shim's arguments, live for the call (C-ABI contract) or null,
        // which `set_refs` accepts.
        let (a, b) = unsafe { set_refs(a, b) };
        let mut keys: Vec<&str> = a.inner.common_keys(&b.inner).map(String::as_str).collect();
        if a.ordered {
            keys.sort_unstable();
        }
        for key in keys {
            let cstr = crate::c_abi::string::alloc_cstring(key.as_bytes());
            let slot = (cstr as usize as i64).to_ne_bytes();
            // SAFETY: `out` is the fresh vec made above, or null, which `gos_rt_vec_push`
            // accepts, and `slot` is one 8-byte element.
            unsafe { crate::c_abi::vec::gos_rt_vec_push(out, slot.as_ptr()) };
        }
        out
    })
}

/// i64 counterpart of [`gos_rt_set_intersection_to_vec`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_intersection_to_vec_i64(
    a: *const GosSet,
    b: *const GosSet,
) -> *mut crate::c_abi::vec::GosVec {
    ffi_entry!({
        let out = {
            crate::c_abi::vec::gos_rt_vec_new_typed(8, crate::c_abi::vec::vec_elem_kind::PRIMITIVE)
        };
        // SAFETY: `a`, `b` are this shim's arguments, live for the call (C-ABI contract) or null,
        // which `set_refs` accepts.
        let (a, b) = unsafe { set_refs(a, b) };
        let mut keys: Vec<i64> = a.i64_inner.common_keys(&b.i64_inner).copied().collect();
        if a.ordered {
            keys.sort_unstable_by_key(|key| a.word_order.rank(*key));
        }
        for key in keys {
            // SAFETY: `out` is the fresh vec made above, or null, which `gos_rt_vec_push_i64`
            // accepts.
            unsafe { crate::c_abi::vec::gos_rt_vec_push_i64(out, key) };
        }
        out
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_clear(s: *mut GosSet) -> *mut GosSet {
    ffi_entry!({
        if !s.is_null() {
            // SAFETY: `s` is non-null (checked above) and live for the call (C-ABI contract).
            let s = unsafe { &mut *s };
            s.inner.clear();
            s.i64_inner.clear();
            for slots in s.struct_inner.values() {
                // SAFETY: every stored element holds a share of each counted word.
                unsafe { s.release_element(slots) };
            }
            s.struct_inner.clear();
        }
        s
    })
}

/// Borrows the two operand sets, or returns empty borrows for null
/// pointers so the algebra shims never deref a null handle.
///
/// # Safety
/// `a` and `b` are each null or a live `GosSet` for `'a`, written by nothing
/// else meanwhile.
unsafe fn set_refs<'a>(a: *const GosSet, b: *const GosSet) -> (&'a GosSet, &'a GosSet) {
    static EMPTY: std::sync::OnceLock<GosSet> = std::sync::OnceLock::new();
    let empty = EMPTY.get_or_init(GosSet::default);
    // SAFETY: this `unsafe fn`'s caller passes `a` and `b` null or live for `'a`.
    let (a, b) = unsafe { (a.as_ref(), b.as_ref()) };
    (a.unwrap_or(empty), b.unwrap_or(empty))
}

/// Combines two sets element-family by element-family. Each family is
/// independent, so a set only ever populates one of them and the other
/// combinations reduce to empty tables.
///
/// # Safety
/// `a` and `b` are each null or a live `GosSet`.
unsafe fn set_combine(
    a: *const GosSet,
    b: *const GosSet,
    text: impl Fn(&SetTable<String>, &SetTable<String>) -> SetTable<String>,
    ints: impl Fn(&SetTable<i64>, &SetTable<i64>) -> SetTable<i64>,
    aggregates: impl Fn(&AggregateTable, &AggregateTable) -> AggregateTable,
) -> *mut GosSet {
    // SAFETY: this `unsafe fn`'s caller passes `a`, `b` live or null, which `set_refs` accepts.
    let (a, b) = unsafe { set_refs(a, b) };
    let combined = SetBody {
        inner: text(&a.inner, &b.inner),
        i64_inner: ints(&a.i64_inner, &b.i64_inner),
        struct_inner: aggregates(&a.struct_inner, &b.struct_inner),
        node_elements: a.node_elements || b.node_elements,
        // Both operands order their elements the same way, so either side's
        // comparator is the result's.
        user_cmp: a.user_cmp.or(b.user_cmp),
        // Both operands hold one element type, so either side's descriptor
        // describes the result's elements.
        skey_desc: a.skey_desc.clone().or_else(|| b.skey_desc.clone()),
        // The result is read the way the receiver is: `a.union(b)` on a
        // `BTreeSet` answers a `BTreeSet`.
        ordered: a.ordered,
        word_order: a.word_order,
    };
    // The combined table copied its elements' slots out of the operands.
    combined.retain_all_elements();
    set_handle(GosSet::from(combined))
}

/// True when `pred` holds for every element family of the two operands.
///
/// # Safety
/// `a` and `b` are each null or a live `GosSet`.
unsafe fn set_relation(
    a: *const GosSet,
    b: *const GosSet,
    text: impl Fn(&SetTable<String>, &SetTable<String>) -> bool,
    ints: impl Fn(&SetTable<i64>, &SetTable<i64>) -> bool,
    aggregates: impl Fn(&AggregateTable, &AggregateTable) -> bool,
) -> i64 {
    // SAFETY: this `unsafe fn`'s caller passes `a`, `b` live or null, which `set_refs` accepts.
    let (a, b) = unsafe { set_refs(a, b) };
    i64::from(
        text(&a.inner, &b.inner)
            && ints(&a.i64_inner, &b.i64_inner)
            && aggregates(&a.struct_inner, &b.struct_inner),
    )
}

/// The key an aggregate at `key` is stored under in `s`: its slots for a
/// set ordered by a `cmp` the program writes, which reads them, and its
/// canonical bytes under `desc` otherwise.
///
/// # Safety
/// `s` is null or a live set, and `key` and `desc` are live or null.
unsafe fn aggregate_element_key(
    s: *const GosSet,
    key: *const u8,
    desc: *const c_char,
) -> Option<Vec<u8>> {
    // SAFETY: `s` is null or a live set (this `unsafe fn`'s caller).
    if let Some(set) = unsafe { s.as_ref() }
        && set.user_cmp.is_some()
    {
        if key.is_null() || desc.is_null() {
            return None;
        }
        // SAFETY: `desc` is a live descriptor string (checked non-null above).
        let width = unsafe { crate::c_abi::slot_key::desc_width(desc) };
        // SAFETY: `key` is non-null and holds the `width` bytes `desc` describes (caller
        // contract).
        return Some(unsafe { std::slice::from_raw_parts(key, width) }.to_vec());
    }
    // SAFETY: `key` and `desc` are live or null (caller contract), which it accepts.
    unsafe { crate::c_abi::map::build_skey_for_set(key, desc) }
}

/// Inserts a struct or tuple by value. `desc` is the same slot descriptor as
/// the aggregate-keyed HashMap ABI, so equal values at different addresses
/// remain equal in the native runtime.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_insert_skey(
    s: *mut GosSet,
    key: *const u8,
    desc: *const c_char,
) -> i64 {
    ffi_entry!({
        // SAFETY: `key`, `desc` are this shim's arguments, live for the call (C-ABI contract) or
        // null, which `aggregate_element_key` accepts.
        let Some(canonical) = (unsafe { aggregate_element_key(s, key, desc) }) else {
            return 0;
        };
        if s.is_null() {
            return 0;
        }
        // SAFETY: `desc` is this shim's descriptor argument, null or live for the call.
        let width = unsafe { crate::c_abi::slot_key::desc_width(desc) };
        // SAFETY: `key` is non-null (`aggregate_element_key` returned `Some`) and holds the `width`
        // bytes of slots `desc` describes (C-ABI contract).
        let mut slots = unsafe { std::slice::from_raw_parts(key, width) }.to_vec();
        // A `Vec` element takes at least one word, which a value with no fields
        // fills with zeros.
        slots.resize(width.max(8), 0);
        let slots = slots.into_boxed_slice();
        // SAFETY: `s` is a handle from compiled code, checked non-null above and live for the whole call.
        let s = unsafe { &mut *s };
        if s.skey_desc.is_none() {
            // SAFETY: `desc` is a String argument from compiled code, null or a live string body for the whole call.
            s.skey_desc = Some(unsafe { crate::c_abi::gos_str_arg_bytes(desc) }.into());
            s.order_aggregates();
        }
        // The inserted key arrives holding shares of its counted words. A new
        // element keeps them; an equal element already present stays, and the
        // moved key's shares go back.
        if s.struct_inner.contains_key(canonical.as_slice()) {
            // SAFETY: `slots` holds the moved key's shares, which this call now gives back.
            unsafe { s.release_element(&slots) };
            return 0;
        }
        s.struct_inner.insert(canonical.into_boxed_slice(), slots);
        1
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_contains_skey(
    s: *const GosSet,
    key: *const u8,
    desc: *const c_char,
) -> i64 {
    ffi_entry!({
        // SAFETY: `key`, `desc` are this shim's arguments, live for the call (C-ABI contract) or
        // null, which `aggregate_element_key` accepts.
        let Some(canonical) = (unsafe { aggregate_element_key(s, key, desc) }) else {
            return 0;
        };
        if s.is_null() {
            return 0;
        }
        // SAFETY: `s` is a handle from compiled code, checked non-null above and live for the whole call.
        let s = unsafe { &*s };
        i64::from(s.struct_inner.contains_key(canonical.as_slice()))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_remove_skey(
    s: *mut GosSet,
    key: *const u8,
    desc: *const c_char,
) -> i64 {
    ffi_entry!({
        // SAFETY: `key`, `desc` are this shim's arguments, live for the call (C-ABI contract) or
        // null, which `aggregate_element_key` accepts.
        let Some(canonical) = (unsafe { aggregate_element_key(s, key, desc) }) else {
            return 0;
        };
        if s.is_null() {
            return 0;
        }
        // SAFETY: `s` is a handle from compiled code, checked non-null above and live for the whole call.
        let s = unsafe { &mut *s };
        match s.struct_inner.remove(canonical.as_slice()) {
            Some(slots) => {
                // SAFETY: `slots` left the set with the shares the set held, which go back here.
                unsafe { s.release_element(&slots) };
                1
            }
            None => 0,
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_to_vec_skey(
    s: *const GosSet,
    desc: *const c_char,
) -> *mut crate::c_abi::vec::GosVec {
    ffi_entry!({
        if desc.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: `desc` is this shim's descriptor argument, null or live for the call.
        let width = unsafe { crate::c_abi::slot_key::desc_str_elem_stride(desc) };
        let out = {
            crate::c_abi::vec::gos_rt_vec_new_typed(
                width as u32,
                crate::c_abi::vec::flat_aggregate_kind(width as u32),
            )
        };
        if s.is_null() {
            return out;
        }
        // SAFETY: `s` is a handle from compiled code, checked non-null above and live for the whole call.
        let s = unsafe { &*s };
        // Each pushed element takes the vec's own share of its counted words.
        // SAFETY: `out` is the live vec built above.
        unsafe { crate::c_abi::vec::vec_own_slot_children(out, &s.element_slot_children()) };
        let entries: Vec<&[u8]> = if s.ordered {
            s.sorted_aggregate_keys()
                .into_iter()
                .filter_map(|key| s.struct_inner.get(key).map(AsRef::as_ref))
                .collect()
        } else {
            s.struct_inner.values().map(AsRef::as_ref).collect()
        };
        for slots in entries {
            // SAFETY: `out` is the fresh vec made above, or null, which `gos_rt_vec_push`
            // accepts, and `slots` holds one element of its width.
            unsafe { crate::c_abi::vec::gos_rt_vec_push(out, slots.as_ptr()) };
        }
        out
    })
}

/// Aggregate-key counterpart of [`gos_rt_set_intersection_to_vec`]. It reads in
/// the receiver's own order while avoiding the cloned keys and slots of an
/// intermediate intersection set.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_intersection_to_vec_skey(
    a: *const GosSet,
    b: *const GosSet,
    desc: *const c_char,
) -> *mut crate::c_abi::vec::GosVec {
    ffi_entry!({
        if desc.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: `desc` is this shim's descriptor argument, null or live for the call.
        let width = unsafe { crate::c_abi::slot_key::desc_str_elem_stride(desc) };
        let out = {
            crate::c_abi::vec::gos_rt_vec_new_typed(
                width as u32,
                crate::c_abi::vec::flat_aggregate_kind(width as u32),
            )
        };
        if a.is_null() || b.is_null() {
            return out;
        }
        // SAFETY: `a` and `b` are non-null (checked above) and live for the call (C-ABI
        // contract).
        let (a, b) = unsafe { (&*a, &*b) };
        // Each pushed element takes the vec's own share of its counted words.
        // SAFETY: `out` is the live vec built above.
        unsafe { crate::c_abi::vec::vec_own_slot_children(out, &a.element_slot_children()) };
        let mut entries: Vec<_> = a
            .struct_inner
            .iter()
            .filter(|(key, _)| b.struct_inner.contains_key(key.as_ref()))
            .collect();
        if a.ordered {
            entries.sort_unstable_by_key(|(key, _)| *key);
        }
        for (_, slots) in entries {
            // SAFETY: `out` is the fresh vec made above, or null, which `gos_rt_vec_push`
            // accepts, and `slots` holds one element of its width.
            unsafe { crate::c_abi::vec::gos_rt_vec_push(out, slots.as_ptr()) };
        }
        out
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_union(a: *const GosSet, b: *const GosSet) -> *mut GosSet {
    ffi_entry!({
        // SAFETY: `a` and `b` are this shim's arguments, each null or live for the call (C-ABI
        // contract), which `set_combine` accepts.
        unsafe {
            set_combine(
                a,
                b,
                OrdTable::union,
                OrdTable::union,
                AggregateTable::union,
            )
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_intersection(
    a: *const GosSet,
    b: *const GosSet,
) -> *mut GosSet {
    ffi_entry!({
        // SAFETY: `a` and `b` are this shim's arguments, each null or live for the call (C-ABI
        // contract), which `set_combine` accepts.
        unsafe {
            set_combine(
                a,
                b,
                OrdTable::intersection,
                OrdTable::intersection,
                AggregateTable::intersection,
            )
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_intersection_skey(
    a: *const GosSet,
    b: *const GosSet,
) -> *mut GosSet {
    ffi_entry!({
        // SAFETY: `a` and `b` are this shim's arguments, each null or live for the call (C-ABI
        // contract), which `set_combine` accepts.
        unsafe {
            set_combine(
                a,
                b,
                OrdTable::intersection,
                OrdTable::intersection,
                AggregateTable::intersection,
            )
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_difference(a: *const GosSet, b: *const GosSet) -> *mut GosSet {
    ffi_entry!({
        // SAFETY: `a` and `b` are this shim's arguments, each null or live for the call (C-ABI
        // contract), which `set_combine` accepts.
        unsafe {
            set_combine(
                a,
                b,
                OrdTable::difference,
                OrdTable::difference,
                AggregateTable::difference,
            )
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_symmetric_difference(
    a: *const GosSet,
    b: *const GosSet,
) -> *mut GosSet {
    ffi_entry!({
        // SAFETY: `a` and `b` are this shim's arguments, each null or live for the call (C-ABI
        // contract), which `set_combine` accepts.
        unsafe {
            set_combine(
                a,
                b,
                OrdTable::symmetric_difference,
                OrdTable::symmetric_difference,
                AggregateTable::symmetric_difference,
            )
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_is_subset(a: *const GosSet, b: *const GosSet) -> i64 {
    ffi_entry!({
        // SAFETY: `a` and `b` are this shim's arguments, each null or live for the call (C-ABI
        // contract), which `set_relation` accepts.
        unsafe {
            set_relation(a, b, SetTable::is_subset, SetTable::is_subset, |x, y| {
                x.keys().all(|key| y.contains_key(key.as_ref()))
            })
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_is_superset(a: *const GosSet, b: *const GosSet) -> i64 {
    ffi_entry!({
        // SAFETY: `a` and `b` are this shim's arguments, each null or live for the call (C-ABI
        // contract), which `set_relation` accepts.
        unsafe {
            set_relation(
                a,
                b,
                SetTable::is_superset,
                SetTable::is_superset,
                |x, y| y.keys().all(|key| x.contains_key(key.as_ref())),
            )
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_is_disjoint(a: *const GosSet, b: *const GosSet) -> i64 {
    ffi_entry!({
        // SAFETY: `a` and `b` are this shim's arguments, each null or live for the call (C-ABI
        // contract), which `set_relation` accepts.
        unsafe {
            set_relation(
                a,
                b,
                SetTable::is_disjoint,
                SetTable::is_disjoint,
                |x, y| !x.keys().any(|key| y.contains_key(key.as_ref())),
            )
        }
    })
}

// ---------------------------------------------------------------
// Enum elements. A user enum's value is a counted node, so a set of
// them keys by the same canonical discriminant-and-payload bytes an
// enum-keyed map uses, and stores the node itself as the element -
// two equal-valued nodes then share one slot, exactly as they do in
// the interpreter.
// ---------------------------------------------------------------

/// The key an enum node is stored under in `s`: the node word for a set its
/// element type orders, its canonical bytes otherwise, or `None` when the
/// descriptor does not describe it.
///
/// # Safety
/// `s` is null or a live set, `node` an enum node word, and `desc` its
/// variant-layout descriptor.
unsafe fn enum_element_key(s: *const GosSet, node: *mut u8, desc: *const i64) -> Option<Vec<u8>> {
    // The element type's own order reads the node itself, so a set ordered by
    // one keys its elements by node word, as a map ordered by one does.
    // SAFETY: `s` is null or a live set (this `unsafe fn`'s caller).
    if let Some(set) = unsafe { s.as_ref() }
        && set.user_cmp.is_some()
    {
        return Some((node as usize as i64).to_le_bytes().to_vec());
    }
    // SAFETY: this `unsafe fn`'s caller passes `node` as an enum node word and `desc` as its
    // descriptor.
    unsafe { crate::c_abi::map::enum_canonical_key(node, desc) }
}

/// Inserts an enum element by value, answering 1 when it was not present.
///
/// # Safety
/// `node` is an enum node and `desc` its variant-layout descriptor.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_insert_ekey(
    s: *mut GosSet,
    node: *mut u8,
    desc: *const i64,
) -> i64 {
    ffi_entry!({
        // SAFETY: `node` is an enum node word and `desc` its descriptor (this shim's contract).
        let Some(key) = (unsafe { enum_element_key(s, node, desc) }) else {
            return 0;
        };
        if s.is_null() {
            return 0;
        }
        let slots = (node as usize as i64).to_le_bytes().to_vec();
        // SAFETY: `s` is a handle from compiled code, checked non-null above and live for the whole call.
        let s = unsafe { &mut *s };
        if !s.node_elements {
            s.node_elements = true;
            s.order_aggregates();
        }
        // The node arrives as a moved share: a new element keeps it, and an
        // equal element already present stays while the moved share goes back.
        if s.struct_inner.contains_key(key.as_slice()) {
            // SAFETY: `slots` holds the moved node's share, which this call now gives back.
            unsafe { s.release_element(&slots) };
            return 0;
        }
        s.struct_inner
            .insert(key.into_boxed_slice(), slots.into_boxed_slice());
        1
    })
}

/// Membership test for an enum element.
///
/// # Safety
/// `node` is an enum node and `desc` its variant-layout descriptor.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_contains_ekey(
    s: *const GosSet,
    node: *mut u8,
    desc: *const i64,
) -> i64 {
    ffi_entry!({
        // SAFETY: `node` is an enum node word and `desc` its descriptor (this shim's contract).
        let Some(key) = (unsafe { enum_element_key(s, node, desc) }) else {
            return 0;
        };
        if s.is_null() {
            return 0;
        }
        // SAFETY: `s` is a handle from compiled code, checked non-null above and live for the whole call.
        i64::from(unsafe { &*s }.struct_inner.contains_key(key.as_slice()))
    })
}

/// Removes an enum element, answering 1 when it was present.
///
/// # Safety
/// `node` is an enum node and `desc` its variant-layout descriptor.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_remove_ekey(
    s: *mut GosSet,
    node: *mut u8,
    desc: *const i64,
) -> i64 {
    ffi_entry!({
        // SAFETY: `node` is an enum node word and `desc` its descriptor (this shim's contract).
        let Some(key) = (unsafe { enum_element_key(s, node, desc) }) else {
            return 0;
        };
        if s.is_null() {
            return 0;
        }
        // SAFETY: `s` is a handle from compiled code, checked non-null above and live for the whole call.
        let s = unsafe { &mut *s };
        match s.struct_inner.remove(key.as_slice()) {
            Some(slots) => {
                // SAFETY: `slots` left the set with the share the set held, which goes back here.
                unsafe { s.release_element(&slots) };
                1
            }
            None => 0,
        }
    })
}

/// The set's enum elements as a `Vec` of nodes, in the set's own order.
///
/// # Safety
/// `s` is a live `GosSet` or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_to_vec_ekey(
    s: *const GosSet,
) -> *mut crate::c_abi::vec::GosVec {
    ffi_entry!({
        let out = {
            crate::c_abi::vec::gos_rt_vec_new_typed(8, crate::c_abi::vec::vec_elem_kind::RC_ENUM)
        };
        if s.is_null() {
            return out;
        }
        // SAFETY: `s` is a handle from compiled code, checked non-null above and live for the whole call.
        let s = unsafe { &*s };
        let mut entries: Vec<_> = s.struct_inner.iter().collect();
        // A tree walks in the set's own order, the element type's `cmp`
        // included, where a node-word key's bytes order nothing.
        if s.ordered && !s.struct_inner.is_ordered() {
            entries.sort_unstable_by_key(|(key, _)| *key);
        }
        for (_, slots) in entries {
            // The vec holds its own share of each node, given back at its free.
            // SAFETY: `slots` is a stored element, whose node the set keeps live.
            unsafe { s.retain_element(slots) };
            // SAFETY: `out` is the fresh vec made above, or null, which `gos_rt_vec_push`
            // accepts, and `slots` holds one element of its width.
            unsafe { crate::c_abi::vec::gos_rt_vec_push(out, slots.as_ptr()) };
        }
        out
    })
}

/// Renders a set of enum elements: each stored slot addresses the node its
/// descriptor reads.
///
/// # Safety
/// `s` is a live `GosSet` and `tags` addresses a descriptor for its elements.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_set_format_ekey(
    s: *const GosSet,
    _ordered: i32,
    tags: *const u8,
) -> *mut c_char {
    ffi_entry_passthrough!({
        let mut out = String::new();
        // SAFETY: `s` is null or live and `tags`, when non-null, addresses the descriptor of its
        // elements (this shim's contract).
        unsafe {
            let tags = (!tags.is_null()).then(|| crate::c_abi::desc_format::DescStream::new(tags));
            let s = if tags.is_some() { s } else { std::ptr::null() };
            let tags =
                tags.unwrap_or(crate::c_abi::desc_format::DescStream::bare(std::ptr::null()));
            render_set_elements(&mut out, s, tags, 0, gossamer_abi::set_storage::NODE);
        }
        crate::c_abi::string::alloc_cstring(out.as_bytes())
    })
}

/// A new `BTreeSet` of the elements of `s` ranked `lo..hi` (clamped; a
/// negative `lo` counts back from the end), moved out of `s` when `take` is
/// non-zero and copied otherwise. The primitive a `BTreeSet`'s `first`,
/// `last`, `pop_first`, and `pop_last` desugar to.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_window(
    s: *mut GosSet,
    lo: i64,
    hi: i64,
    take: i64,
) -> *mut GosSet {
    ffi_entry!({
        if s.is_null() {
            return gos_rt_btree_set_new();
        }
        // SAFETY: `s` is a handle from compiled code, checked non-null above and live for the whole call.
        let set = unsafe { &mut *s };
        let len = (set.inner.len() + set.i64_inner.len() + set.struct_inner.len()) as i64;
        let lo = if lo < 0 { lo.saturating_add(len) } else { lo };
        let lo = lo.clamp(0, len) as usize;
        let hi = (hi.clamp(0, len) as usize).max(lo);
        set_handle(set_window(set, lo, hi, take != 0))
    })
}

/// The elements of `set` ranked `lo..hi` as a set of the same kind; a copied
/// element takes its own share of each counted word it holds.
fn set_window(set: &mut GosSet, lo: usize, hi: usize, take: bool) -> GosSet {
    let out = SetBody {
        inner: set.inner.window(lo, hi, take, |_, ()| ()),
        i64_inner: set.i64_inner.window(lo, hi, take, |_, ()| ()),
        struct_inner: set
            .struct_inner
            .window(lo, hi, take, |_, slots| slots.clone()),
        node_elements: set.node_elements,
        skey_desc: set.skey_desc.clone(),
        ordered: set.ordered,
        user_cmp: set.user_cmp,
        word_order: set.word_order,
    };
    if !take {
        out.retain_all_elements();
    }
    GosSet::from(out)
}

/// A range's `mode` word: a lower bound is present, an upper bound is
/// present, and the upper bound is inclusive.
const RANGE_HAS_LO: i64 = 1;
const RANGE_HAS_HI: i64 = 2;
const RANGE_HI_INCLUSIVE: i64 = 4;

/// A new `BTreeSet` of the elements of `s` between two bounds, each ranked
/// by `rank(set, is_lower_bound, inclusive)`.
///
/// # Safety
/// `s` is null or a live `GosSet` nothing else accesses during the call.
unsafe fn set_range(
    s: *mut GosSet,
    mode: i64,
    rank: impl Fn(&GosSet, bool, bool) -> usize,
) -> *mut GosSet {
    if s.is_null() {
        return gos_rt_btree_set_new();
    }
    // SAFETY: `s` is non-null (checked above), and this `unsafe fn`'s caller passes a live `Set`
    // not otherwise accessed during the call.
    let set = unsafe { &mut *s };
    let lo = if mode & RANGE_HAS_LO != 0 {
        rank(set, true, false)
    } else {
        0
    };
    let hi = if mode & RANGE_HAS_HI != 0 {
        rank(set, false, mode & RANGE_HI_INCLUSIVE != 0)
    } else {
        usize::MAX
    };
    set_handle(set_window(set, lo, hi.max(lo), false))
}

/// `s.range(lo..hi)` on a `BTreeSet` of integers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_range_i64(
    s: *mut GosSet,
    lo: i64,
    hi: i64,
    mode: i64,
) -> *mut GosSet {
    ffi_entry!({
        // SAFETY: `s` is this shim's argument, null or live for the call and written by nothing
        // else (C-ABI contract), which `set_range` accepts.
        unsafe {
            set_range(s, mode, |set, low, incl| {
                set.i64_inner.rank(if low { &lo } else { &hi }, incl)
            })
        }
    })
}

/// `s.range(lo..hi)` on a `BTreeSet` of strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_range_str(
    s: *mut GosSet,
    lo: *const c_char,
    hi: *const c_char,
    mode: i64,
) -> *mut GosSet {
    ffi_entry!({
        let text = |p: *const c_char| -> &str {
            if p.is_null() {
                return "";
            }
            // Gossamer strings are always valid UTF-8 at the source level.
            // SAFETY: `p` is non-null (checked above), a live string body for the call (C-ABI
            // contract), whose bytes are valid UTF-8.
            unsafe { std::str::from_utf8_unchecked(crate::c_abi::gos_str_arg_bytes(p)) }
        };
        let (lo, hi) = (text(lo), text(hi));
        // SAFETY: `s` is this shim's argument, null or live for the call and written by nothing
        // else (C-ABI contract), which `set_range` accepts.
        unsafe {
            set_range(s, mode, |set, low, incl| {
                set.inner.rank(if low { lo } else { hi }, incl)
            })
        }
    })
}

/// `s.range(lo..hi)` on a `BTreeSet` of structs or tuples encoded under `desc`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_range_skey(
    s: *mut GosSet,
    lo: *const u8,
    desc: *const c_char,
    hi: *const u8,
    mode: i64,
) -> *mut GosSet {
    ffi_entry!({
        // SAFETY: `lo`, `desc` are this shim's arguments, live for the call (C-ABI contract) or
        // null, which `aggregate_element_key` accepts.
        let lo = unsafe { aggregate_element_key(s, lo, desc) }.unwrap_or_default();
        // SAFETY: `hi`, `desc` are this shim's arguments, live for the call (C-ABI contract) or
        // null, which `aggregate_element_key` accepts.
        let hi = unsafe { aggregate_element_key(s, hi, desc) }.unwrap_or_default();
        // SAFETY: `s` is this shim's argument, null or live for the call and written by nothing
        // else (C-ABI contract), which `set_range` accepts.
        unsafe {
            set_range(s, mode, |set, low, incl| {
                set.struct_inner
                    .rank(if low { lo.as_slice() } else { hi.as_slice() }, incl)
            })
        }
    })
}

/// `s.range(lo..hi)` on a `BTreeSet` of enums.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gos_rt_set_range_ekey(
    s: *mut GosSet,
    lo: *mut u8,
    desc: *const i64,
    hi: *mut u8,
    mode: i64,
) -> *mut GosSet {
    ffi_entry!({
        // SAFETY: `lo` is an enum node word and `desc` its descriptor (this shim's contract).
        let lo = unsafe { enum_element_key(s, lo, desc) }.unwrap_or_default();
        // SAFETY: `hi` is an enum node word and `desc` its descriptor (this shim's contract).
        let hi = unsafe { enum_element_key(s, hi, desc) }.unwrap_or_default();
        // SAFETY: `s` is this shim's argument, null or live for the call and written by nothing
        // else (C-ABI contract), which `set_range` accepts.
        unsafe {
            set_range(s, mode, |set, low, incl| {
                set.struct_inner
                    .rank(if low { lo.as_slice() } else { hi.as_slice() }, incl)
            })
        }
    })
}
