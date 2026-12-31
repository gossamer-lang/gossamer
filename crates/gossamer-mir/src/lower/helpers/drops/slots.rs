//! Slot kinds and the reference-counted children of slot containers.

use super::*;

/// A sequence slot owns one share independently of the binding assigned to it.
/// Acquire the incoming share before releasing the displaced one so assigning
/// a slot to itself remains valid. This covers `*row = replacement` while
/// iterating a mutable sequence of vectors.
pub(crate) fn own_sequence_slot_stores(body: &mut Body, tcx: &TyCtxt) {
    use gossamer_types::TyKind;
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    for block in &mut body.blocks {
        let original = std::mem::take(&mut block.stmts);
        for stmt in original {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(value),
            } = &stmt.kind
                && place.projection.as_slice() == [crate::ir::Projection::Deref]
                && let TyKind::Ref { inner, .. } =
                    tcx.kind_of(body.locals[place.local.0 as usize].ty)
                && matches!(tcx.kind_of(*inner), TyKind::Vec(_) | TyKind::Slice(_))
            {
                for (name, operand) in [
                    ("gos_rt_vec_retain", value.clone()),
                    ("gos_rt_vec_free", Operand::Copy(place.clone())),
                ] {
                    let destination =
                        Local(u32::try_from(body.locals.len()).expect("local overflow"));
                    body.locals.push(LocalDecl {
                        ty: unit_ty,
                        debug_name: None,
                        mutable: false,
                        region: false,
                    });
                    block.stmts.push(Statement {
                        kind: StatementKind::Assign {
                            place: Place::local(destination),
                            rvalue: Rvalue::CallIntrinsic {
                                name,
                                args: vec![operand],
                            },
                        },
                        span: stmt.span,
                        inlined: None,
                    });
                }
            }
            block.stmts.push(stmt);
        }
    }
}

/// Counts the references an element of a fixed array holds when the element is
/// replaced (`row[i] = v`): the old element's are released before the store,
/// and the array takes its own to the new one after it.
///
/// Runs after `insert_rc_releases`, which already counts a copied `String` or
/// node, so only the release is added for those.
pub(crate) fn own_array_element_stores(body: &mut Body, tcx: &TyCtxt) {
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    let mut fresh: Vec<LocalDecl> = Vec::new();
    let first_fresh = body.locals.len();
    for block in &mut body.blocks {
        let original = std::mem::take(&mut block.stmts);
        for stmt in original {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                block.stmts.push(stmt);
                continue;
            };
            let Some(elem) = replaced_array_element(tcx, &body.locals, place) else {
                block.stmts.push(stmt);
                continue;
            };
            let whole = value_field_kind(tcx, elem);
            // `own_carrier_payloads` counts an `Option` or `Result` element.
            if matches!(whole, Some(FieldRcKind::Carrier { .. })) {
                block.stmts.push(stmt);
                continue;
            }
            let leaves = match whole {
                Some(kind) => vec![(Vec::new(), kind)],
                None => aggregate_rc_field_paths(tcx, elem),
            };
            let copies = matches!(rvalue, Rvalue::Use(Operand::Copy(_)));
            let mut count = |leaf: &[u32], kind: FieldRcKind, retain: bool| {
                let mut slot = place.clone();
                slot.projection.extend(
                    leaf.iter()
                        .map(|field| crate::ir::Projection::Field(*field)),
                );
                let (share, release) = kind.helpers();
                let dest = Local(u32::try_from(first_fresh + fresh.len()).expect("local overflow"));
                fresh.push(LocalDecl {
                    ty: unit_ty,
                    debug_name: None,
                    mutable: false,
                    region: false,
                });
                let mut call = Statement {
                    kind: StatementKind::Assign {
                        place: Place::local(dest),
                        rvalue: Rvalue::CallIntrinsic {
                            name: if retain { share } else { release },
                            args: vec![Operand::Copy(slot)],
                        },
                    },
                    span: stmt.span,
                    inlined: None,
                };
                push_carrier_kinds(&mut call, kind);
                call
            };
            let before: Vec<Statement> = leaves
                .iter()
                .map(|(leaf, kind)| count(leaf, *kind, false))
                .collect();
            let counted_already = matches!(whole, Some(FieldRcKind::Rc | FieldRcKind::Weak));
            let after: Vec<Statement> = leaves
                .iter()
                .filter(|_| copies && !counted_already)
                .map(|(leaf, kind)| count(leaf, *kind, true))
                .collect();
            block.stmts.extend(before);
            block.stmts.push(stmt);
            block.stmts.extend(after);
        }
    }
    body.locals.extend(fresh);
}

/// The type `path` reaches from a value of type `base`, seeing through a
/// reference at each step.
pub(super) fn projected_ty(tcx: &TyCtxt, base: Ty, path: &[crate::ir::Projection]) -> Option<Ty> {
    use gossamer_types::TyKind;
    let mut ty = pointee_of(tcx, base);
    for step in path {
        ty = match (step, tcx.kind_of(ty)) {
            (crate::ir::Projection::Field(field), _) => {
                holder_copies::field_ty_at(tcx, ty, &[*field])?
            }
            (
                crate::ir::Projection::Index(_),
                TyKind::Array { elem, .. } | TyKind::Vec(elem) | TyKind::Slice(elem),
            ) => *elem,
            (crate::ir::Projection::Deref, _) => ty,
            _ => return None,
        };
        ty = pointee_of(tcx, ty);
    }
    Some(ty)
}

/// The element type when `place` names a whole element of a fixed array.
pub(super) fn replaced_array_element(
    tcx: &TyCtxt,
    locals: &[LocalDecl],
    place: &Place,
) -> Option<Ty> {
    use gossamer_types::TyKind;
    let (crate::ir::Projection::Index(_), path) = place.projection.split_last()? else {
        return None;
    };
    let decl = locals
        .get(place.local.0 as usize)
        .filter(|decl| !decl.region)?;
    let ty = projected_ty(tcx, decl.ty, path)?;
    match tcx.kind_of(ty) {
        TyKind::Array { elem, .. } => Some(*elem),
        _ => None,
    }
}

// Slot-child kinds, mirroring `gossamer_runtime::c_abi::vec::vec_elem_kind`
// (kept in sync by value). `RC_NODE` covers user enum / struct heap
// pointers (tag-bit-encoded) released via `gos_rt_rc_release`.
pub(super) const SLOT_KIND_STRING: i64 = 1;
pub(super) const SLOT_KIND_VEC: i64 = 2;
pub(super) const SLOT_KIND_MAP: i64 = 3;
pub(super) const SLOT_KIND_JSON: i64 = 12;
pub(super) const SLOT_KIND_RC_NODE: i64 = 7;
pub(super) const SLOT_KIND_SET: i64 = 11;
pub(super) const SLOT_KIND_DEQUE: i64 = 13;
pub(super) const SLOT_KIND_HEAP: i64 = 14;
pub(super) const SLOT_KIND_ITER: i64 = 15;
pub(super) const SLOT_KIND_ITER_PAIR: i64 = 16;
pub(super) const SLOT_KIND_WEAK: i64 = 17;
pub(super) const SLOT_HASH_SET_DEF_LOCAL: u32 = u32::MAX - 7;
pub(super) const SLOT_BTREE_SET_DEF_LOCAL: u32 = u32::MAX - 18;
pub(super) const SLOT_VEC_DEQUE_DEF_LOCAL: u32 = u32::MAX - 19;
pub(super) const SLOT_BINARY_HEAP_DEF_LOCAL: u32 = u32::MAX - 28;
pub(super) const SLOT_MIN_HEAP_DEF_LOCAL: u32 = u32::MAX - 30;
pub(super) const SLOT_VEC_QUEUE_DEF_LOCAL: u32 = u32::MAX - 31;
pub(super) const SLOT_VEC_STACK_DEF_LOCAL: u32 = u32::MAX - 32;

/// The standard containers a value reaches through a handle a copy cannot
/// share: a `Set`, a deque (`Deque` / `Queue` / `Stack`), or a heap.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum HandleContainer {
    Set,
    Deque,
    Heap,
}

/// Whether a lazy iterator yielding `item` runs on the two-word pair state
/// `zip` and `enumerate` build: exactly two `i64` halves. Every other element
/// rides the one-word state, an element wider than a slot as its address.
pub(crate) fn lazy_iter_is_pair_state(
    tcx: &gossamer_types::TyCtxt,
    item: gossamer_types::Ty,
) -> bool {
    use gossamer_types::{IntTy, TyKind};
    matches!(
        tcx.kind_of(item),
        TyKind::Tuple(fields)
            if fields.len() == 2
                && fields
                    .iter()
                    .all(|field| matches!(tcx.kind_of(*field), TyKind::Int(IntTy::I64)))
    )
}

/// The child kind an aggregate holds a lazy iterator field under, or `None`
/// when `ty` is not an iterator.
pub(crate) fn lazy_iter_child_kind(
    tcx: &gossamer_types::TyCtxt,
    ty: gossamer_types::Ty,
) -> Option<i64> {
    let gossamer_types::TyKind::Iterator(item) = tcx.kind_of(ty) else {
        return None;
    };
    Some(if lazy_iter_is_pair_state(tcx, *item) {
        gossamer_abi::rc::RC_CHILD_ITER_PAIR
    } else {
        gossamer_abi::rc::RC_CHILD_ITER
    })
}

/// Which [`HandleContainer`] `ty` is, if any.
pub(crate) fn handle_container(
    tcx: &gossamer_types::TyCtxt,
    ty: gossamer_types::Ty,
) -> Option<HandleContainer> {
    let gossamer_types::TyKind::Adt { def, .. } = tcx.kind_of(ty) else {
        return None;
    };
    match def.local {
        SLOT_HASH_SET_DEF_LOCAL | SLOT_BTREE_SET_DEF_LOCAL => Some(HandleContainer::Set),
        SLOT_VEC_DEQUE_DEF_LOCAL | SLOT_VEC_QUEUE_DEF_LOCAL | SLOT_VEC_STACK_DEF_LOCAL => {
            Some(HandleContainer::Deque)
        }
        SLOT_BINARY_HEAP_DEF_LOCAL | SLOT_MIN_HEAP_DEF_LOCAL => Some(HandleContainer::Heap),
        _ => None,
    }
}

/// The slot-child kind an element store owns a [`HandleContainer`] under.
pub(super) fn handle_slot_kind(container: HandleContainer) -> i64 {
    match container {
        HandleContainer::Set => SLOT_KIND_SET,
        HandleContainer::Deque => SLOT_KIND_DEQUE,
        HandleContainer::Heap => SLOT_KIND_HEAP,
    }
}

/// Walks the flat slot layout of a by-value aggregate `ty`, appending one
/// `(gate, disc_word, word, kind)` entry per RC child pointer the vec must
/// own. `gate` is `-1` for an unconditional pointer field, or the
/// discriminant value gating an `Option`/`Result` payload word. Sets
/// `has_direct` when an unconditional (non-`Option`/`Result`) RC field is
/// present - the signal that the element needs the `AGGR_OWNED` path
/// rather than the copy-blob-only `AGGR_GUARDED` path. Recurses through
/// nested inline struct / tuple fields at absolute word offsets.
pub(super) fn collect_slot_rc_children(
    tcx: &gossamer_types::TyCtxt,
    ty: gossamer_types::Ty,
    base_word: i64,
    depth: u32,
    out: &mut Vec<(i64, i64, i64, i64)>,
    has_direct: &mut bool,
) {
    use gossamer_types::TyKind;
    if depth > 8 {
        return;
    }
    let field_tys: Vec<gossamer_types::Ty> = match tcx.kind_of(ty) {
        TyKind::Tuple(elems) => elems.clone(),
        // A fixed array's elements sit inline, one after another.
        TyKind::Array { elem, len } => vec![*elem; len.to_usize()],
        TyKind::Adt { def, substs } => {
            // Opaque stdlib handles / Weak / Option / Result sentinels have
            // their own teardown; never walk their declared field lists here.
            if def.local >= u32::MAX - 16 {
                return;
            }
            match tcx.adt_field_tys(*def, substs) {
                Some(f) => f.to_vec(),
                None => return,
            }
        }
        _ => return,
    };
    let packed = tcx.packed_field_words(ty);
    let mut next = base_word;
    for (index, fty) in field_tys.into_iter().enumerate() {
        let fwords = i64::from(tcx.slot_bytes(fty).max(8) / 8);
        // A packed struct places each field other than a scalar at a
        // word of its own layout.
        let word = packed
            .as_ref()
            .and_then(|words| words.get(index))
            .map_or(next, |at| base_word + at);
        next += fwords;
        // An `Option` held in one word is its `Some` payload's blob, or null.
        if tcx.is_niche_field(ty, index) {
            out.push((-1, 0, word, SLOT_KIND_RC_NODE));
            continue;
        }
        collect_field_rc(tcx, fty, word, depth, out, has_direct);
    }
}

/// Classifies one aggregate field at absolute `word`, appending its RC
/// child entry (or recursing into a nested inline aggregate).
pub(super) fn collect_field_rc(
    tcx: &gossamer_types::TyCtxt,
    fty: gossamer_types::Ty,
    word: i64,
    depth: u32,
    out: &mut Vec<(i64, i64, i64, i64)>,
    has_direct: &mut bool,
) {
    use gossamer_types::TyKind;
    match tcx.kind_of(fty) {
        // A `Weak` field holds a weak share of its target, which a copy of
        // the element takes and the element's death gives back; it is never
        // a strong owner.
        _ if tcx.is_weak_ty(fty) => {
            out.push((-1, 0, word, SLOT_KIND_WEAK));
            *has_direct = true;
        }
        TyKind::String => {
            out.push((-1, 0, word, SLOT_KIND_STRING));
            *has_direct = true;
        }
        TyKind::JsonValue => {
            out.push((-1, 0, word, SLOT_KIND_JSON));
            *has_direct = true;
        }
        TyKind::Vec(_) | TyKind::Slice(_) => {
            out.push((-1, 0, word, SLOT_KIND_VEC));
            *has_direct = true;
        }
        // A `GosMap` carries no reference count, so the element owns a table
        // of its own: the retain path clones it in and the free path drops it.
        // Without this entry the field is nobody's, and the frame that built
        // the element frees the table the element is left pointing at.
        TyKind::HashMap { .. } => {
            out.push((-1, 0, word, SLOT_KIND_MAP));
            *has_direct = true;
        }
        // A `GosSet` table is reached through a handle carrying no count of
        // its holders, exactly as a `GosMap` is, so the element store owns a
        // table per slot: the copy paths clone one in and the free path drops
        // it. `BTreeSet` shares the handle and the helpers.
        TyKind::Adt { .. } if handle_container(tcx, fty).is_some() => {
            if let Some(container) = handle_container(tcx, fty) {
                out.push((-1, 0, word, handle_slot_kind(container)));
            }
            *has_direct = true;
        }
        // `Option`/`Result`: the payload word holds a heap pointer only on
        // the side(s) whose inner type is heap-managed. Gate each side on
        // its discriminant (0 = Ok/Some, 1 = Err). Copy-blob and enum
        // payloads carry an `RcHeader`, so `gos_rt_rc_release` reclaims
        // them; a bare `String`/`Vec` payload uses its own kind.
        TyKind::Adt { def, substs } if def.local == u32::MAX || def.local == u32::MAX - 1 => {
            let payload_kind = |t: gossamer_types::Ty| -> Option<i64> {
                match tcx.kind_of(t) {
                    _ if tcx.is_weak_ty(t) => Some(SLOT_KIND_WEAK),
                    TyKind::String => Some(SLOT_KIND_STRING),
                    TyKind::Vec(_) | TyKind::Slice(_) => Some(SLOT_KIND_VEC),
                    TyKind::HashMap { .. } => Some(SLOT_KIND_MAP),
                    TyKind::JsonValue => Some(SLOT_KIND_JSON),
                    TyKind::Adt { .. } if handle_container(tcx, t).is_some() => {
                        handle_container(tcx, t).map(handle_slot_kind)
                    }
                    TyKind::Adt { .. } if tcx.is_rc_managed(t) => Some(SLOT_KIND_RC_NODE),
                    // A carrier boxes a struct, tuple, array, or nested
                    // carrier payload into a copy blob whatever its width, a
                    // one-field struct included.
                    TyKind::Tuple(_) | TyKind::Array { .. } => Some(SLOT_KIND_RC_NODE),
                    TyKind::Adt { def, .. }
                        if def.local == u32::MAX || def.local == u32::MAX - 1 =>
                    {
                        Some(SLOT_KIND_RC_NODE)
                    }
                    TyKind::Adt { def, .. }
                        if def.local < u32::MAX - 16
                            && !tcx.is_inline_enum_ty(t)
                            && tcx.struct_field_tys(*def).is_some() =>
                    {
                        Some(SLOT_KIND_RC_NODE)
                    }
                    _ if tcx.is_counted_node(t) => Some(SLOT_KIND_RC_NODE),
                    _ => None,
                }
            };
            let tys = substs.types();
            let sides = [tys.first().copied(), tys.get(1).copied()];
            for (gate, side) in (0i64..).zip(sides) {
                let Some(k) = side.and_then(payload_kind) else {
                    continue;
                };
                out.push((gate, word, word + 1, k));
                // A `String`, container, enum-node, or callable payload is no
                // copy blob, so only the owned-children store gives it back.
                if k != SLOT_KIND_RC_NODE || side.is_some_and(|t| tcx.is_counted_node(t)) {
                    *has_direct = true;
                }
            }
        }
        // A callable's one word is its counted capture environment.
        TyKind::FnTrait(_) | TyKind::Closure { .. } => {
            out.push((-1, 0, word, SLOT_KIND_RC_NODE));
            *has_direct = true;
        }
        // An iterator field holds a share of the handle.
        TyKind::Iterator(item) => {
            let kind = if lazy_iter_is_pair_state(tcx, *item) {
                SLOT_KIND_ITER_PAIR
            } else {
                SLOT_KIND_ITER
            };
            out.push((-1, 0, word, kind));
            *has_direct = true;
        }
        TyKind::Adt { .. } => {
            if tcx.is_rc_managed(fty) {
                // Heap user enum (a single tag-encoded pointer slot).
                out.push((-1, 0, word, SLOT_KIND_RC_NODE));
                *has_direct = true;
            } else {
                // Inline struct / newtype: its fields occupy these slots.
                collect_slot_rc_children(tcx, fty, word, depth + 1, out, has_direct);
            }
        }
        TyKind::Tuple(_) | TyKind::Array { .. } => {
            collect_slot_rc_children(tcx, fty, word, depth + 1, out, has_direct);
        }
        // A channel end or a join handle is a counted node the element holds
        // a share of, as a copy of the bare handle does.
        _ if tcx.is_counted_node(fty) => {
            out.push((-1, 0, word, SLOT_KIND_RC_NODE));
            *has_direct = true;
        }
        _ => {}
    }
}

/// How a container owns one element of type `elem`, as the runtime call that
/// tags its element store. `None` when the element owns nothing beyond its
/// own slots.
pub(crate) enum ElemOwnership {
    /// Copy-blob children behind conditional (`Option` / `Result`) payloads.
    Guarded(String),
    /// Unconditional RC children (a `String`, nested vec, or enum pointer).
    Owned(String),
    /// The element is itself one payload-enum RC node.
    RcElems,
    /// The element is itself one counted container handle.
    VecElems,
    /// The element is itself one `Weak` reference.
    WeakElems,
}

impl ElemOwnership {
    /// The runtime symbol that tags an element store with this ownership.
    pub(crate) fn symbol(&self) -> &'static str {
        match self {
            Self::Guarded(_) => "gos_rt_vec_set_elem_meta",
            Self::Owned(_) => "gos_rt_vec_set_slot_children",
            Self::RcElems => "gos_rt_vec_mark_rc_elems",
            Self::VecElems => "gos_rt_vec_mark_vec_elems",
            Self::WeakElems => "gos_rt_vec_mark_weak_elems",
        }
    }

    /// The metadata blob symbol the call passes, when it takes one.
    pub(crate) fn meta(&self) -> Option<&str> {
        match self {
            Self::Guarded(sym) | Self::Owned(sym) => Some(sym),
            _ => None,
        }
    }
}

/// The ownership an element store of `elem` elements needs, registering any
/// metadata blob the runtime call refers to. The single answer both the
/// `Vec` construction pass and the slot-container constructors read, so a
/// `Deque<T>` owns its elements exactly as a `Vec<T>` does.
pub(crate) fn elem_ownership(
    tcx: &mut gossamer_types::TyCtxt,
    elem: gossamer_types::Ty,
) -> Option<ElemOwnership> {
    use gossamer_types::TyKind;
    if let Some(sym) = ensure_slot_children_meta(tcx, elem) {
        return Some(ElemOwnership::Owned(sym));
    }
    if let Some(sym) = tcx.aggr_copy_meta(elem)
        && let Some(blob) = tcx.rc_meta(sym)
        && blob.len() >= 2
        && blob[1] > 0
    {
        return Some(ElemOwnership::Guarded(sym.to_string()));
    }
    if tcx.is_counted_node(elem) {
        return Some(ElemOwnership::RcElems);
    }
    if tcx.is_weak_ty(elem) {
        return Some(ElemOwnership::WeakElems);
    }
    if matches!(tcx.kind_of(elem), TyKind::Vec(_) | TyKind::Slice(_)) {
        return Some(ElemOwnership::VecElems);
    }
    None
}

/// Registers (idempotently) the `AGGR_OWNED` slot-children meta for vec
/// element type `elem` and returns its symbol, or `None` when the element
/// carries no unconditional RC child pointer (in which case the copy-blob
/// `AGGR_GUARDED` path, if any, applies instead). Blob layout:
/// `[count, (gate, disc_word, word, kind) * count]`.
/// The symbol of the slot-children layout blob of a vector of `elem`.
pub(crate) fn slot_children_symbol(elem: gossamer_types::Ty) -> String {
    format!("gos_rc_slotchildren_{}", elem.as_u32())
}

pub(super) fn ensure_slot_children_meta(
    tcx: &mut gossamer_types::TyCtxt,
    elem: gossamer_types::Ty,
) -> Option<String> {
    let children = owned_slot_children(tcx, elem)?;
    let symbol = slot_children_symbol(elem);
    let mut blob = Vec::with_capacity(1 + children.len() * 4);
    blob.push(children.len() as i64);
    for (gate, disc_word, word, kind) in &children {
        blob.push(*gate);
        blob.push(*disc_word);
        blob.push(*word);
        blob.push(*kind);
    }
    tcx.register_rc_meta(symbol.clone(), blob);
    Some(symbol)
}

/// The `(gate, disc_word, word, kind)` children a vector of `elem` owns in
/// each slot, or `None` when its elements own nothing the slot layout names:
/// a vector built for such an element releases those children itself and
/// takes their shares when an element is pushed in.
pub(crate) fn owned_slot_children(
    tcx: &gossamer_types::TyCtxt,
    elem: gossamer_types::Ty,
) -> Option<Vec<(i64, i64, i64, i64)>> {
    let mut children = Vec::new();
    let mut has_direct = false;
    // A bare `Set` element IS the slot: its one word holds the table handle,
    // which carries no count of its holders, so the store owns a table per
    // element - minted when an element is copied in, dropped with it. The
    // walk below descends into an aggregate's fields, so an element that is
    // itself such a handle is named here.
    if let Some(container) = handle_container(tcx, elem) {
        children.push((
            gossamer_abi::rc::SLOT_GATE_WHOLE_ELEMENT,
            0,
            0,
            handle_slot_kind(container),
        ));
        has_direct = true;
    } else if let gossamer_types::TyKind::Adt { def, .. } = tcx.kind_of(elem)
        && (def.local == u32::MAX || def.local == u32::MAX - 1)
    {
        // A bare `Option` / `Result` element is one carrier: its payload word
        // is the element's child on the arm that holds one. No guarded
        // copy-blob layout describes a bare carrier, so this one owns a blob
        // payload as well.
        collect_field_rc(tcx, elem, 0, 0, &mut children, &mut has_direct);
        has_direct |= !children.is_empty();
    } else {
        collect_slot_rc_children(tcx, elem, 0, 0, &mut children, &mut has_direct);
    }
    if !has_direct || children.is_empty() {
        return None;
    }
    Some(children)
}

/// The runtime marker naming how a map holding `value` values owns them, or
/// `None` for values it stores as plain words. The one answer the
/// construction pass and every backend's map literal read.
#[must_use]
pub fn map_value_owner_marker(
    tcx: &gossamer_types::TyCtxt,
    value: gossamer_types::Ty,
) -> Option<&'static str> {
    use gossamer_types::TyKind;
    let mut value = value;
    while let TyKind::Ref { inner, .. } = tcx.kind_of(value) {
        value = *inner;
    }
    if tcx.is_weak_ty(value) {
        return Some("gos_rt_map_set_weak_values");
    }
    match tcx.kind_of(value) {
        TyKind::Vec(_) | TyKind::Slice(_) => return Some("gos_rt_map_set_vec_values"),
        // A string value kept as a word (under a struct or enum key) is owned
        // entry by entry; a map whose storage keeps strings itself ignores it.
        TyKind::String => return Some("gos_rt_map_set_str_values"),
        // A table carries no reference count, so each entry owns a copy.
        TyKind::HashMap { .. } => return Some("gos_rt_map_set_map_values"),
        TyKind::JsonValue => return Some("gos_rt_map_set_json_values"),
        _ => {}
    }
    if let Some(container) = handle_container(tcx, value) {
        return Some(match container {
            HandleContainer::Set => "gos_rt_map_set_set_values",
            HandleContainer::Deque => "gos_rt_map_set_deque_values",
            HandleContainer::Heap => "gos_rt_map_set_heap_values",
        });
    }
    // Only inline aggregates/carriers take the backend's copy-blob path.
    // A native container may also have copy metadata registered by an enum
    // payload or generated helper, but its stored word is still its handle.
    // Its ownership class must therefore take precedence over that metadata.
    let structural = format!("gos_rc_meta_boxaggr_{}", value.as_u32());
    if tcx.aggr_copy_meta(value).is_some()
        || tcx.rc_meta(&structural).is_some()
        || tcx.is_counted_node(value)
    {
        return Some("gos_rt_map_set_blob_values");
    }
    None
}

/// Tags vecs whose element type carries a guarded copy-blob meta, right
/// after their construction, so the runtime retains each pushed
/// element's copy-blob children and releases them when the vec dies
/// (`gos_rt_vec_set_elem_meta` -> push/free/clone/slice handling).
/// Type-driven on the construction destination, so it covers literals,
/// `Vec::new`, `with_capacity`, and array->Vec coercions uniformly.
///
/// Elements that carry an unconditional (non-`Option`/`Result`) RC field -
/// a `String`, nested vec, or user enum/struct heap pointer - instead
/// take the `AGGR_OWNED` path (`gos_rt_vec_set_slot_children`): the vec
/// owns those children, retaining them on push and deep-freeing them on
/// free, so a by-value element pushed in and then dropped at its source
/// scope (or returned inside the vec) is reclaimed exactly once.
pub(crate) fn insert_vec_elem_metas(
    body: &mut Body,
    tcx: &mut gossamer_types::TyCtxt,
    comparators: &std::collections::HashSet<String>,
) {
    use gossamer_types::TyKind;
    let n_locals = body.locals.len();
    let is_vec_ctor = |name: &str| -> bool {
        matches!(
            name,
            "Vec::new"
                | "gos_rt_vec_new"
                | "gos_rt_vec_new_typed"
                | "gos_rt_vec_with_capacity"
                | "gos_rt_vec_with_capacity_typed"
                | "gos_rt_vec_repeat_primitive"
                | "gos_rt_vec_from_arr"
                | "gos_rt_vec_borrow_arr"
                | "gos_rt_vec_borrow_arr_into"
                | "gos_rt_nested_arr_to_vec"
                | "gos_rt_map_values_carrier"
                | "gos_rt_map_values_carrier_u64"
        )
    };
    let elem_ty_of = |l: Local, tcx: &gossamer_types::TyCtxt| -> Option<gossamer_types::Ty> {
        let i = l.0 as usize;
        if i >= n_locals {
            return None;
        }
        match tcx.kind_of(body.locals[i].ty) {
            TyKind::Vec(e) | TyKind::Slice(e) => Some(*e),
            _ => None,
        }
    };

    // Register the AGGR_OWNED slot-children meta for every vec-ctor whose
    // element carries an unconditional RC field. Done first, while `tcx`
    // can be borrowed mutably, before the immutable detection closures.
    let mut owned_meta: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
    {
        let mut ctor_dests: Vec<Local> = Vec::new();
        for block in &body.blocks {
            for stmt in &block.stmts {
                if let StatementKind::Assign {
                    place,
                    rvalue: Rvalue::CallIntrinsic { name, .. },
                } = &stmt.kind
                    && place.projection.is_empty()
                    && is_vec_ctor(name)
                {
                    ctor_dests.push(place.local);
                }
            }
            if let Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                destination,
                ..
            } = &block.terminator
                && destination.projection.is_empty()
                && is_vec_ctor(name)
            {
                ctor_dests.push(destination.local);
            }
        }
        for l in ctor_dests {
            if owned_meta.contains_key(&l.0) {
                continue;
            }
            if let Some(elem) = elem_ty_of(l, tcx)
                && let Some(sym) = ensure_slot_children_meta(tcx, elem)
            {
                owned_meta.insert(l.0, sym);
            }
        }
    }

    // The teardown call to schedule for one vec/map construction.
    enum VecMeta {
        Guarded(String),
        Owned(String),
        /// The vec's elements were copied from storage that keeps its own
        /// shares, so after its layout tag the vec takes shares of its own.
        ShareElements,
        RcElems,
        VecElems,
        WeakElems,
        StrElems,
        MapElems,
        JsonElems,
        /// The marker naming how the map owns its values.
        MapValues(&'static str),
        MapFloatKeys,
        MapOrdered {
            unsigned: bool,
        },
        /// The key type, or a type inside it, has a hand-written `cmp`, which the
        /// tree calls: the comparator's symbol or the key's description, and
        /// which of the two it is ([`gossamer_abi::cmp_form`]).
        MapOrderedBy {
            order: String,
            form: i64,
            unsigned: bool,
        },
    }

    // Guarded copy-blob meta of a vec element - but only when the element
    // did NOT take the owned path (the owned layout already covers every
    // RC child, including `Option`/`Result` payloads).
    let elem_meta_of = |l: Local| -> Option<String> {
        if owned_meta.contains_key(&l.0) {
            return None;
        }
        let elem = elem_ty_of(l, tcx)?;
        let sym = tcx.aggr_copy_meta(elem)?;
        let blob = tcx.rc_meta(sym)?;
        if blob.len() >= 2 && blob[1] > 0 {
            Some(sym.to_string())
        } else {
            None
        }
    };
    let map_value_owner = |l: Local| -> Option<VecMeta> {
        let i = l.0 as usize;
        if i >= n_locals {
            return None;
        }
        let TyKind::HashMap { value, .. } = tcx.kind_of(body.locals[i].ty) else {
            return None;
        };
        map_value_owner_marker(tcx, *value).map(VecMeta::MapValues)
    };

    // A float-keyed map sorts its keys by value in every ordered traversal.
    let map_float_keys = |l: Local| -> Option<VecMeta> {
        let ty = body.locals.get(l.0 as usize)?.ty;
        let TyKind::HashMap { key, .. } = tcx.kind_of(ty) else {
            return None;
        };
        matches!(tcx.kind_of(*key), TyKind::Float(_)).then_some(VecMeta::MapFloatKeys)
    };

    // The comparator a key type writes for itself, and whether it takes its
    // keys by address: an aggregate crosses by the address of its slots, a
    // node or a scalar by its word.
    let user_comparator = |key: gossamer_types::Ty| -> Option<(String, bool)> {
        let mut key = key;
        while let TyKind::Ref { inner, .. } = tcx.kind_of(key) {
            key = *inner;
        }
        let name = match tcx.kind_of(key) {
            // A generic type's function is an instance, which the key's
            // description reaches.
            TyKind::Adt { substs, .. } if !substs.is_empty() => return None,
            TyKind::Adt { def, .. } | TyKind::Nominal { def, .. } => tcx.def_name(*def)?,
            _ => return None,
        };
        let symbol = format!(
            "{}{}",
            gossamer_ast::USER_COMPARATOR_PREFIX,
            name.replace("::", "__")
        );
        // A user enum's derived order is its `cmp`: the bytes a key encodes
        // to do not order its fields as the variant declares them.
        let structural = format!(
            "{}{}",
            gossamer_ast::STRUCTURAL_COMPARATOR_PREFIX,
            name.replace("::", "__")
        );
        let is_enum = matches!(tcx.kind_of(key), TyKind::Adt { def, .. }
            if tcx.enum_variant_tys(*def).is_some_and(|vs| vs.iter().any(|v| !v.is_empty())));
        let symbol = if comparators.contains(&symbol) {
            symbol
        } else if is_enum && comparators.contains(&structural) {
            structural
        } else {
            return None;
        };
        let by_address = tcx.elem_is_addressed_aggregate(key) || tcx.is_flat_enum_ty(key);
        Some((symbol, by_address))
    };

    // A `BTreeMap` keeps its entries in the ordered tree, in the language's
    // order for the key or in the one the key type writes for itself.
    let map_ordered = |l: Local| -> Option<VecMeta> {
        let ty = body.locals.get(l.0 as usize)?.ty;
        let TyKind::HashMap {
            key, ordered: true, ..
        } = tcx.kind_of(ty)
        else {
            return None;
        };
        let key = *key;
        let unsigned = matches!(
            tcx.kind_of(key),
            TyKind::Int(gossamer_types::IntTy::U64 | gossamer_types::IntTy::Usize)
        );
        match user_comparator(key) {
            Some((comparator, by_address)) => Some(VecMeta::MapOrderedBy {
                order: comparator,
                form: cmp_form(by_address),
                unsigned,
            }),
            None if let Some(description) = tcx.key_order(key) => Some(VecMeta::MapOrderedBy {
                order: description.to_string(),
                form: gossamer_abi::cmp_form::DESCRIBED,
                unsigned,
            }),
            None => Some(VecMeta::MapOrdered { unsigned }),
        }
    };

    let vec_meta_of = |l: Local| -> Option<VecMeta> {
        if let Some(sym) = owned_meta.get(&l.0) {
            return Some(VecMeta::Owned(sym.clone()));
        }
        if let Some(meta) = elem_meta_of(l).map(VecMeta::Guarded) {
            return Some(meta);
        }
        // A payload-enum or callable element is a single RC node pointer the
        // vec owns outright: push moves the frame's share in
        // (`gos_rt_vec_push` is a consuming call for RC-managed locals), so
        // the vec's free releases each element. String elements keep their
        // dedicated `STRING` kind; `Weak` elements take the weak kind below.
        if elem_ty_of(l, tcx).is_some_and(|e| tcx.is_counted_node(e)) {
            return Some(VecMeta::RcElems);
        }
        // A nested-vec element is a refcounted container the outer vec
        // owns one share of (the push minted it); free must release each
        // element or the inner vecs leak.
        if elem_ty_of(l, tcx)
            .is_some_and(|e| matches!(tcx.kind_of(e), TyKind::Vec(_) | TyKind::Slice(_)))
        {
            return Some(VecMeta::VecElems);
        }
        // A `Weak` element holds a weak share the vec gives back at its death.
        if elem_ty_of(l, tcx).is_some_and(|e| tcx.is_weak_ty(e)) {
            return Some(VecMeta::WeakElems);
        }
        None
    };

    // A vec built from an array, or from a map's values, holds raw copies of elements the array or
    // map still owns. A borrowed view of an array adds no references: its tag tells a copy made
    // from it to add them. Each list below is inserted in reverse, so the share call is queued
    // ahead of the tag it has to follow.
    let copies_elements = |name: &str, meta: &VecMeta| {
        matches!(
            name,
            "gos_rt_vec_from_arr" | "gos_rt_map_values_carrier" | "gos_rt_map_values_carrier_u64"
        ) && matches!(
            meta,
            VecMeta::Owned(_)
                | VecMeta::Guarded(_)
                | VecMeta::RcElems
                | VecMeta::VecElems
                | VecMeta::WeakElems
                | VecMeta::StrElems
                | VecMeta::MapElems
                | VecMeta::JsonElems
        )
    };
    // Every other constructor is given its text and table elements by calls that
    // tag the vec themselves.
    let array_copy_meta = |name: &str, l: Local| -> Option<VecMeta> {
        if !matches!(
            name,
            "gos_rt_vec_from_arr" | "gos_rt_vec_borrow_arr" | "gos_rt_vec_borrow_arr_into"
        ) {
            return None;
        }
        match tcx.kind_of(elem_ty_of(l, tcx)?) {
            TyKind::String => Some(VecMeta::StrElems),
            TyKind::HashMap { .. } => Some(VecMeta::MapElems),
            TyKind::JsonValue => Some(VecMeta::JsonElems),
            _ => None,
        }
    };
    // (block, stmt-gap, dest local, meta) for statement ctors; block-head
    // inserts at the call target for terminator ctors.
    let mut stmt_inserts: Vec<(usize, usize, Local, VecMeta)> = Vec::new();
    let mut head_inserts: Vec<(usize, Local, VecMeta)> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::CallIntrinsic { name, .. },
            } = &stmt.kind
                && place.projection.is_empty()
            {
                if is_vec_ctor(name)
                    && let Some(meta) =
                        vec_meta_of(place.local).or_else(|| array_copy_meta(name, place.local))
                {
                    if copies_elements(name, &meta) {
                        stmt_inserts.push((bi, si + 1, place.local, VecMeta::ShareElements));
                    }
                    stmt_inserts.push((bi, si + 1, place.local, meta));
                }
                if super::tables::constructs_map(name)
                    && let Some(meta) = map_value_owner(place.local)
                {
                    stmt_inserts.push((bi, si + 1, place.local, meta));
                }
                if super::tables::constructs_map(name)
                    && let Some(meta) = map_float_keys(place.local)
                {
                    stmt_inserts.push((bi, si + 1, place.local, meta));
                }
                if super::tables::constructs_map(name)
                    && let Some(meta) = map_ordered(place.local)
                {
                    stmt_inserts.push((bi, si + 1, place.local, meta));
                }
            }
        }
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            destination,
            target: Some(t),
            ..
        } = &block.terminator
            && destination.projection.is_empty()
        {
            if is_vec_ctor(name)
                && let Some(meta) = vec_meta_of(destination.local)
                    .or_else(|| array_copy_meta(name, destination.local))
            {
                if copies_elements(name, &meta) {
                    head_inserts.push((t.0 as usize, destination.local, VecMeta::ShareElements));
                }
                head_inserts.push((t.0 as usize, destination.local, meta));
            }
            if super::tables::constructs_map(name)
                && let Some(meta) = map_value_owner(destination.local)
            {
                head_inserts.push((t.0 as usize, destination.local, meta));
            }
            if super::tables::constructs_map(name)
                && let Some(meta) = map_float_keys(destination.local)
            {
                head_inserts.push((t.0 as usize, destination.local, meta));
            }
            if super::tables::constructs_map(name)
                && let Some(meta) = map_ordered(destination.local)
            {
                head_inserts.push((t.0 as usize, destination.local, meta));
            }
        }
    }
    if stmt_inserts.is_empty() && head_inserts.is_empty() {
        return;
    }

    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    let mut next_unit = body.locals.len();
    // The marker statement, and the one that has to run before it: a marker
    // naming the key type's own comparator reads its address first.
    // The locals a comparator's address lands in, which hold a word rather
    // than the unit every other marker destination does.
    let mut word_locals: Vec<u32> = Vec::new();
    let mk = |l: Local,
              meta: &VecMeta,
              span: gossamer_lex::Span,
              next_unit: &mut usize,
              word_locals: &mut Vec<u32>|
     -> (Option<Statement>, Statement) {
        let mut prelude = None;
        let dest = Local(u32::try_from(*next_unit).expect("local overflow"));
        *next_unit += 1;
        let rvalue = match meta {
            VecMeta::MapValues(marker) => Rvalue::CallIntrinsic {
                name: marker,
                args: vec![Operand::Copy(Place::local(l))],
            },
            VecMeta::MapFloatKeys => Rvalue::CallIntrinsic {
                name: "gos_rt_map_set_float_keys",
                args: vec![Operand::Copy(Place::local(l))],
            },
            VecMeta::MapOrderedBy {
                order,
                form,
                unsigned,
            } => {
                let order = Operand::Const(ConstValue::Str(order.clone()));
                let order = if *form == gossamer_abi::cmp_form::DESCRIBED {
                    order
                } else {
                    let address = Local(u32::try_from(*next_unit).expect("local overflow"));
                    *next_unit += 1;
                    word_locals.push(address.0);
                    prelude = Some(Statement {
                        kind: StatementKind::Assign {
                            place: Place::local(address),
                            rvalue: Rvalue::CallIntrinsic {
                                name: "gos_fn_addr",
                                args: vec![order],
                            },
                        },
                        span,
                        inlined: None,
                    });
                    Operand::Copy(Place::local(address))
                };
                Rvalue::CallIntrinsic {
                    name: "gos_rt_map_set_ordered_by",
                    args: vec![
                        Operand::Copy(Place::local(l)),
                        order,
                        Operand::Const(ConstValue::Int(i128::from(*form))),
                        Operand::Const(ConstValue::Int(i128::from(*unsigned))),
                    ],
                }
            }
            VecMeta::MapOrdered { unsigned } => Rvalue::CallIntrinsic {
                name: "gos_rt_map_set_ordered",
                args: vec![
                    Operand::Copy(Place::local(l)),
                    Operand::Const(ConstValue::Int(i128::from(*unsigned))),
                ],
            },
            VecMeta::Guarded(sym) => Rvalue::CallIntrinsic {
                name: "gos_rt_vec_set_elem_meta",
                args: vec![
                    Operand::Copy(Place::local(l)),
                    Operand::Const(ConstValue::Str(sym.clone())),
                ],
            },
            VecMeta::Owned(sym) => Rvalue::CallIntrinsic {
                name: "gos_rt_vec_set_slot_children",
                args: vec![
                    Operand::Copy(Place::local(l)),
                    Operand::Const(ConstValue::Str(sym.clone())),
                ],
            },
            VecMeta::ShareElements => Rvalue::CallIntrinsic {
                name: "gos_rt_vec_share_elements",
                args: vec![Operand::Copy(Place::local(l))],
            },
            VecMeta::RcElems => Rvalue::CallIntrinsic {
                name: "gos_rt_vec_mark_rc_elems",
                args: vec![Operand::Copy(Place::local(l))],
            },
            VecMeta::VecElems => Rvalue::CallIntrinsic {
                name: "gos_rt_vec_mark_vec_elems",
                args: vec![Operand::Copy(Place::local(l))],
            },
            VecMeta::WeakElems => Rvalue::CallIntrinsic {
                name: "gos_rt_vec_mark_weak_elems",
                args: vec![Operand::Copy(Place::local(l))],
            },
            VecMeta::StrElems => Rvalue::CallIntrinsic {
                name: "gos_rt_vec_mark_str_elems",
                args: vec![Operand::Copy(Place::local(l))],
            },
            VecMeta::MapElems => Rvalue::CallIntrinsic {
                name: "gos_rt_vec_mark_map_elems",
                args: vec![Operand::Copy(Place::local(l))],
            },
            VecMeta::JsonElems => Rvalue::CallIntrinsic {
                name: "gos_rt_vec_mark_json_elems",
                args: vec![Operand::Copy(Place::local(l))],
            },
        };
        (
            prelude,
            Statement {
                kind: StatementKind::Assign {
                    place: Place::local(dest),
                    rvalue,
                },
                span,
                inlined: None,
            },
        )
    };

    for (bi, l, meta) in &head_inserts {
        let span = body.blocks[*bi].span;
        let (prelude, stmt) = mk(*l, meta, span, &mut next_unit, &mut word_locals);
        let mut added = 1;
        body.blocks[*bi].stmts.insert(0, stmt);
        if let Some(prelude) = prelude {
            body.blocks[*bi].stmts.insert(0, prelude);
            added += 1;
        }
        // Shift any statement-gap inserts in the same block.
        for ins in &mut stmt_inserts {
            if ins.0 == *bi {
                ins.1 += added;
            }
        }
    }
    // Insert in descending gap order so earlier indices stay valid.
    let mut by_block: Vec<(usize, usize, Local, VecMeta)> = stmt_inserts;
    by_block.sort_by_key(|ins| std::cmp::Reverse((ins.0, ins.1)));
    for (bi, gap, l, meta) in by_block {
        let span = body.blocks[bi].span;
        let (prelude, stmt) = mk(l, &meta, span, &mut next_unit, &mut word_locals);
        body.blocks[bi].stmts.insert(gap, stmt);
        if let Some(prelude) = prelude {
            body.blocks[bi].stmts.insert(gap, prelude);
        }
    }
    let i64_ty = tcx.int_ty(gossamer_types::IntTy::I64);
    for index in body.locals.len()..next_unit {
        let holds_word = word_locals.contains(&(index as u32));
        body.locals.push(LocalDecl {
            ty: if holds_word { i64_ty } else { unit_ty },
            debug_name: None,
            mutable: false,
            region: false,
        });
    }
}

/// Lowers `s.as_bytes()` to a view of the string's own bytes when the
/// resulting `Vec<u8>` is only read.
///
/// `gos_rt_str_as_bytes` copies the string, and a `let` binding of it copies
/// the copy. A string is immutable, so a vector that is only measured, indexed,
/// and freed can read the string's bytes in place instead: each copy becomes
/// `gos_rt_str_as_bytes_view`, which holds a share of the string rather than
/// its bytes. Any other use - a write, a call that might keep or change the
/// vector, a copy into another place - keeps the copies.
pub(crate) fn view_read_only_string_bytes(body: &mut Body) {
    // The calls that read a vector and keep nothing of it, by name.
    const READS: &[&str] = &[
        "gos_rt_len",
        "gos_rt_len_is_zero",
        "gos_rt_vec_len",
        "gos_rt_vec_get_i64",
        "gos_rt_vec_get_i64_unchecked",
        "gos_rt_vec_free",
    ];
    // Each `as_bytes` result, the string it came from, and the block holding
    // the call; then any clone of that result, with its block.
    let mut sources: Vec<(usize, Local, Operand)> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            destination,
            ..
        } = &block.terminator
            && name == "gos_rt_str_as_bytes"
            && destination.projection.is_empty()
            && let [text] = args.as_slice()
        {
            sources.push((bi, destination.local, text.clone()));
        }
    }
    for (source_block, bytes, text) in sources {
        let mut views = vec![(source_block, bytes)];
        // A binding's copy of the result is the one the program reads.
        for (bi, block) in body.blocks.iter().enumerate() {
            if let Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                args,
                destination,
                ..
            } = &block.terminator
                && name == "gos_rt_vec_clone"
                && destination.projection.is_empty()
                && matches!(args.as_slice(), [Operand::Copy(p)] if p.local == bytes && p.projection.is_empty())
            {
                views.push((bi, destination.local));
            }
        }
        let viewed: Vec<Local> = views.iter().map(|&(_, local)| local).collect();
        if !only_read(body, &viewed, READS, &views) {
            continue;
        }
        for (bi, _) in views {
            if let Terminator::Call { callee, args, .. } = &mut body.blocks[bi].terminator {
                *callee = Operand::Const(ConstValue::Str("gos_rt_str_as_bytes_view".to_string()));
                *args = vec![text.clone()];
            }
        }
    }
}

/// Whether `locals` are written only by the calls in `defs` and read only as
/// the first argument of a call in `reads` or of a clone `defs` lists: every
/// read the body makes of them is one of those.
fn only_read(body: &Body, locals: &[Local], reads: &[&str], defs: &[(usize, Local)]) -> bool {
    let first_arg_is = |args: &[Operand], local: Local| matches!(args.first(), Some(Operand::Copy(p)) if p.local == local && p.projection.is_empty());
    let mut allowed: std::collections::HashMap<u32, usize> = std::collections::HashMap::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        for stmt in &block.stmts {
            if let StatementKind::Assign { place, rvalue } = &stmt.kind {
                if locals.contains(&place.local) {
                    return false;
                }
                if let Rvalue::CallIntrinsic { name, args } = rvalue
                    && reads.contains(name)
                {
                    for &local in locals {
                        if first_arg_is(args, local) {
                            *allowed.entry(local.0).or_default() += 1;
                        }
                    }
                }
            }
        }
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            destination,
            ..
        } = &block.terminator
        {
            let defines = defs.iter().any(|&(b, l)| b == bi && l == destination.local);
            if locals.contains(&destination.local) && !defines {
                return false;
            }
            let clone_listed = name == "gos_rt_vec_clone" && defines;
            if reads.contains(&name.as_str()) || clone_listed {
                for &local in locals {
                    if first_arg_is(args, local) {
                        *allowed.entry(local.0).or_default() += 1;
                    }
                }
            }
        } else if let Terminator::Call { destination, .. } = &block.terminator
            && locals.contains(&destination.local)
        {
            return false;
        }
    }
    let reads_seen = super::read_counts::collect_local_read_counts(body);
    locals.iter().all(|local| {
        reads_seen.get(&local.0).copied().unwrap_or(0)
            == allowed.get(&local.0).copied().unwrap_or(0)
    })
}

/// Whether a call with `args` reads an element out of a typed container (an
/// index, a pop, a map or `Option` read) into `dest`. Compiled code already
/// holds such a value in its type's layout: the result's type is a direct type
/// argument of an argument's.
fn reads_typed_element(
    body: &Body,
    tcx: &gossamer_types::TyCtxt,
    args: &[Operand],
    dest: Local,
) -> bool {
    use gossamer_types::TyKind;
    let peeled = |mut ty: gossamer_types::Ty| {
        while let TyKind::Ref { inner, .. } = tcx.kind_of(ty) {
            ty = *inner;
        }
        ty
    };
    let dest_ty = peeled(body.locals[dest.0 as usize].ty);
    args.iter().any(|arg| {
        let Operand::Copy(place) = arg else {
            return false;
        };
        if !place.projection.is_empty() {
            return false;
        }
        match tcx.kind_of(peeled(body.locals[place.local.0 as usize].ty)) {
            TyKind::Vec(e) | TyKind::Slice(e) | TyKind::Array { elem: e, .. } => *e == dest_ty,
            TyKind::HashMap { key, value, .. } => *key == dest_ty || *value == dest_ty,
            TyKind::Adt { substs, .. } => substs.types().contains(&dest_ty),
            _ => false,
        }
    })
}

/// Repacks each vector of packed tuples a runtime shim answers
/// (`gos_rt_vec_pack_tuples`). A shim that builds tuples (`zip`, a map's
/// pairs) writes one word per element; the program reads the tuple type's
/// packed layout. A vector a shim answers already packed is left alone by the
/// runtime, so every runtime call answering one is covered.
pub(crate) fn pack_runtime_built_tuples(
    body: &mut Body,
    tcx: &gossamer_types::TyCtxt,
    user_fn_names: &std::collections::HashSet<String>,
) {
    use gossamer_types::TyKind;
    let packed_elem_desc = |body: &Body, l: Local| -> Option<String> {
        let mut ty = body.locals.get(l.0 as usize)?.ty;
        while let TyKind::Ref { inner, .. } = tcx.kind_of(ty) {
            ty = *inner;
        }
        let TyKind::Vec(elem) = tcx.kind_of(ty) else {
            return None;
        };
        if !matches!(tcx.kind_of(*elem), TyKind::Tuple(_)) {
            return None;
        }
        let desc = tcx.packed_scalar_desc(*elem)?;
        Some(desc.iter().map(|&b| b as char).collect())
    };
    let mut sites: Vec<(usize, Local, String)> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            destination,
            target: Some(_),
        } = &block.terminator
            && destination.projection.is_empty()
            && name.starts_with("gos_rt_")
            && !user_fn_names.contains(name.as_str())
            && !reads_typed_element(body, tcx, args, destination.local)
            && let Some(desc) = packed_elem_desc(body, destination.local)
        {
            sites.push((bi, destination.local, desc));
        }
    }
    if sites.is_empty() {
        return;
    }
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    for (bi, vec_local, desc) in sites {
        let Terminator::Call {
            target: Some(after),
            ..
        } = body.blocks[bi].terminator.clone()
        else {
            continue;
        };
        let dest = Local(u32::try_from(body.locals.len()).expect("local overflow"));
        body.locals.push(LocalDecl {
            ty: unit_ty,
            debug_name: None,
            mutable: false,
            region: false,
        });
        let id = BlockId(u32::try_from(body.blocks.len()).expect("block overflow"));
        let span = body.blocks[bi].span;
        body.blocks.push(BasicBlock {
            id,
            stmts: Vec::new(),
            terminator: Terminator::Call {
                callee: Operand::Const(ConstValue::Str("gos_rt_vec_pack_tuples".to_string())),
                args: vec![
                    Operand::Copy(Place::local(vec_local)),
                    Operand::Const(ConstValue::Str(desc)),
                ],
                destination: Place::local(dest),
                target: Some(after),
            },
            span,
            terminator_span: None,
            terminator_inlined: None,
        });
        if let Terminator::Call { target, .. } = &mut body.blocks[bi].terminator {
            *target = Some(id);
        }
    }
}

/// Reads a packed vector element by value rather than through its address.
///
/// A scalar element read lowers as the element's address
/// (`gos_rt_vec_get_ptr`) and a word load from it (`gos_load`). A vector of
/// narrow integers, `char`s, or `f32`s may hold each element in fewer bytes
/// than a word, and only the vector's header says how many, so such a read
/// becomes `gos_rt_vec_get_i64`, which reads the header's width and answers
/// the word the element carries.
pub(crate) fn read_packed_elements_by_value(body: &mut Body, tcx: &gossamer_types::TyCtxt) {
    use gossamer_types::TyKind;
    let packed_vec = |op: &Operand| -> bool {
        let Operand::Copy(place) = op else {
            return false;
        };
        if !place.projection.is_empty() {
            return false;
        }
        let Some(decl) = body.locals.get(place.local.0 as usize) else {
            return false;
        };
        let mut ty = decl.ty;
        while let TyKind::Ref { inner, .. } = tcx.kind_of(ty) {
            ty = *inner;
        }
        matches!(
            tcx.kind_of(ty),
            TyKind::Vec(e) | TyKind::Slice(e)
                if tcx.vec_packs_f32(*e) || tcx.vec_narrow_scalar(*e).is_some()
        )
    };
    // The locals a constant zero is the only value of.
    let mut zero_locals: std::collections::HashMap<u32, bool> = std::collections::HashMap::new();
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign { place, rvalue } = &stmt.kind
                && place.projection.is_empty()
            {
                let zero = matches!(rvalue, Rvalue::Use(Operand::Const(ConstValue::Int(0))));
                zero_locals
                    .entry(place.local.0)
                    .and_modify(|z| *z &= zero)
                    .or_insert(zero);
            }
        }
    }
    let is_zero = |op: &Operand| match op {
        Operand::Const(ConstValue::Int(0)) => true,
        Operand::Copy(place) => {
            place.projection.is_empty() && zero_locals.get(&place.local.0) == Some(&true)
        }
        _ => false,
    };
    // Each element address of a packed vector, by the local it lands in.
    let mut addresses: std::collections::HashMap<u32, (Operand, Operand)> =
        std::collections::HashMap::new();
    for block in &body.blocks {
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            destination,
            ..
        } = &block.terminator
            && name == "gos_rt_vec_get_ptr"
            && destination.projection.is_empty()
            && args.len() == 2
            && packed_vec(&args[0])
        {
            addresses.insert(destination.local.0, (args[0].clone(), args[1].clone()));
        }
    }
    if addresses.is_empty() {
        return;
    }
    for block in &mut body.blocks {
        if let Terminator::Call {
            callee,
            args,
            destination,
            ..
        } = &mut block.terminator
            && matches!(callee, Operand::Const(ConstValue::Str(name)) if name == "gos_load")
            && args.len() == 2
            && is_zero(&args[1])
            && let Operand::Copy(addr) = &args[0]
            && addr.projection.is_empty()
            && let Some((vec, index)) = addresses.get(&addr.local.0)
            && !tcx.is_flat_inline_aggregate(body.locals[destination.local.0 as usize].ty)
        {
            *callee = Operand::Const(ConstValue::Str("gos_rt_vec_get_i64".to_string()));
            *args = vec![vec.clone(), index.clone()];
        }
    }
}

/// Settles each vector a runtime call answers whose element type packs
/// narrower than a word (`gos_rt_vec_settle_narrow`): runtime shims carry
/// scalars as words, so one may build such a vector a word per element, and
/// compiled code indexes it at the element type's own width. The settle
/// also tags a signed element type, so the runtime reads it with its sign. A
/// vector compiled code builds is packed from its constructor and one a user
/// function answers was settled where it was built, so the settle finds
/// nothing to do for either.
pub(crate) fn insert_narrow_vec_settles(
    body: &mut Body,
    tcx: &gossamer_types::TyCtxt,
    user_fn_names: &std::collections::HashSet<String>,
) {
    use gossamer_abi::narrow_elem;
    use gossamer_types::{IntTy, TyKind};
    let packing = |l: Local| -> Option<(i64, i64)> {
        let decl = body.locals.get(l.0 as usize)?;
        let (TyKind::Vec(e) | TyKind::Slice(e)) = tcx.kind_of(decl.ty) else {
            return None;
        };
        let e = *e;
        if tcx.vec_packs_f32(e) {
            return Some((4, narrow_elem::F32));
        }
        if let Some((width, signed)) = tcx.vec_narrow_scalar(e) {
            let kind = if signed {
                narrow_elem::SIGNED
            } else {
                narrow_elem::UNSIGNED
            };
            return Some((i64::from(width), kind));
        }
        matches!(tcx.kind_of(e), TyKind::Bool | TyKind::Int(IntTy::U8))
            .then_some((1, narrow_elem::UNSIGNED))
    };
    // A borrowed array view addresses the array's own one-word slots.
    let settles = |name: &str| {
        !user_fn_names.contains(name)
            && !matches!(name, "gos_rt_vec_borrow_arr" | "gos_rt_vec_borrow_arr_into")
    };
    let reads_element =
        |args: &[Operand], dest: Local| -> bool { reads_typed_element(body, tcx, args, dest) };
    let mut stmt_settles: Vec<(usize, usize, Local, (i64, i64))> = Vec::new();
    let mut head_settles: Vec<(usize, Local, (i64, i64))> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::CallIntrinsic { name, args },
            } = &stmt.kind
                && place.projection.is_empty()
                && settles(name)
                && !reads_element(args, place.local)
                && let Some(p) = packing(place.local)
            {
                stmt_settles.push((bi, si + 1, place.local, p));
            }
        }
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            destination,
            target: Some(t),
        } = &block.terminator
            && destination.projection.is_empty()
            && settles(name)
            && !reads_element(args, destination.local)
            && let Some(p) = packing(destination.local)
        {
            head_settles.push((t.0 as usize, destination.local, p));
        }
    }
    if stmt_settles.is_empty() && head_settles.is_empty() {
        return;
    }
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    let settle =
        |body: &mut Body, l: Local, (width, kind): (i64, i64), span: gossamer_lex::Span| {
            let dest = Local(u32::try_from(body.locals.len()).expect("local overflow"));
            body.locals.push(LocalDecl {
                ty: unit_ty,
                debug_name: None,
                mutable: false,
                region: false,
            });
            Statement {
                kind: StatementKind::Assign {
                    place: Place::local(dest),
                    rvalue: Rvalue::CallIntrinsic {
                        name: "gos_rt_vec_settle_narrow",
                        args: vec![
                            Operand::Copy(Place::local(l)),
                            Operand::Const(ConstValue::Int(i128::from(width))),
                            Operand::Const(ConstValue::Int(i128::from(kind))),
                        ],
                    },
                },
                span,
                inlined: None,
            }
        };
    // Descending gaps keep the earlier indices of a block valid.
    stmt_settles.sort_by_key(|m| std::cmp::Reverse((m.0, m.1)));
    for (bi, gap, l, p) in stmt_settles {
        let span = body.blocks[bi].span;
        let stmt = settle(body, l, p, span);
        body.blocks[bi].stmts.insert(gap, stmt);
    }
    for (bi, l, p) in head_settles {
        let span = body.blocks[bi].span;
        let stmt = settle(body, l, p, span);
        body.blocks[bi].stmts.insert(0, stmt);
    }
}

/// Releases owned heap values at their last use instead of at function
/// return, so peak RSS tracks the live set rather than the frame's
/// lifetime (a function that builds a large tree, prints a summary, and
/// then loops for seconds was holding the tree the whole time).
///
/// The pass piggybacks on the ownership judgments the earlier passes
/// already encoded in the IR: a local is a candidate exactly when a
/// return block carries a release for it (`gos_rt_rc_release` /
/// `gos_rt_rc_weak_release` from `insert_rc_releases`,
/// `gos_rt_aggr_release_children` / `gos_rt_option_slot_release` from
/// `insert_aggr_copy_drops`). For each candidate it finds the blocks
/// from whose exit no further *real* mention of the local is reachable
/// (accounting intrinsics and constant stores don't count), inserts the
/// matching release right after the last mention - or at the head of
/// each successor when the last mention is the terminator - and nulls
/// the local out. The return-block releases stay in place as a null-safe
/// backstop, so a path this analysis misses leaks nothing and a path it
/// covers cannot double-release.
///
/// Locals that appear in an `Rvalue::Ref` are pinned (released at
/// return only): the borrow's pointer value could outlive the last
/// direct mention.
/// One pending early release: insert after statement `usize` for `Local`
/// (or the tuple field of it the last `Option<u32>` names), via the named
/// release intrinsic with an optional meta symbol.
pub(super) type PendingRelease = (usize, Local, &'static str, Option<String>, Option<u32>);

/// True for the RC retain intrinsics [`insert_aggr_copy_drops`] anchors to
/// the statement whose destination they cover.
pub(super) fn is_rc_retain_intrinsic(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_rc_retain"
            | "gos_rt_rc_weak_retain"
            | "gos_rt_vec_retain"
            | "gos_rt_str_retain_typed"
            | "gos_rt_aggr_retain_children"
            | "gos_rt_option_slot_retain"
            | "gos_rt_result_payload_retain"
    )
}

/// Index of the last statement in the run of RC retains that follows `si`,
/// or `si` itself when none does. Those retains take the share the
/// statement's destination keeps, so they read a payload `si` may hold the
/// only reference to.
pub(super) fn retain_anchor_end(stmts: &[Statement], si: usize) -> usize {
    let mut end = si;
    while let Some(Statement {
        kind:
            StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { name, .. },
                ..
            },
        ..
    }) = stmts.get(end + 1)
    {
        if !is_rc_retain_intrinsic(name) {
            break;
        }
        end += 1;
    }
    end
}

/// Drops the previous-value lookup from a map insert whose result nothing
/// reads.
///
/// `m.insert(k, v)` answers the value it replaced, and the answer carries a
/// share of it for whoever receives it. In statement position nobody does, so
/// that share has no one to give it back and a loop overwriting one key keeps
/// every value it replaced. The insert that answers nothing does the same
/// store without the lookup, which is both correct here and one hash probe
/// cheaper.
pub(crate) fn drop_unread_map_insert_results(body: &mut Body, tcx: &gossamer_types::TyCtxt) {
    if body.locals.is_empty() {
        return;
    }
    let reads = collect_local_read_counts(body);
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    let mut rewrites: Vec<(usize, &'static str)> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            destination,
            ..
        } = &block.terminator
        else {
            continue;
        };
        if !destination.projection.is_empty()
            || !answer_is_discarded(body, &reads, destination.local)
        {
            continue;
        }
        let plain = match name.as_str() {
            "gos_rt_map_insert_i64_i64_opt" => "gos_rt_map_insert_i64_i64",
            "gos_rt_map_insert_str_i64_opt" => "gos_rt_map_insert_str_i64",
            "gos_rt_map_insert_typed_str_i64_opt" => "gos_rt_map_insert_typed_str_i64",
            "gos_rt_map_insert_str_str_opt" => "gos_rt_map_insert_str_str",
            "gos_rt_map_insert_i64_str_opt" => "gos_rt_map_insert_i64_str",
            _ => continue,
        };
        rewrites.push((bi, plain));
    }
    for (bi, plain) in rewrites {
        // The insert that answers nothing returns unit where the one it
        // replaces returns a two-word carrier, so the destination has to be a
        // local of the new shape: keeping the carrier-typed one would have the
        // backend read a 16-byte answer out of a call that leaves none.
        let sink = Local(u32::try_from(body.locals.len()).expect("local overflow"));
        body.locals.push(LocalDecl {
            ty: unit_ty,
            debug_name: None,
            mutable: false,
            region: false,
        });
        let Terminator::Call {
            callee,
            destination,
            ..
        } = &mut body.blocks[bi].terminator
        else {
            continue;
        };
        *callee = Operand::Const(ConstValue::Str(plain.to_string()));
        *destination = Place::local(sink);
    }
}
