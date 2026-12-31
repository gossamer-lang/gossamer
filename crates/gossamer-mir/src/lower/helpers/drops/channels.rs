//! Channel sends: element ownership kinds and set definitions.

use super::*;

/// The runtime call that marks a value of type `ty` shared as it is sent to
/// another goroutine, with the layout meta symbol an in-place aggregate walk
/// reads, or `None` when the value counts nothing.
pub(crate) fn send_mark_shared_call(
    tcx: &mut gossamer_types::TyCtxt,
    ty: gossamer_types::Ty,
) -> Option<(&'static str, Option<String>)> {
    use gossamer_types::TyKind;
    let mut cur = ty;
    while let TyKind::Ref { inner, .. } = tcx.kind_of(cur) {
        cur = *inner;
    }
    match tcx.kind_of(cur).clone() {
        TyKind::Vec(_) | TyKind::Slice(_) => return Some(("gos_rt_vec_mark_shared", None)),
        TyKind::HashMap { .. } => return Some(("gos_rt_map_mark_shared", None)),
        TyKind::Adt { def, .. } if is_set_def(tcx, def) => {
            return Some(("gos_rt_set_mark_shared", None));
        }
        _ => {}
    }
    if tcx.is_rc_managed(cur) {
        return Some(("gos_rt_rc_mark_shared", None));
    }
    // A carrier is walked as the two words it is: its payload word holds
    // whatever counted value the payload is.
    if let TyKind::Adt { def, substs } = tcx.kind_of(cur).clone()
        && is_carrier_def(def)
    {
        let kinds = carrier_payload_kinds(tcx, &substs.types(), 0);
        if kinds.is_empty() {
            return None;
        }
        let entries: Vec<i64> = kinds
            .iter()
            .map(|kind| (kind << gossamer_abi::rc::RC_CHILD_KIND_SHIFT) | 1)
            .collect();
        let symbol = format!("gos_rc_meta_sendmark_{}", cur.as_u32());
        if tcx.rc_meta(&symbol).is_none() {
            let mut blob = vec![gossamer_abi::rc::RC_KIND_STRUCT, 1, 0, entries.len() as i64];
            blob.extend_from_slice(&entries);
            tcx.register_rc_meta(symbol.clone(), blob);
        }
        return Some(("gos_rt_aggr_mark_shared_children", Some(symbol)));
    }
    let inline = match tcx.kind_of(cur) {
        TyKind::Tuple(_) | TyKind::Array { .. } => true,
        TyKind::Adt { def, .. } => {
            def.local < u32::MAX - 16 && tcx.struct_field_tys(*def).is_some()
        }
        _ => false,
    };
    if !inline {
        return None;
    }
    let mut entries = Vec::new();
    send_layout_entries(tcx, cur, 0, 0, &mut entries);
    if entries.is_empty() {
        return None;
    }
    let symbol = format!("gos_rc_meta_sendmark_{}", cur.as_u32());
    if tcx.rc_meta(&symbol).is_none() {
        let mut blob = vec![gossamer_abi::rc::RC_KIND_STRUCT, 1, 0, entries.len() as i64];
        blob.extend_from_slice(&entries);
        tcx.register_rc_meta(symbol.clone(), blob);
    }
    Some(("gos_rt_aggr_mark_shared_children", Some(symbol)))
}

/// Whether `def` names the `Set` / `BTreeSet` handle.
pub(super) fn is_set_def(tcx: &gossamer_types::TyCtxt, def: gossamer_resolve::DefId) -> bool {
    tcx.def_name(def)
        .is_some_and(|name| matches!(name, "Set" | "BTreeSet"))
}

/// Whether `def` is `Option` or `Result`, whose values travel as a two-word
/// carrier: the discriminant, then the payload word.
fn is_carrier_def(def: gossamer_resolve::DefId) -> bool {
    def.local == u32::MAX || def.local == u32::MAX - 1
}

/// Whether a map read by `name` answers a `Map`, `Set`, or deque value as the
/// table the map stores, so the carrier views it and holds no share.
fn lends_table_values(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_map_get_ekey_opt"
            | "gos_rt_map_get_i64_opt"
            | "gos_rt_map_get_opt_substring_str"
            | "gos_rt_map_get_skey_opt"
            | "gos_rt_map_get_str_opt"
            | "gos_rt_map_get_typed_str_opt"
    )
}

/// The child kinds of the payload word of a carrier whose payload types are
/// `payloads`, one per arm `i` (discriminant `i`); empty when that word never
/// holds a counted value. When every arm that is not `()` holds the same kind,
/// the word is that kind on each of them and one ungated kind says so.
/// Otherwise an arm with no count holds a scalar the walk must not read as a
/// pointer (`Ok(3)` beside `Err(Bad { .. })`), so each counted arm is named by
/// a kind gated on its discriminant.
fn carrier_payload_kinds(
    tcx: &gossamer_types::TyCtxt,
    payloads: &[gossamer_types::Ty],
    depth: u32,
) -> Vec<i64> {
    use gossamer_abi::rc::{RC_CHILD_MAP, RC_CHILD_RC, RC_CHILD_SET, RC_CHILD_VEC, RC_CHILD_WEAK};
    use gossamer_types::TyKind;
    let kind_of = |t: gossamer_types::Ty| -> Option<i64> {
        match tcx.kind_of(t) {
            _ if tcx.is_weak_ty(t) => Some(RC_CHILD_WEAK),
            _ if tcx.is_counted_node(t) => Some(RC_CHILD_RC),
            TyKind::String => Some(RC_CHILD_RC),
            TyKind::Vec(_) | TyKind::Slice(_) => Some(RC_CHILD_VEC),
            TyKind::HashMap { .. } => Some(RC_CHILD_MAP),
            TyKind::Adt { def, .. } if is_set_def(tcx, *def) => Some(RC_CHILD_SET),
            TyKind::Tuple(_) | TyKind::Array { .. } | TyKind::Adt { .. } => {
                let mut inner = Vec::new();
                send_layout_entries(tcx, t, 0, depth + 1, &mut inner);
                // An aggregate payload is a counted copy, whatever its size.
                (!inner.is_empty()).then_some(RC_CHILD_RC)
            }
            _ if tcx.is_rc_managed(t) => Some(RC_CHILD_RC),
            _ => None,
        }
    };
    let arms: Vec<(i64, Option<i64>)> = payloads
        .iter()
        .enumerate()
        .filter(|(_, t)| !matches!(tcx.kind_of(**t), TyKind::Unit))
        .map(|(arm, t)| (arm as i64, kind_of(*t)))
        .collect();
    match arms.first() {
        None => Vec::new(),
        Some((_, Some(first))) if arms.iter().all(|(_, kind)| *kind == Some(*first)) => {
            vec![*first]
        }
        Some(_) => arms
            .iter()
            .filter_map(|(arm, kind)| gossamer_abi::rc::rc_child_gated_heap_kind(*arm, (*kind)?))
            .collect(),
    }
}

/// Child-word entries naming every counted word of the by-value aggregate `ty`
/// laid out from `base_word`, for the in-place sharing walk.
pub(super) fn send_layout_entries(
    tcx: &gossamer_types::TyCtxt,
    ty: gossamer_types::Ty,
    base_word: i64,
    depth: u32,
    out: &mut Vec<i64>,
) {
    use gossamer_abi::rc::{
        RC_CHILD_KIND_SHIFT, RC_CHILD_MAP, RC_CHILD_RC, RC_CHILD_SET, RC_CHILD_VEC,
    };
    use gossamer_types::TyKind;
    if depth > 16 {
        return;
    }
    let field_tys: Vec<gossamer_types::Ty> = match tcx.kind_of(ty) {
        TyKind::Tuple(elems) => elems.clone(),
        TyKind::Array { elem, len } => vec![*elem; len.to_usize()],
        TyKind::Adt { def, substs } if def.local < u32::MAX - 16 => {
            match tcx.adt_field_tys(*def, substs) {
                Some(fields) => fields.to_vec(),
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
        let entry = |kind: i64, at: i64| (kind << RC_CHILD_KIND_SHIFT) | at;
        match tcx.kind_of(fty).clone() {
            TyKind::Vec(_) | TyKind::Slice(_) => out.push(entry(RC_CHILD_VEC, word)),
            TyKind::HashMap { .. } => out.push(entry(RC_CHILD_MAP, word)),
            TyKind::Adt { def, .. } if is_set_def(tcx, def) => {
                out.push(entry(RC_CHILD_SET, word));
            }
            TyKind::Adt { .. } if handle_container(tcx, fty) == Some(HandleContainer::Deque) => {
                out.push(entry(gossamer_abi::rc::RC_CHILD_DEQUE, word));
            }
            TyKind::Adt { .. } if handle_container(tcx, fty) == Some(HandleContainer::Heap) => {
                out.push(entry(gossamer_abi::rc::RC_CHILD_HEAP, word));
            }
            TyKind::Iterator(_) => {
                if let Some(kind) = lazy_iter_child_kind(tcx, fty) {
                    out.push(entry(kind, word));
                }
            }
            // An `Option` / `Result` holds its payload in the word after the
            // discriminant; a `None` payload word is zero, which the walk
            // skips, and a scalar payload is never a counted kind.
            TyKind::Adt { def, substs } if is_carrier_def(def) => {
                // A one-word `Option` field is its payload word alone.
                let payload = word + i64::from(!tcx.is_niche_field(ty, index));
                for kind in carrier_payload_kinds(tcx, &substs.types(), depth) {
                    out.push(entry(kind, payload));
                }
            }
            _ if tcx.is_weak_ty(fty) => out.push(entry(gossamer_abi::rc::RC_CHILD_WEAK, word)),
            _ if tcx.is_rc_managed(fty) => out.push(entry(RC_CHILD_RC, word)),
            TyKind::Tuple(_) | TyKind::Array { .. } | TyKind::Adt { .. } => {
                send_layout_entries(tcx, fty, word, depth + 1, out);
            }
            _ => {}
        }
    }
}

/// Tells a channel what its element word owns, at each send.
///
/// The send mints the channel's share of the element's heap storage (see
/// `stores_aggregate_by_pointer`); a receiver gives it back, and a value nobody
/// receives is given back by the channel's teardown - which needs to know the
/// shape of the word it is holding, and learns it here, where the element's
/// static type is in hand.
pub(crate) fn record_channel_elem_kind(body: &mut Body, tcx: &mut gossamer_types::TyCtxt) {
    use gossamer_types::TyKind;

    let kind_of = |ty: gossamer_types::Ty| -> Option<i64> {
        let mut cur = ty;
        while let TyKind::Ref { inner, .. } = tcx.kind_of(cur) {
            cur = *inner;
        }
        if let Some(table) = table_payload_kind(tcx, cur) {
            return Some(match table {
                5 => 6,
                6 => 7,
                7 => 8,
                _ => 2,
            });
        }
        match tcx.kind_of(cur) {
            TyKind::String => Some(1),
            TyKind::Vec(_) | TyKind::Slice(_) => Some(2),
            TyKind::JsonValue => Some(4),
            // A struct, a tuple, or an array is sent as one counted copy, and an
            // `Option` or a `Result` as a counted box.
            TyKind::Tuple(_) | TyKind::Array { .. } => Some(3),
            TyKind::Adt { def, .. } if is_carrier_def(*def) => Some(3),
            TyKind::Adt { def, .. }
                if def.local < u32::MAX - 16 && tcx.struct_field_tys(*def).is_some() =>
            {
                Some(3)
            }
            _ if tcx.is_wide_int(cur) || tcx.is_counted_node(cur) => Some(3),
            _ => None,
        }
    };

    // One character per 8-byte slot of an aggregate element, saying what that
    // slot owns. The channel carries a heap copy of the aggregate, so this is
    // what its teardown walks to give a value nobody received back.
    fn slot_desc(tcx: &gossamer_types::TyCtxt, ty: gossamer_types::Ty, out: &mut String) -> bool {
        use gossamer_types::TyKind;
        match tcx.kind_of(ty) {
            TyKind::Ref { inner, .. } => slot_desc(tcx, *inner, out),
            TyKind::String => {
                out.push('S');
                true
            }
            TyKind::Vec(_) | TyKind::Slice(_) => {
                out.push('V');
                true
            }
            TyKind::JsonValue => {
                out.push('J');
                true
            }
            TyKind::Int(_) | TyKind::Bool | TyKind::Char | TyKind::Float(_) => {
                out.push('s');
                true
            }
            TyKind::Tuple(items) => {
                let items = items.clone();
                !items.is_empty() && items.iter().all(|item| slot_desc(tcx, *item, out))
            }
            TyKind::Array { elem, len } => {
                let elem = *elem;
                let gossamer_types::ArrayLen::Concrete(len) = *len else {
                    return false;
                };
                len > 0 && (0..len).all(|_| slot_desc(tcx, elem, out))
            }
            TyKind::Adt { def, substs } if def.local < u32::MAX - 16 => {
                let fields = tcx
                    .adt_field_tys(*def, substs)
                    .map(<[gossamer_types::Ty]>::to_vec);
                match fields {
                    Some(fields) if !fields.is_empty() => {
                        fields.iter().all(|f| slot_desc(tcx, *f, out))
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }
    let descriptor = |ty: gossamer_types::Ty| -> Option<String> {
        let mut out = String::new();
        // A descriptor earns its place only where a slot owns storage; an
        // all-scalar aggregate has nothing to give back.
        (slot_desc(tcx, ty, &mut out) && out.bytes().any(|b| b != b's')).then_some(out)
    };

    let mut sites: Vec<(usize, Local, Local, i64, Option<String>)> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            ..
        } = &block.terminator
        else {
            continue;
        };
        if !matches!(
            name.as_str(),
            "gos_rt_chan_send" | "gos_rt_chan_try_send" | "gos_rt_chan_send_select_arm"
        ) {
            continue;
        }
        let (Some(Operand::Copy(chan)), Some(Operand::Copy(val))) = (args.first(), args.get(1))
        else {
            continue;
        };
        if !chan.projection.is_empty() || (val.local.0 as usize) >= body.locals.len() {
            continue;
        }
        if !val.projection.is_empty() {
            continue;
        }
        let val_ty = body.locals[val.local.0 as usize].ty;
        let kind = kind_of(val_ty);
        // A value boxed under its structural meta is a counted copy that owns
        // its children, so releasing the box is the whole give-back.
        let boxed_with_children = tcx
            .rc_meta(&format!("gos_rc_meta_boxaggr_{}", val_ty.as_u32()))
            .is_some();
        let desc = if kind == Some(3) && !boxed_with_children {
            descriptor(val_ty)
        } else {
            None
        };
        sites.push((bi, chan.local, val.local, kind.unwrap_or(0), desc));
    }
    if sites.is_empty() {
        return;
    }
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    for (bi, chan, val, kind, desc) in sites {
        // The value reaches the receiving goroutine, so everything it counts
        // switches to atomic reference counting before it is enqueued.
        let val_ty = body.locals[val.0 as usize].ty;
        if let Some((name, meta)) = send_mark_shared_call(tcx, val_ty) {
            let sink = Local(u32::try_from(body.locals.len()).expect("local overflow"));
            body.locals.push(crate::ir::LocalDecl {
                ty: unit_ty,
                debug_name: None,
                mutable: false,
                region: false,
            });
            if let Some(block) = body.blocks.get_mut(bi) {
                let span = block.span;
                let mut args = vec![Operand::Copy(Place::local(val))];
                if let Some(meta) = meta {
                    args.push(Operand::Const(ConstValue::Str(meta)));
                }
                block.stmts.push(Statement {
                    kind: StatementKind::Assign {
                        place: Place::local(sink),
                        rvalue: Rvalue::CallIntrinsic { name, args },
                    },
                    span,
                    inlined: None,
                });
            }
        }
        if kind == 0 {
            continue;
        }
        let record = |name: &'static str, arg: Operand, body: &mut Body| {
            let sink = Local(u32::try_from(body.locals.len()).expect("local overflow"));
            body.locals.push(crate::ir::LocalDecl {
                ty: unit_ty,
                debug_name: None,
                mutable: false,
                region: false,
            });
            let Some(block) = body.blocks.get_mut(bi) else {
                return;
            };
            let span = block.span;
            block.stmts.push(Statement {
                kind: StatementKind::Assign {
                    place: Place::local(sink),
                    rvalue: Rvalue::CallIntrinsic {
                        name,
                        args: vec![Operand::Copy(Place::local(chan)), arg],
                    },
                },
                span,
                inlined: None,
            });
        };
        record(
            "gos_rt_chan_set_elem_kind",
            Operand::Const(ConstValue::Int(i128::from(kind))),
            body,
        );
        if let Some(desc) = desc {
            record(
                "gos_rt_chan_set_elem_desc",
                Operand::Const(ConstValue::Str(desc)),
                body,
            );
        }
    }
}

/// Combinators whose answer is one of their carrier arguments whole, or
/// `None`: `a.or(b)` and `a.filter(f)`. The argument not answered still holds
/// a payload someone has to give back.
fn answers_argument_or_none(name: &str) -> bool {
    matches!(name, "gos_rt_option_or" | "gos_rt_option_filter")
}

/// Marks the locals that hold only references and are read only as arguments
/// of a call through a function value.
fn references_lent_to_callbacks(body: &Body) -> Vec<bool> {
    let n_locals = body.locals.len();
    let mut defined = vec![false; n_locals];
    let mut other_use = vec![false; n_locals];
    for block in &body.blocks {
        for stmt in &block.stmts {
            match &stmt.kind {
                StatementKind::Assign { place, rvalue } => {
                    let dest = place.local.0 as usize;
                    if place.projection.is_empty() && matches!(rvalue, Rvalue::Ref { .. }) {
                        defined[dest] = true;
                    } else {
                        other_use[dest] = true;
                    }
                    for_each_rvalue_place(rvalue, &mut |p| {
                        other_use[p.local.0 as usize] = true;
                    });
                }
                other => for_each_stmt_place(other, &mut |p| {
                    other_use[p.local.0 as usize] = true;
                }),
            }
        }
        match &block.terminator {
            Terminator::Call {
                callee,
                args,
                destination,
                ..
            } => {
                other_use[destination.local.0 as usize] = true;
                let through_value = matches!(callee, Operand::Copy(_));
                if let Operand::Copy(p) = callee {
                    other_use[p.local.0 as usize] = true;
                }
                for arg in args {
                    if let Operand::Copy(p) = arg
                        && !(through_value && p.projection.is_empty())
                    {
                        other_use[p.local.0 as usize] = true;
                    }
                }
            }
            other => {
                for (local, used) in other_use.iter_mut().enumerate() {
                    *used |= crate::opt::term_mentions_local(other, Local(local as u32));
                }
            }
        }
    }
    defined
        .into_iter()
        .zip(other_use)
        .map(|(defined, other)| defined && !other)
        .collect()
}

/// Gives back the `String` / `Vec` payload of every carrier local the frame
/// owns, on every path.
///
/// A carrier minted by a call, copied from another owned carrier, or built by
/// `gos_rt_result_new` holds the payload's one share. That share leaves the
/// local through a consuming mention - an extraction (`if let`, `unwrap`,
/// `?`), a call that takes the carrier, a copy into another carrier or into the
/// return slot - and stays through a borrowing one: an arm query (`is_some`,
/// `is_ok`) or a rendering. So the local releases its payload before each
/// redefinition and at every return, and is emptied to `None` right after a
/// consuming mention; the release on a `None` arm is a no-op, which is what
/// makes the placement independent of the path taken.
///
/// A runtime call that consumes a carrier the local outlives is handed a share
/// of its own first. A local whose uses the walk cannot classify, or whose
/// other consuming mention is not its last use, is left alone, and so is every
/// carrier it exchanges values with.
pub(crate) fn own_carrier_payloads(
    body: &mut Body,
    tcx: &gossamer_types::TyCtxt,
    user_fn_names: &std::collections::HashSet<String>,
) {
    use gossamer_types::TyKind;

    // Entry points that read a carrier's discriminant, or mark its payload as
    // shared between goroutines, and store nothing.
    fn queries_arm(name: &str) -> bool {
        matches!(
            name,
            "gos_rt_aggr_mark_shared_children"
                | "gos_rt_result_is_ok"
                | "gos_rt_result_is_err"
                | "gos_rt_result_disc"
                | "gos_rt_option_is_some"
                | "gos_rt_option_is_none"
        )
    }
    // Entry points that render their arguments and keep none of them.
    fn renders_args(name: &str) -> bool {
        matches!(
            name,
            "__concat" | "__debug" | "println" | "print" | "eprintln" | "eprint"
        )
    }

    // The `gos_rt_result_payload_release` kinds of a carrier's two arms,
    // `(ok, err)`: the [`counted_payload_kind`] of each, or `5` / `6` / `7`
    // for a `Map` / `Set` / deque (see [`table_payload_kind`]), `0` for an arm
    // whose payload the helper does not own. `None` when neither arm is one.
    let payload_kind = |ty: gossamer_types::Ty| -> Option<(i64, i64)> {
        let arm = |payload: Option<&gossamer_types::Ty>| {
            payload.map_or(0, |t| held_payload_kind(tcx, *t).map_or(0, i64::from))
        };
        match tcx.kind_of(ty) {
            TyKind::Adt { def, substs } if def.local == u32::MAX || def.local == u32::MAX - 1 => {
                let tys = substs.types();
                // An arm holding a counted aggregate blob makes the carrier an
                // option holder, whose walk owns the blob and releases it
                // after every field copied out of it has taken its share.
                if tys.iter().take(2).any(|p| has_counted_blob_meta(tcx, *p)) {
                    return None;
                }
                let kinds = (arm(tys.first()), arm(tys.get(1)));
                (kinds != (0, 0)).then_some(kinds)
            }
            _ => None,
        }
    };

    let n_locals = body.locals.len();
    let arity = body.arity as usize;
    // A runtime call answering a counted aggregate blob makes its destination
    // an option holder, which the holder walk owns the way it owns a carrier
    // whose arm type names the blob.
    let mut counted_answer = vec![false; n_locals];
    for block in &body.blocks {
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            destination,
            ..
        } = &block.terminator
            && destination.projection.is_empty()
            && (destination.local.0 as usize) < n_locals
            && answers_counted_blob(name, destination.local, body, tcx)
        {
            counted_answer[destination.local.0 as usize] = true;
        }
    }
    // A region carrier's counted payload lives in the arena that frees it
    // wholesale, but a table is always a heap allocation of its own, so the
    // carrier still owns a table arm.
    let kinds: Vec<Option<(i64, i64)>> = (0..n_locals)
        .map(|i| {
            if i == 0 || counted_answer[i] {
                None
            } else if body.locals[i].region {
                payload_kind(body.locals[i].ty).and_then(|(ok, err)| {
                    let table_only = |kind: i64| if is_table_kind(kind) { kind } else { 0 };
                    let kinds = (table_only(ok), table_only(err));
                    (kinds != (0, 0)).then_some(kinds)
                })
            } else {
                payload_kind(body.locals[i].ty)
            }
        })
        .collect();
    let of_json: Vec<bool> = body
        .locals
        .iter()
        .map(|decl| carries_json(tcx, decl.ty))
        .collect();
    if kinds.iter().all(Option::is_none) && !of_json.contains(&true) {
        return;
    }
    let is_carrier = |local: usize| local < n_locals && kinds[local].is_some();
    // A call that is not known to answer a fresh table may lend one a container
    // keeps, so only a known one makes its carrier an owner.
    let holds_table = |local: usize| {
        local < n_locals
            && kinds[local].is_some_and(|(ok, err)| is_table_kind(ok) || is_table_kind(err))
    };
    // A by-value carrier parameter is the caller's value, lent for the call.
    // A mention that hands it on takes a share of its own for what it hands
    // over, and a parameter the body reassigns takes a share at entry and is
    // then owned the way any other carrier local is.
    let is_param = |local: usize| (1..=arity).contains(&local);
    let mut reassigned = vec![false; n_locals];
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign { place, .. } = &stmt.kind
                && place.projection.is_empty()
                && (place.local.0 as usize) < n_locals
            {
                reassigned[place.local.0 as usize] = true;
            }
        }
        if let Terminator::Call { destination, .. } = &block.terminator
            && (destination.local.0 as usize) < n_locals
        {
            reassigned[destination.local.0 as usize] = true;
        }
    }
    let lent_param = |local: usize| is_param(local) && is_carrier(local) && !reassigned[local];
    // Carriers a call answers as a view of an element a container keeps.
    let mut borrowed_answer = vec![false; n_locals];
    for block in &body.blocks {
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            destination,
            ..
        } = &block.terminator
            && destination.projection.is_empty()
            && (destination.local.0 as usize) < n_locals
            && (answers_borrowed_element(name)
                || returns_borrowed_pointer(name)
                || (lends_table_values(name) && holds_table(destination.local.0 as usize)))
        {
            borrowed_answer[destination.local.0 as usize] = true;
        }
    }
    // Whether `local` reads such a view: the view itself, or a local whose one
    // definition copies one.
    let mut single_copy_src: Vec<Option<usize>> = vec![None; n_locals];
    let mut whole_defs = vec![0usize; n_locals];
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign { place, rvalue } = &stmt.kind
                && place.projection.is_empty()
                && (place.local.0 as usize) < n_locals
                && !matches!(rvalue, Rvalue::Use(Operand::Const(_)))
            {
                whole_defs[place.local.0 as usize] += 1;
                single_copy_src[place.local.0 as usize] = match rvalue {
                    Rvalue::Use(Operand::Copy(src)) if src.projection.is_empty() => {
                        Some(src.local.0 as usize)
                    }
                    _ => None,
                };
            }
        }
        if let Terminator::Call { destination, .. } = &block.terminator
            && destination.projection.is_empty()
            && (destination.local.0 as usize) < n_locals
        {
            whole_defs[destination.local.0 as usize] += 1;
        }
    }
    let reads_borrowed = |local: usize| {
        let mut cur = local;
        for _ in 0..n_locals {
            if borrowed_answer.get(cur).copied().unwrap_or(false) {
                return true;
            }
            match single_copy_src.get(cur).copied().flatten() {
                Some(src) if whole_defs[cur] == 1 => cur = src,
                _ => return false,
            }
        }
        false
    };

    // Whether a copy of such a view into `local` adds a reference.
    let counts_borrowed_copy =
        |local: usize| body.locals[local].debug_name.is_some() || whole_defs[local] > 1;

    /// Where a consuming mention sits, which decides where the emptying goes.
    #[derive(Clone, Copy)]
    enum Site {
        /// Statement `si` of block `bi`: emptied right after it.
        Stmt(usize, usize),
        /// The call ending block `bi`: emptied at the head of its target.
        Call(usize),
    }

    // Temporaries built only to be read by an ordering comparator: a key
    // wrapped in a one-element tuple for `gos_rt_desc_cmp`. The comparator
    // reads the words and keeps none of them, so a carrier placed in one is
    // lent rather than handed over.
    let lent = super::lent_slot_flags(body);
    let mut comparator_temp = vec![true; n_locals];
    {
        let mut built = vec![false; n_locals];
        let mut compared = vec![false; n_locals];
        for block in &body.blocks {
            for stmt in &block.stmts {
                match &stmt.kind {
                    StatementKind::Assign {
                        place,
                        rvalue: Rvalue::Aggregate { .. },
                    } if place.projection.is_empty() && (place.local.0 as usize) < n_locals => {
                        built[place.local.0 as usize] = true;
                        for_each_rvalue_place(
                            match &stmt.kind {
                                StatementKind::Assign { rvalue, .. } => rvalue,
                                _ => unreachable!("matched an assignment above"),
                            },
                            &mut |p| {
                                if (p.local.0 as usize) < n_locals {
                                    comparator_temp[p.local.0 as usize] = false;
                                }
                            },
                        );
                    }
                    other => for_each_stmt_place(other, &mut |p| {
                        if (p.local.0 as usize) < n_locals {
                            comparator_temp[p.local.0 as usize] = false;
                        }
                    }),
                }
            }
            let reads_only = matches!(
                &block.terminator,
                Terminator::Call { callee: Operand::Const(ConstValue::Str(name)), .. }
                    if name == "gos_rt_desc_cmp"
            );
            match &block.terminator {
                Terminator::Call {
                    callee,
                    args,
                    destination,
                    ..
                } => {
                    if (destination.local.0 as usize) < n_locals {
                        comparator_temp[destination.local.0 as usize] = false;
                    }
                    for op in std::iter::once(callee).chain(args) {
                        if let Operand::Copy(p) = op
                            && (p.local.0 as usize) < n_locals
                        {
                            if reads_only && p.projection.is_empty() {
                                compared[p.local.0 as usize] = true;
                            } else {
                                comparator_temp[p.local.0 as usize] = false;
                            }
                        }
                    }
                }
                other => {
                    for local in 0..n_locals {
                        if crate::opt::term_mentions_local(other, Local(local as u32)) {
                            comparator_temp[local] = false;
                        }
                    }
                }
            }
        }
        // One that nothing reads is an ordinary value, which the field walk
        // releases, so it counts what it is built from.
        for (local, (built, compared)) in built.into_iter().zip(compared).enumerate() {
            comparator_temp[local] &= built && compared;
        }
        // A slot the builder lent to a comparison is one too, whichever
        // runtime comparison reads it.
        for (temp, is_lent) in comparator_temp.iter_mut().zip(&lent) {
            *temp |= *is_lent;
        }
    }

    // Whether the by-value aggregate a local holds gives back the carrier
    // payloads its slots own - the field walk's reach.
    let owns_carrier_fields = |local: usize| {
        let ty = body.locals[local].ty;
        let by_value = match tcx.kind_of(ty) {
            TyKind::Tuple(_) | TyKind::Array { .. } => true,
            TyKind::Adt { def, .. } => {
                def.local < u32::MAX - 16 && !tcx.is_inline_enum_ty(ty) && !tcx.is_rc_managed(ty)
            }
            _ => false,
        };
        by_value
            && aggregate_rc_field_paths(tcx, ty)
                .iter()
                .any(|(_, kind)| matches!(kind, FieldRcKind::Carrier { .. }))
    };
    // Whether a box of a carrier of type `ty` owns the carrier's payload: only
    // the structural meta names the payload word as a child.
    let box_owns_payload = |ty: gossamer_types::Ty| {
        tcx.rc_meta(&format!("gos_rc_meta_boxaggr_{}", ty.as_u32()))
            .is_some()
    };
    // Whether a `gos_rt_result_new` payload operand is a carrier the backend
    // copies into a counted box, which takes a share of its payload.
    let boxes_with_share = |op: &Operand| {
        let Operand::Copy(p) = op else {
            return false;
        };
        if !p.projection.is_empty() || p.local.0 as usize >= n_locals {
            return false;
        }
        kinds[p.local.0 as usize].is_some() && box_owns_payload(body.locals[p.local.0 as usize].ty)
    };
    // Whether a `gos_enum_load` reads a carrier whose payload the enum node
    // owns: the variant meta names the payload word as a child.
    let reads_node_carrier = |name: &str, ty: gossamer_types::Ty| {
        name == "gos_enum_load"
            && crate::lower::helpers::carrier_arm_child_kinds(tcx, ty)
                .is_some_and(|(ok, err)| ok.is_some() || err.is_some())
    };
    // Carriers read out of a box, which keeps its own share: each takes one
    // of its own right after the read.
    let mut views: Vec<(usize, Site)> = Vec::new();
    let aliases = bare_copies(body);
    let scope_bound_bindings = super::scope_bound_binding_flags(body);
    // `(carrier, block, stmt)`: an aggregate built at that statement took a
    // share of the carrier's payload.
    let mut aggregate_shares: Vec<(usize, usize, usize)> = Vec::new();
    // The same for a carrier of a `json::Value`, which `insert_json_frees` releases.
    let mut json_shares: Vec<(usize, usize, usize)> = Vec::new();
    let mut withdrawn = vec![false; n_locals];
    // `(carrier, block, stmt)`: stores and returns whose source keeps the
    // share it holds, so the copy takes one.
    let mut shared_copies: Vec<(usize, usize, usize)> = Vec::new();
    let mut copies: Vec<(usize, usize)> = Vec::new();
    let mut consumes: Vec<(usize, Site)> = Vec::new();
    // Mentions that hand a lent parameter on, each taking a share first.
    let mut escapes: Vec<(usize, Site)> = Vec::new();
    // Redefinitions: before statement `si` of block `bi`, or before the call
    // ending block `bi` (`None`).
    let mut redefinitions: Vec<(usize, usize, Option<usize>)> = Vec::new();
    let mut predecessors = vec![0u32; body.blocks.len()];

    let mentions_of = |op: &Operand, out: &mut Vec<usize>| {
        if let Operand::Copy(p) = op {
            out.push(p.local.0 as usize);
        }
    };

    let lent_to_callbacks = references_lent_to_callbacks(body);
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            // The give-back of an arm a call left unheld belongs to that call's
            // mention, which the terminator walk classifies.
            if let StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { args, .. },
                ..
            } = &stmt.kind
                && let Some(Operand::Copy(p)) = args.first()
                && gives_back_payload(stmt, p.local)
            {
                continue;
            }
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                for_each_stmt_place(&stmt.kind, &mut |p| {
                    if (p.local.0 as usize) < n_locals {
                        withdrawn[p.local.0 as usize] = true;
                    }
                });
                continue;
            };
            let dest = place.local.0 as usize;
            if is_carrier(dest) {
                if place.projection.is_empty() {
                    let owned_def = match rvalue {
                        // A carrier copied out of an aggregate's field or an
                        // array's element, or read through a reference, leaves
                        // that place holding
                        // its share, so the binding takes one of its own and
                        // gives it back like any owner.
                        Rvalue::Use(Operand::Copy(src))
                            if !src.projection.is_empty()
                                && (src.local.0 as usize) < n_locals
                                && src.projection.iter().all(|p| {
                                    matches!(
                                        p,
                                        crate::ir::Projection::Field(_)
                                            | crate::ir::Projection::Index(_)
                                            | crate::ir::Projection::Deref
                                    )
                                }) =>
                        {
                            views.push((dest, Site::Stmt(bi, si)));
                            true
                        }
                        // A binding of an element a container still holds
                        // keeps its value when the container is written, and a
                        // local also given other values releases them, so
                        // each needs a reference.
                        Rvalue::Use(Operand::Copy(src))
                            if src.projection.is_empty()
                                && counts_borrowed_copy(dest)
                                && (src.local.0 as usize) < n_locals
                                && reads_borrowed(src.local.0 as usize) =>
                        {
                            views.push((dest, Site::Stmt(bi, si)));
                            true
                        }
                        // A copy of a diverging value never runs.
                        Rvalue::Use(Operand::Copy(src))
                            if src.projection.is_empty()
                                && (src.local.0 as usize) < n_locals
                                && matches!(
                                    tcx.kind_of(body.locals[src.local.0 as usize].ty),
                                    gossamer_types::TyKind::Never
                                ) =>
                        {
                            true
                        }
                        Rvalue::Use(Operand::Copy(src)) => {
                            src.projection.is_empty()
                                && is_carrier(src.local.0 as usize)
                                && kinds[src.local.0 as usize] == kinds[dest]
                        }
                        Rvalue::CallIntrinsic { name, .. } => {
                            *name == "gos_rt_result_new"
                                || reads_boxed_carrier(name)
                                || reads_node_carrier(name, body.locals[dest].ty)
                        }
                        _ => false,
                    };
                    if let Rvalue::CallIntrinsic { name, .. } = rvalue
                        && reads_boxed_carrier(name)
                    {
                        if box_owns_payload(body.locals[dest].ty) {
                            views.push((dest, Site::Stmt(bi, si)));
                        } else {
                            withdrawn[dest] = true;
                        }
                    }
                    // A carrier read out of an enum node, which keeps its own
                    // share of the payload, as a field or a box does.
                    if let Rvalue::CallIntrinsic { name, .. } = rvalue
                        && reads_node_carrier(name, body.locals[dest].ty)
                    {
                        views.push((dest, Site::Stmt(bi, si)));
                    }
                    if owned_def {
                        redefinitions.push((dest, bi, Some(si)));
                    } else {
                        withdrawn[dest] = true;
                    }
                } else {
                    withdrawn[dest] = true;
                }
            }
            match rvalue {
                Rvalue::Use(Operand::Copy(src))
                    if src.projection.is_empty() && is_carrier(src.local.0 as usize) =>
                {
                    let s = src.local.0 as usize;
                    // An element answered out of a container that the frame
                    // frees takes a share of its own for the caller.
                    if place.local == Local::RETURN
                        && place.projection.is_empty()
                        && reads_borrowed(s)
                    {
                        shared_copies.push((s, bi, si));
                    }
                    // `let u = t` adds a reference for `u`, so `t` is not used up.
                    let adds_a_reference = place.projection.is_empty()
                        && is_carrier(dest)
                        && counts_borrowed_copy(dest)
                        && reads_borrowed(s);
                    if lent_param(s) {
                        escapes.push((s, Site::Stmt(bi, si)));
                    } else if !adds_a_reference {
                        if place.projection.is_empty()
                            && is_carrier(dest)
                            && kinds[s] == kinds[dest]
                        {
                            copies.push((dest, s));
                        }
                        consumes.push((s, Site::Stmt(bi, si)));
                    }
                }
                // A release marker stands for the releases the body gives its
                // local, placed later (`release_scope_bound_bindings`): it
                // hands the payload to nothing, so the carrier keeps owning it.
                Rvalue::CallIntrinsic { name, .. }
                    if *name == crate::lower::RELEASE_TEMP_MARKER
                        || *name == crate::lower::RELEASE_BINDING_MARKER => {}
                Rvalue::CallIntrinsic { name, args } => {
                    let mut locals = Vec::new();
                    for (idx, arg) in args.iter().enumerate() {
                        if idx == 0 && queries_arm(name) {
                            continue;
                        }
                        // A carrier payload is copied into a box holding its
                        // own share, so the operand keeps the one it has.
                        if idx == 1 && *name == "gos_rt_result_new" && boxes_with_share(arg) {
                            continue;
                        }
                        // A carrier stored into a closure's environment takes a
                        // share of its own there, and a retain counts a holder
                        // made elsewhere, so the operand keeps its own.
                        if (idx == 2
                            && *name == "gos_store_i128"
                            && stores_into_closure_env(args, body, tcx))
                            || matches!(
                                *name,
                                "gos_rt_result_payload_retain" | "gos_rt_option_slot_retain"
                            )
                        {
                            continue;
                        }
                        // The release pass takes no share out of the extraction
                        // of an aliased carrier or of a parameter, so the carrier
                        // keeps its own.
                        // A table read out of its carrier takes a share of its
                        // own (`share_extracted_tables`), so the carrier keeps
                        // the one it has.
                        if idx == 0
                            && *name == "gos_rt_result_payload"
                            && place.projection.is_empty()
                            && table_payload_kind(tcx, body.locals[dest].ty).is_some()
                        {
                            continue;
                        }
                        // A binding whose type holds a cleanup lives to the end
                        // of its block, so its payload's binding takes a share
                        // of its own and the carrier keeps the one it has.
                        if idx == 0
                            && *name == "gos_rt_result_payload"
                            && matches!(arg, Operand::Copy(p)
                                if p.projection.is_empty()
                                    && (p.local.0 as usize) < n_locals
                                    && (aliases.sourced[p.local.0 as usize]
                                        || aliases.target[p.local.0 as usize]
                                        || aliases.extracted_twice[p.local.0 as usize]
                                        || is_param(p.local.0 as usize)
                                        || scope_bound_bindings[p.local.0 as usize]))
                        {
                            continue;
                        }
                        mentions_of(arg, &mut locals);
                    }
                    for l in locals.into_iter().filter(|l| is_carrier(*l)) {
                        if lent_param(l) {
                            escapes.push((l, Site::Stmt(bi, si)));
                        } else {
                            consumes.push((l, Site::Stmt(bi, si)));
                        }
                    }
                    for arg in args {
                        if let Operand::Copy(p) = arg
                            && !p.projection.is_empty()
                            && (p.local.0 as usize) < n_locals
                        {
                            withdrawn[p.local.0 as usize] = true;
                        }
                    }
                }
                Rvalue::Aggregate { .. }
                    if place.projection.is_empty() && comparator_temp[dest.min(n_locals - 1)] => {}
                // A tuple, array, or by-value struct takes a share of each
                // carrier slot it is built from, and gives it back at its own
                // death, so the operand is lent and keeps its share.
                Rvalue::Aggregate { operands, .. }
                    if place.projection.is_empty()
                        && dest < n_locals
                        && owns_carrier_fields(dest) =>
                {
                    for op in operands {
                        if let Operand::Copy(p) = op
                            && p.projection.is_empty()
                            && of_json.get(p.local.0 as usize).copied().unwrap_or(false)
                        {
                            json_shares.push((p.local.0 as usize, bi, si));
                        }
                        match op {
                            // An aggregate's carrier field owns the payload of
                            // either arm, which its field walk gives back.
                            Operand::Copy(p)
                                if p.projection.is_empty() && is_carrier(p.local.0 as usize) =>
                            {
                                aggregate_shares.push((p.local.0 as usize, bi, si));
                            }
                            Operand::Copy(p) if (p.local.0 as usize) < n_locals => {
                                withdrawn[p.local.0 as usize] = true;
                            }
                            _ => {}
                        }
                    }
                }
                // `&mut c` lends the carrier for the call it is passed to: a
                // store through it gives back the slot's old payload and
                // hands the new one to the slot, so `c` still owns whatever
                // it holds afterwards.
                Rvalue::Ref {
                    mutable: true,
                    place: p,
                } if p.projection.is_empty() && is_carrier(p.local.0 as usize) => {}
                // A callback reads a two-word accumulator or element through its
                // address and returns before the frame touches it again.
                Rvalue::Ref {
                    mutable: false,
                    place: p,
                } if p.projection.is_empty()
                    && is_carrier(p.local.0 as usize)
                    && place.projection.is_empty()
                    && lent_to_callbacks[dest] => {}
                _ => for_each_rvalue_place(rvalue, &mut |p| {
                    if (p.local.0 as usize) < n_locals {
                        withdrawn[p.local.0 as usize] = true;
                    }
                }),
            }
        }
        match &block.terminator {
            Terminator::Call {
                callee,
                args,
                destination,
                target,
            } => {
                let name = match callee {
                    Operand::Const(ConstValue::Str(name)) => name.as_str(),
                    _ => "",
                };
                if let Operand::Copy(p) = callee
                    && (p.local.0 as usize) < n_locals
                {
                    withdrawn[p.local.0 as usize] = true;
                }
                let dest = destination.local.0 as usize;
                let gossamer_callee = match callee {
                    Operand::FnRef { .. } | Operand::Copy(_) => true,
                    Operand::Const(ConstValue::Str(name)) => {
                        !name.starts_with("gos_rt_") && name != "gos_load" && name != "gos_store"
                    }
                    Operand::Const(_) => false,
                };
                let mut consumed_here = Vec::new();
                for (idx, arg) in args.iter().enumerate() {
                    let Operand::Copy(p) = arg else {
                        continue;
                    };
                    let l = p.local.0 as usize;
                    if l >= n_locals {
                        continue;
                    }
                    if !p.projection.is_empty() {
                        withdrawn[l] = true;
                        continue;
                    }
                    // A vec that holds carriers owns their payloads, so its push
                    // takes a share of its own and the argument keeps its one.
                    // A map keeps a two-word value in a box of its own, copied
                    // at the call, and a `get_or` default is read in place, so
                    // the argument keeps its share either way.
                    let map_copies_value = name.starts_with("gos_rt_map_get_or")
                        || ((name.starts_with("gos_rt_map_insert")
                            || name.starts_with("gos_rt_map_or_insert"))
                            && {
                                let ty = body.locals[l].ty;
                                tcx.rc_meta(&format!("gos_rc_meta_boxaggr_{}", ty.as_u32()))
                                    .is_some()
                                    || tcx.aggr_copy_meta(ty).is_some()
                            });
                    // An unwrapped table takes a share of its own, as above.
                    if idx == 0
                        && moves_table_carrier(name)
                        && destination.projection.is_empty()
                        && dest < n_locals
                        && table_payload_kind(tcx, body.locals[dest].ty).is_some()
                    {
                        continue;
                    }
                    // A boxed-carrier reader answers words the box still owns
                    // and takes its own share of them, so the fallback it may
                    // answer instead is lent the same way. A Gossamer callee
                    // takes its by-value parameters as borrows it cannot
                    // outlive, so a carrier handed to one stays this frame's.
                    if !is_carrier(l)
                        || (sends_on_a_channel(name) && box_owns_payload(body.locals[l].ty))
                        || reads_table_carrier(name)
                        || renders_args(name)
                        || (idx == 0 && queries_arm(name))
                        // A keyed lookup reads its key and keeps none of it.
                        || (idx == 1 && name.contains("_skey") && super::copies_string_key(name))
                        || is_element_push(name)
                        || map_copies_value
                        || reads_boxed_carrier(name)
                        || gossamer_callee
                        || answers_argument_or_none(name)
                    {
                        continue;
                    }
                    consumed_here.push(l);
                }
                for l in consumed_here {
                    match target {
                        _ if lent_param(l) => escapes.push((l, Site::Call(bi))),
                        Some(_) => consumes.push((l, Site::Call(bi))),
                        None => withdrawn[l] = true,
                    }
                }
                if is_carrier(dest)
                    && destination.projection.is_empty()
                    && target.is_some()
                    && reads_boxed_carrier(name)
                {
                    // A box a pop, remove, or receive took out of its container
                    // is the frame's own, so the words read out of it are too.
                    let popped_box = matches!(args.first(), Some(Operand::Copy(src))
                        if src.projection.is_empty()
                            && body.blocks.iter().any(|b| matches!(&b.terminator,
                                Terminator::Call {
                                    callee: Operand::Const(ConstValue::Str(n)),
                                    destination,
                                    ..
                                } if destination.local == src.local
                                    && destination.projection.is_empty()
                                    && (super::tables::takes_element_out(n)
                                        || n.starts_with("gos_rt_chan_recv")
                                        || n.starts_with("gos_rt_chan_try_recv")
                                        || n == "gos_rt_join"))));
                    if box_owns_payload(body.locals[dest].ty) {
                        views.push((dest, Site::Call(bi)));
                    } else if !popped_box {
                        withdrawn[dest] = true;
                    }
                }
                // The arguments keep what they hold, so the answer takes a
                // share of its own.
                if answers_argument_or_none(name)
                    && is_carrier(dest)
                    && destination.projection.is_empty()
                    && target.is_some()
                {
                    views.push((dest, Site::Call(bi)));
                }
                if is_carrier(dest) {
                    // A carrier read out of a container slot borrows the
                    // payload the container still owns, and a table carrier
                    // is owned only when the call answered its table fresh.
                    if destination.projection.is_empty()
                        && target.is_some()
                        && !answers_borrowed_element(name)
                        && !returns_borrowed_pointer(name)
                        && name != "gos_load"
                        && (!holds_table(dest)
                            || answers_owned_table_carrier(callee, user_fn_names)
                            || name.starts_with("gos_rt_result_")
                            || name.starts_with("gos_rt_option_"))
                    {
                        // The answer holds the argument's table, so the two
                        // share whatever the walk decides for either.
                        if holds_table(dest)
                            && passes_table_through(name)
                            && let Some(Operand::Copy(src)) = args.first()
                            && src.projection.is_empty()
                            && is_carrier(src.local.0 as usize)
                        {
                            copies.push((dest, src.local.0 as usize));
                        }
                        redefinitions.push((dest, bi, None));
                    } else {
                        withdrawn[dest] = true;
                    }
                }
            }
            Terminator::SwitchInt { discriminant, .. } => {
                if let Operand::Copy(p) = discriminant
                    && (p.local.0 as usize) < n_locals
                {
                    withdrawn[p.local.0 as usize] = true;
                }
            }
            Terminator::Assert { cond, msg, .. } => {
                for op in std::iter::once(cond).chain(msg.operands()) {
                    if let Operand::Copy(p) = op
                        && (p.local.0 as usize) < n_locals
                    {
                        withdrawn[p.local.0 as usize] = true;
                    }
                }
            }
            Terminator::Drop { place, .. } => {
                if (place.local.0 as usize) < n_locals {
                    withdrawn[place.local.0 as usize] = true;
                }
            }
            Terminator::Goto { .. }
            | Terminator::Return
            | Terminator::Resume
            | Terminator::Unreachable
            | Terminator::Panic { .. } => {}
        }
        for succ in successors_of(&block.terminator) {
            if let Some(count) = predecessors.get_mut(succ) {
                *count += 1;
            }
        }
    }

    // A lent parameter is the caller's to release, so this frame never owns it.
    for (local, slot) in withdrawn.iter_mut().enumerate() {
        if lent_param(local) {
            *slot = true;
        }
    }
    // A redefinition that also reads the local hands the old value to the
    // call or rvalue defining the new one, so the release before it would free
    // what that reader takes.
    for &(local, bi, si) in &redefinitions {
        let block = &body.blocks[bi];
        let reads_itself = match si {
            Some(si) => match &block.stmts[si].kind {
                StatementKind::Assign { rvalue, .. } => {
                    crate::opt::rvalue_mentions_local(rvalue, Local(local as u32))
                }
                _ => true,
            },
            None => match &block.terminator {
                Terminator::Call { callee, args, .. } => std::iter::once(callee)
                    .chain(args)
                    .any(|op| matches!(op, Operand::Copy(p) if p.local.0 as usize == local)),
                _ => true,
            },
        };
        if reads_itself {
            withdrawn[local] = true;
        }
    }
    // A consuming mention empties the local, which is sound only when nothing
    // reads it afterwards, and a call's emptying needs a target only that
    // call reaches.
    let mut kept_consumes = Vec::with_capacity(consumes.len());
    // `(carrier, block, arm)`: the call ending the block takes a share of the
    // carrier before it runs - of the one arm named, or of both.
    let mut handed_shares: Vec<(usize, usize, Option<usize>)> = Vec::new();
    for &(local, site) in &consumes {
        let last_use = match site {
            Site::Stmt(bi, si) => consume_is_last_use(body, (bi, si), Local(local as u32)),
            Site::Call(bi) => {
                let single_entry = match &body.blocks[bi].terminator {
                    Terminator::Call {
                        target: Some(t), ..
                    } => predecessors.get(t.0 as usize).copied() == Some(1),
                    _ => false,
                };
                let read_later = !call_is_last_read(body, bi, Local(local as u32));
                // A runtime call the local outlives is handed a share of its
                // own, so the local keeps the one it holds for its later
                // readers. A call that leaves one receiver arm unheld is
                // handed only the arm its answer keeps, since nothing gives
                // the other arm back while the local still holds it.
                if read_later
                    && let Terminator::Call { callee, args, .. } = &body.blocks[bi].terminator
                {
                    let name = match callee {
                        Operand::Const(ConstValue::Str(name)) => name.as_str(),
                        _ => "",
                    };
                    let answered_arm = discarded_receiver_arm(name).and_then(|(arm, recv_at)| {
                        matches!(args.get(recv_at), Some(Operand::Copy(p))
                            if p.projection.is_empty() && p.local.0 as usize == local)
                        .then_some(1 - arm)
                    });
                    handed_shares.push((local, bi, answered_arm));
                    continue;
                }
                single_entry && !read_later
            }
        };
        if last_use {
            kept_consumes.push((local, site));
            continue;
        }
        // A copy into another carrier binding that the source outlives leaves
        // both holding the value, so the copy takes a share of its own and
        // neither is emptied.
        let shared_copy = match site {
            Site::Stmt(bi, si) => match &body.blocks[bi].stmts[si].kind {
                StatementKind::Assign {
                    place,
                    rvalue: Rvalue::Use(Operand::Copy(src)),
                } if place.projection.is_empty()
                    && src.projection.is_empty()
                    && src.local.0 as usize == local
                    && place.local != Local::RETURN
                    && copies.contains(&(place.local.0 as usize, local)) =>
                {
                    Some(place.local.0 as usize)
                }
                _ => None,
            },
            Site::Call(_) => None,
        };
        // A field store the source outlives takes a share of its own for the
        // field (`insert_rc_releases`), so the source keeps the one it holds.
        let field_store = matches!(site, Site::Stmt(bi, si)
            if matches!(&body.blocks[bi].stmts[si].kind, StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(src)),
            } if !place.projection.is_empty()
                && place.projection.iter().all(|p| matches!(p, crate::ir::Projection::Field(_)))
                && src.projection.is_empty()
                && src.local.0 as usize == local));
        if field_store {
            continue;
        }
        // An enum node or a sequence element holds its payload's share beside
        // a carrier read again later, so the store takes one for it.
        let keeps_beside = |stmt: &Statement| match &stmt.kind {
            StatementKind::Assign {
                rvalue:
                    Rvalue::CallIntrinsic {
                        name: "gos_store_i128",
                        ..
                    },
                ..
            } => true,
            StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(_)),
            } => {
                matches!(
                    place.projection.last(),
                    Some(crate::ir::Projection::Index(_))
                ) && (counts_borrowed_copy(local) || !reads_borrowed(local))
            }
            _ => false,
        };
        if let Site::Stmt(bi, si) = site
            && keeps_beside(&body.blocks[bi].stmts[si])
        {
            shared_copies.push((local, bi, si));
            continue;
        }
        match shared_copy {
            Some(dest) => {
                views.push((dest, site));
                copies.retain(|&pair| pair != (dest, local));
            }
            None => {
                withdrawn[local] = true;
                kept_consumes.push((local, site));
            }
        }
    }
    consumes = kept_consumes;
    // Two carriers that exchange a value share its fate.
    loop {
        let mut changed = false;
        for &(dest, src) in &copies {
            if withdrawn[dest] != withdrawn[src] {
                withdrawn[dest] = true;
                withdrawn[src] = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let owner = |local: usize| is_carrier(local) && !withdrawn[local];
    // Stores that replace a carrier in place, through a reference or into a
    // vector element, give back what the slot held whoever owns the rest.
    let replaces_slot = body.blocks.iter().any(|block| {
        block.stmts.iter().any(|stmt| {
            matches!(&stmt.kind, StatementKind::Assign { place, .. }
                if place.projection.as_slice() == [crate::ir::Projection::Deref])
        }) || block.stmts.iter().any(|stmt| {
            matches!(&stmt.kind, StatementKind::Assign { place, .. }
                if matches!(place.projection.last(), Some(crate::ir::Projection::Index(_))))
        }) || matches!(&block.terminator, Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)), ..
        } if name == "gos_rt_vec_set_i128")
    });
    if (0..n_locals).all(|l| !owner(l))
        && aggregate_shares.is_empty()
        && json_shares.is_empty()
        && views.is_empty()
        && escapes.is_empty()
        && handed_shares.is_empty()
        && shared_copies.is_empty()
        && !replaces_slot
    {
        return;
    }
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    let new_local = |body: &mut Body| {
        let sink = Local(u32::try_from(body.locals.len()).expect("local overflow"));
        body.locals.push(crate::ir::LocalDecl {
            ty: unit_ty,
            debug_name: None,
            mutable: false,
            region: false,
        });
        sink
    };
    let release_stmt = |sink: Local, local: usize, span| Statement {
        kind: StatementKind::Assign {
            place: Place::local(sink),
            rvalue: Rvalue::CallIntrinsic {
                name: "gos_rt_result_payload_release",
                args: vec![
                    Operand::Copy(Place::local(Local(local as u32))),
                    Operand::Const(ConstValue::Int(i128::from(kinds[local].map_or(0, |k| k.0)))),
                    Operand::Const(ConstValue::Int(i128::from(kinds[local].map_or(0, |k| k.1)))),
                ],
            },
        },
        span,
        inlined: None,
    };
    let retain_stmt = |sink: Local, local: usize, span| Statement {
        kind: StatementKind::Assign {
            place: Place::local(sink),
            rvalue: Rvalue::CallIntrinsic {
                name: "gos_rt_result_payload_retain",
                args: vec![
                    Operand::Copy(Place::local(Local(local as u32))),
                    Operand::Const(ConstValue::Int(i128::from(kinds[local].map_or(0, |k| k.0)))),
                    Operand::Const(ConstValue::Int(i128::from(kinds[local].map_or(0, |k| k.1)))),
                ],
            },
        },
        span,
        inlined: None,
    };
    let empty_stmt = |local: usize, span| Statement {
        kind: StatementKind::Assign {
            place: Place::local(Local(local as u32)),
            rvalue: Rvalue::CallIntrinsic {
                name: "gos_rt_result_new",
                args: vec![
                    Operand::Const(ConstValue::Int(1)),
                    Operand::Const(ConstValue::Int(0)),
                ],
            },
        },
        span,
        inlined: None,
    };

    // `(block, position, rank, statement)`, applied from the highest position
    // down so each insertion leaves the positions below it valid. Statements
    // sharing a position run in rank order: an entry emptying or entry share
    // first (`ENTRY`), then the emptying of a value a mention just handed over
    // (`EMPTY`), then the shares taken of what the statement before defined
    // (`RETAIN`), and releases last (`RELEASE`), which so read either a share
    // the local still holds or an empty arm. A release can name the payload a
    // retain at the same position takes - the old value of a carrier being
    // redefined from a read of its own slot - so the retain runs first.
    const ENTRY: u8 = 0;
    const EMPTY: u8 = 1;
    const RETAIN: u8 = 2;
    const RELEASE: u8 = 3;
    let mut inserts: Vec<(usize, usize, u8, Statement)> = Vec::new();
    // The aggregate's field walk gives back both arms' payloads, so the share
    // it takes covers both arms too.
    for &(local, bi, si) in &shared_copies {
        let sink = new_local(body);
        let span = body.blocks[bi].span;
        inserts.push((bi, si + 1, RETAIN, retain_stmt(sink, local, span)));
    }
    for &(local, bi, si) in &aggregate_shares {
        let sink = new_local(body);
        let span = body.blocks[bi].span;
        inserts.push((bi, si + 1, RETAIN, retain_stmt(sink, local, span)));
    }
    for &(local, bi, si) in &json_shares {
        let sink = new_local(body);
        let span = body.blocks[bi].span;
        let mut retain = retain_stmt(sink, local, span);
        if let StatementKind::Assign {
            rvalue: Rvalue::CallIntrinsic { args, .. },
            ..
        } = &mut retain.kind
        {
            args[1] = Operand::Const(ConstValue::Int(i128::from(JSON_PAYLOAD_KIND)));
            args[2] = Operand::Const(ConstValue::Int(0));
        }
        inserts.push((bi, si + 1, RETAIN, retain));
    }
    // A store through `&mut Option<T>` replaces the caller's carrier, whose
    // counted payload goes back first; the stored value's share is handed
    // over with it.
    let mut deref_stores: Vec<(usize, usize, Local, (i64, i64))> = Vec::new();
    // A store into an element of a vector of carriers: its block, the
    // element, the payload kinds of its arms, and the local stored when that
    // is a view of a container's element.
    struct ElementStore {
        block: usize,
        slot: Place,
        kinds: (i64, i64),
        view: Option<usize>,
    }
    let mut element_stores: Vec<ElementStore> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(_)),
            } = &stmt.kind
                && place.projection.as_slice() == [crate::ir::Projection::Deref]
                && (place.local.0 as usize) < n_locals
                && let gossamer_types::TyKind::Ref { inner, .. } =
                    tcx.kind_of(body.locals[place.local.0 as usize].ty)
                && let Some((ok, err)) = payload_kind(*inner)
            {
                deref_stores.push((bi, si, place.local, (ok, err)));
            }
        }
    }
    // A store into an element of a vector of carriers replaces the element,
    // whose counted payload goes back first in the same way.
    for (bi, block) in body.blocks.iter().enumerate() {
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            ..
        } = &block.terminator
            && name == "gos_rt_vec_set_i128"
            && let [Operand::Copy(vec), Operand::Copy(index), stored] = args.as_slice()
            && vec.projection.is_empty()
            && index.projection.is_empty()
            && (vec.local.0 as usize) < n_locals
            && let gossamer_types::TyKind::Vec(elem) | gossamer_types::TyKind::Slice(elem) =
                tcx.kind_of(pointee_of(tcx, body.locals[vec.local.0 as usize].ty))
            && let Some((ok, err)) = payload_kind(*elem)
        {
            let slot = Place {
                local: vec.local,
                projection: vec![crate::ir::Projection::Index(index.local)].into(),
            };
            // An element read out of a container (`v[0] = v[1]`) is still the
            // container's, so the new place adds a reference. A
            // binding of one owns its value and hands that share over.
            let view = match stored {
                Operand::Copy(p)
                    if p.projection.is_empty()
                        && reads_borrowed(p.local.0 as usize)
                        && !owner(p.local.0 as usize) =>
                {
                    Some(p.local.0 as usize)
                }
                _ => None,
            };
            element_stores.push(ElementStore {
                block: bi,
                slot,
                kinds: (ok, err),
                view,
            });
        }
    }
    // Each element store is its block's call, so its release goes last.
    for ElementStore {
        block: bi,
        slot,
        kinds: (ok, err),
        view,
    } in element_stores
    {
        let si = body.blocks[bi].stmts.len();
        if let Some(view) = view {
            let sink = new_local(body);
            let span = body.blocks[bi].span;
            inserts.push((bi, si, RETAIN, retain_stmt(sink, view, span)));
        }
        let sink = new_local(body);
        let span = body.blocks[bi].span;
        inserts.push((
            bi,
            si,
            RELEASE,
            Statement {
                kind: StatementKind::Assign {
                    place: Place::local(sink),
                    rvalue: Rvalue::CallIntrinsic {
                        name: "gos_rt_result_payload_release",
                        args: vec![
                            Operand::Copy(slot),
                            Operand::Const(ConstValue::Int(i128::from(ok))),
                            Operand::Const(ConstValue::Int(i128::from(err))),
                        ],
                    },
                },
                span,
                inlined: None,
            },
        ));
    }
    // A store into an element of a fixed array of carriers replaces the
    // element, whose counted payload goes back first.
    let mut array_stores: Vec<(usize, usize, Place, (i64, i64))> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(_)),
            } = &stmt.kind
                && let Some(elem) = super::slots::replaced_array_element(tcx, &body.locals, place)
                && let Some((ok, err)) = payload_kind(elem)
            {
                array_stores.push((bi, si, place.clone(), (ok, err)));
            }
        }
    }
    for (bi, si, slot, (ok, err)) in array_stores {
        let sink = new_local(body);
        let span = body.blocks[bi].span;
        inserts.push((
            bi,
            si,
            RELEASE,
            Statement {
                kind: StatementKind::Assign {
                    place: Place::local(sink),
                    rvalue: Rvalue::CallIntrinsic {
                        name: "gos_rt_result_payload_release",
                        args: vec![
                            Operand::Copy(slot),
                            Operand::Const(ConstValue::Int(i128::from(ok))),
                            Operand::Const(ConstValue::Int(i128::from(err))),
                        ],
                    },
                },
                span,
                inlined: None,
            },
        ));
    }
    for (bi, si, reference, (ok, err)) in deref_stores {
        let sink = new_local(body);
        let span = body.blocks[bi].span;
        let slot = Place {
            local: reference,
            projection: vec![crate::ir::Projection::Deref].into(),
        };
        inserts.push((
            bi,
            si,
            RELEASE,
            Statement {
                kind: StatementKind::Assign {
                    place: Place::local(sink),
                    rvalue: Rvalue::CallIntrinsic {
                        name: "gos_rt_result_payload_release",
                        args: vec![
                            Operand::Copy(slot),
                            Operand::Const(ConstValue::Int(i128::from(ok))),
                            Operand::Const(ConstValue::Int(i128::from(err))),
                        ],
                    },
                },
                span,
                inlined: None,
            },
        ));
    }
    for &(local, bi, si) in &redefinitions {
        if !owner(local) {
            continue;
        }
        let sink = new_local(body);
        let span = body.blocks[bi].span;
        let position = si.unwrap_or(body.blocks[bi].stmts.len());
        inserts.push((bi, position, RELEASE, release_stmt(sink, local, span)));
    }
    for &(local, site) in &consumes {
        if !owner(local) {
            continue;
        }
        match site {
            Site::Stmt(bi, si) => {
                let span = body.blocks[bi].span;
                inserts.push((bi, si + 1, EMPTY, empty_stmt(local, span)));
            }
            Site::Call(bi) => {
                if let Terminator::Call {
                    target: Some(t), ..
                } = &body.blocks[bi].terminator
                {
                    let target = t.0 as usize;
                    let span = body.blocks[target].span;
                    // The give-back of the arm the call left unheld reads the
                    // carrier first, so the emptying follows it.
                    let position = body.blocks[target]
                        .stmts
                        .iter()
                        .take_while(|stmt| gives_back_payload(stmt, Local(local as u32)))
                        .count();
                    inserts.push((target, position, EMPTY, empty_stmt(local, span)));
                }
            }
        }
    }
    // A view takes its share whether or not the walk owns it: an owner gives
    // the share back, and a local the walk leaves alone keeps the box's
    // payload alive rather than reading it after the box is gone.
    for &(local, site) in &views {
        let (bi, position) = match site {
            Site::Stmt(bi, si) => (bi, si + 1),
            Site::Call(bi) => match &body.blocks[bi].terminator {
                Terminator::Call {
                    target: Some(t), ..
                } => (t.0 as usize, 0),
                _ => continue,
            },
        };
        let sink = new_local(body);
        let span = body.blocks[bi].span;
        inserts.push((bi, position, RETAIN, retain_stmt(sink, local, span)));
    }
    // A lent parameter takes the share it hands on right before the mention
    // that hands it on, which leaves the parameter itself as it was.
    for &(local, site) in &escapes {
        let (bi, position) = match site {
            Site::Stmt(bi, si) => (bi, si),
            Site::Call(bi) => (bi, body.blocks[bi].stmts.len()),
        };
        let sink = new_local(body);
        let span = body.blocks[bi].span;
        inserts.push((bi, position, RETAIN, retain_stmt(sink, local, span)));
    }
    for &(local, bi, arm) in &handed_shares {
        if !owner(local) {
            continue;
        }
        let sink = new_local(body);
        let span = body.blocks[bi].span;
        let mut stmt = retain_stmt(sink, local, span);
        if let (
            Some(arm),
            StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { args, .. },
                ..
            },
        ) = (arm, &mut stmt.kind)
        {
            args[2 - arm] = Operand::Const(ConstValue::Int(0));
        }
        let position = body.blocks[bi].stmts.len();
        inserts.push((bi, position, RETAIN, stmt));
    }
    let returns: Vec<usize> = body
        .blocks
        .iter()
        .enumerate()
        .filter(|(_, block)| matches!(block.terminator, Terminator::Return))
        .map(|(bi, _)| bi)
        .collect();
    for local in (0..n_locals).filter(|l| owner(*l)) {
        for &bi in &returns {
            let sink = new_local(body);
            let span = body.blocks[bi].span;
            let position = body.blocks[bi].stmts.len();
            inserts.push((bi, position, RELEASE, release_stmt(sink, local, span)));
        }
        let span = body.blocks[0].span;
        // A reassigned parameter arrives holding the caller's payload, so it
        // takes a share of that at entry where any other local starts empty.
        if is_param(local) {
            let sink = new_local(body);
            inserts.push((0, 0, ENTRY, retain_stmt(sink, local, span)));
        } else {
            inserts.push((0, 0, ENTRY, empty_stmt(local, span)));
        }
    }
    inserts.sort_by_key(|a| (a.0, a.1, a.2));
    for (bi, position, _, stmt) in inserts.into_iter().rev() {
        let stmts = &mut body.blocks[bi].stmts;
        let position = position.min(stmts.len());
        stmts.insert(position, stmt);
    }
}

/// Whether a `gos_store_i128(object, offset, value)` writes into a closure's
/// environment, which takes a share of the stored carrier's payload of its
/// own; a store into any other object takes the operand's share with it.
fn stores_into_closure_env(args: &[Operand], body: &Body, tcx: &gossamer_types::TyCtxt) -> bool {
    let Some(Operand::Copy(object)) = args.first() else {
        return false;
    };
    object.projection.is_empty()
        && body
            .locals
            .get(object.local.0 as usize)
            .is_some_and(|decl| {
                matches!(
                    tcx.kind_of(decl.ty),
                    gossamer_types::TyKind::FnTrait(_)
                        | gossamer_types::TyKind::FnPtr(_)
                        | gossamer_types::TyKind::Closure { .. }
                )
            })
}
