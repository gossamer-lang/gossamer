//! Releases for reference-counted fields, and lazy iterator state.

use super::*;

/// Builds a `gos_rt_rc_retain` / `gos_rt_rc_release` call on one RC field of a
/// by-value aggregate local (`local.field_idx`).
pub(super) fn field_rc_call_stmt(
    name: &'static str,
    dest: Local,
    local: Local,
    field_path: &[u32],
    span: gossamer_lex::Span,
) -> Statement {
    Statement {
        kind: StatementKind::Assign {
            place: Place::local(dest),
            rvalue: Rvalue::CallIntrinsic {
                name,
                args: vec![Operand::Copy(Place {
                    local,
                    projection: field_path
                        .iter()
                        .map(|idx| crate::ir::Projection::Field(*idx))
                        .collect(),
                })],
            },
        },
        span,
        inlined: None,
    }
}

/// Appends a carrier field's arm kinds to the payload call `stmt` makes on it;
/// every other field kind's call takes the field alone.
pub(crate) fn push_carrier_kinds(stmt: &mut Statement, kind: FieldRcKind) {
    if let FieldRcKind::Carrier { ok, err } = kind
        && let StatementKind::Assign {
            rvalue: Rvalue::CallIntrinsic { args, .. },
            ..
        } = &mut stmt.kind
    {
        args.push(Operand::Const(ConstValue::Int(i128::from(ok))));
        args.push(Operand::Const(ConstValue::Int(i128::from(err))));
    }
}

pub(super) fn rc_call_stmt(
    name: &'static str,
    dest: Local,
    local: Local,
    span: gossamer_lex::Span,
) -> Statement {
    Statement {
        kind: StatementKind::Assign {
            place: Place::local(dest),
            rvalue: Rvalue::CallIntrinsic {
                name,
                args: vec![Operand::Copy(Place::local(local))],
            },
        },
        span,
        inlined: None,
    }
}

/// Deterministic reclamation for escaped value-aggregate heap copies.
///
/// The LLVM backend heap-copies a multi-slot struct that flows into a
/// `Some(..)`/`Ok(..)`/`Err(..)` payload (`gos_rt_rc_alloc_copy`, an RC
/// blob in the copy-blob provenance set). This pass gives every holder
/// of such a payload pointer exactly one share:
///
/// - an option-typed local (`{disc, payload}` by value) is a holder: it
///   retains after every initialisation except the `gos_rt_result_new`
///   mint itself and call destinations (the callee's return-copy mints
///   the caller's share), and releases before reassignment and at
///   return;
/// - a guarded slot of a stack aggregate is a holder: the aggregate
///   retains its children after every whole-local initialisation
///   (construction operands keep their own shares) and releases them
///   before reassignment, before a call-destination overwrite, and at
///   return;
/// - an option field store (`s.next = o`, directly or through a
///   reference) releases the slot's previous payload and retains the
///   new one in place;
/// - entry blocks zero the guarded slots and option locals so the first
///   release never reads stack garbage.
///
/// Every retain/release the runtime performs is gated on the copy-blob
/// provenance set, so pointers produced by anything other than
/// `gos_rt_rc_alloc_copy` (map gets, borrows, the Cranelift tier's
/// construction-allocated aggregates) are never touched: a missed entry
/// can only leak, never corrupt.
pub(crate) fn insert_aggr_copy_drops(
    body: &mut Body,
    tcx: &gossamer_types::TyCtxt,
    callees: &crate::opt::CalleeParams,
) {
    use gossamer_types::TyKind;
    let n_locals = body.locals.len();
    if n_locals == 0 {
        return;
    }
    let arity = body.arity as usize;

    // A guarded meta symbol with at least one (gate, disc, payload) entry.
    let walk_meta = |ty: gossamer_types::Ty| -> Option<String> {
        let sym = tcx.aggr_copy_meta(ty)?;
        let blob = tcx.rc_meta(sym)?;
        if blob.len() >= 2 && blob[1] > 0 {
            Some(sym.to_string())
        } else {
            None
        }
    };
    // A binding a payload view defines holds no share of the box it reads,
    // so it has no children of its own to give back.
    let mut payload_view = vec![false; n_locals];
    for stmt in body.blocks.iter().flat_map(|b| &b.stmts) {
        if let StatementKind::Assign {
            place,
            rvalue: Rvalue::CallIntrinsic { name, args },
        } = &stmt.kind
            && *name == "gos_enum_load"
            && super::is_payload_view(args)
            && place.projection.is_empty()
            && (place.local.0 as usize) < n_locals
        {
            payload_view[place.local.0 as usize] = true;
        }
    }
    // An element read in place names the container's storage, which keeps the
    // element's children, so the binding has none of its own either.
    for block in &body.blocks {
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            destination,
            ..
        } = &block.terminator
            && matches!(
                name.as_str(),
                "gos_rt_vec_get_ptr" | "gos_rt_vec_get_ptr_unchecked"
            )
            && destination.projection.is_empty()
            && (destination.local.0 as usize) < n_locals
        {
            payload_view[destination.local.0 as usize] = true;
        }
    }
    let lent = super::lent_slot_flags(body);
    for (i, is_lent) in lent.iter().enumerate() {
        if *is_lent {
            payload_view[i] = true;
        }
    }
    let guarded_locals: Vec<(Local, String)> = ((arity + 1)..n_locals)
        .filter(|&i| !body.locals[i].region && !payload_view[i])
        .filter_map(|i| {
            walk_meta(body.locals[i].ty).map(|sym| (Local(u32::try_from(i).unwrap_or(0)), sym))
        })
        .collect();
    // A by-value parameter whose counted-blob fields the body writes
    // (`st.user = user`) owns those fields from entry to return, as a written
    // aggregate parameter owns its other counted fields: the frame's copy of
    // the parameter shares the caller's children, so it takes a share of each
    // at entry and gives the current ones back at every return. A store then
    // releases a child the frame holds, never one only the caller does.
    let written_guarded_params: Vec<(Local, String)> = (1..=arity.min(n_locals.saturating_sub(1)))
        .filter(|&i| {
            !body.locals[i].region
                && !matches!(
                    tcx.kind_of(body.locals[i].ty),
                    gossamer_types::TyKind::Ref { .. }
                )
                && body.blocks.iter().flat_map(|b| &b.stmts).any(|stmt| {
                    matches!(&stmt.kind, StatementKind::Assign { place, .. }
                        if place.local.0 as usize == i
                            && !place.projection.is_empty()
                            && place
                                .projection
                                .iter()
                                .all(|p| matches!(p, crate::ir::Projection::Field(_))))
                })
        })
        .filter_map(|i| {
            walk_meta(body.locals[i].ty).map(|sym| (Local(u32::try_from(i).unwrap_or(0)), sym))
        })
        .collect();
    // The return slot participates in retains only: a return-copy mints
    // the caller's share (released by the caller), but the slot itself
    // is never released here.
    let retain_meta_of = |l: Local| -> Option<String> {
        let i = l.0 as usize;
        if i >= n_locals || body.locals[i].region || (1..=arity).contains(&i) {
            return None;
        }
        walk_meta(body.locals[i].ty)
    };

    // By-value Option/Result locals whose payload type registered a
    // copy-blob meta on either side.
    let is_guarded_option =
        |ty: gossamer_types::Ty| -> bool { super::is_option_slot_holder(tcx, ty) };
    // A runtime call answering its aggregate payload as a counted blob hands
    // the frame the only share of that blob, so the destination holds it the
    // way a carrier the frame built does.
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
    // A binding copied from such an answer names the same blob, so it holds a
    // share of its own the way the answer does.
    let mut changed = true;
    while changed {
        changed = false;
        for stmt in body.blocks.iter().flat_map(|b| &b.stmts) {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(src)),
            } = &stmt.kind
                && place.projection.is_empty()
                && src.projection.is_empty()
                && (place.local.0 as usize) < n_locals
                && (src.local.0 as usize) < n_locals
                && counted_answer[src.local.0 as usize]
                && !counted_answer[place.local.0 as usize]
                && body.locals[place.local.0 as usize].ty == body.locals[src.local.0 as usize].ty
            {
                counted_answer[place.local.0 as usize] = true;
                changed = true;
            }
        }
    }
    // A carrier a call answers as a view of what something else holds - an
    // element a sequence keeps, an upgrade's value its pinned handle keeps -
    // has no share of its payload, and neither has a copy of one.
    let mut lent_answer = vec![false; n_locals];
    for block in &body.blocks {
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            destination,
            ..
        } = &block.terminator
            && destination.projection.is_empty()
            && (destination.local.0 as usize) < n_locals
            && super::answers_borrowed_element(name)
            && !counted_answer[destination.local.0 as usize]
        {
            lent_answer[destination.local.0 as usize] = true;
        }
        // A capture read names the slot the closure's environment keeps.
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            destination,
            ..
        } = &block.terminator
            && name == "gos_load"
            && destination.projection.is_empty()
            && (destination.local.0 as usize) < n_locals
            && matches!(args.first(), Some(Operand::Copy(env))
                if env.projection.is_empty() && (1..=arity).contains(&(env.local.0 as usize)))
        {
            lent_answer[destination.local.0 as usize] = true;
        }
    }
    let mut changed = true;
    while changed {
        changed = false;
        for stmt in body.blocks.iter().flat_map(|b| &b.stmts) {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(src)),
            } = &stmt.kind
                && place.projection.is_empty()
                && src.projection.is_empty()
                && (place.local.0 as usize) < n_locals
                && (src.local.0 as usize) < n_locals
                && lent_answer[src.local.0 as usize]
                && !lent_answer[place.local.0 as usize]
                // A `mut` binding is a value of its own, never a view.
                && !body.locals[place.local.0 as usize].mutable
                && body.locals[place.local.0 as usize].ty == body.locals[src.local.0 as usize].ty
            {
                lent_answer[place.local.0 as usize] = true;
                changed = true;
            }
        }
    }
    // A view is a local every definition of which is a view: one also given
    // a value of its own owns what it holds. The views a call answers are
    // where every chain of copies starts.
    let mut answered = vec![false; n_locals];
    for block in &body.blocks {
        if let Terminator::Call { destination, .. } = &block.terminator
            && destination.projection.is_empty()
            && (destination.local.0 as usize) < n_locals
        {
            answered[destination.local.0 as usize] = true;
        }
    }
    loop {
        let mut changed = false;
        for stmt in body.blocks.iter().flat_map(|b| &b.stmts) {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            let i = place.local.0 as usize;
            if !place.projection.is_empty() || i >= n_locals || !lent_answer[i] || answered[i] {
                continue;
            }
            let from_view = matches!(rvalue, Rvalue::Use(Operand::Copy(src))
                if src.projection.is_empty()
                    && lent_answer.get(src.local.0 as usize).copied().unwrap_or(false));
            let empties = matches!(rvalue, Rvalue::Use(Operand::Const(_)));
            if !from_view && !empties {
                lent_answer[i] = false;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    // A copy of an element view read after its vector is written holds the
    // value it was given only with a share of its own.
    let call_dests: Vec<bool> = {
        let mut d = vec![false; n_locals];
        for block in &body.blocks {
            if let Terminator::Call { destination, .. } = &block.terminator
                && destination.projection.is_empty()
                && (destination.local.0 as usize) < n_locals
            {
                d[destination.local.0 as usize] = true;
            }
        }
        d
    };
    for (i, written) in super::views_written_before_read(body, tcx, callees, &lent_answer)
        .into_iter()
        .enumerate()
    {
        if written && !call_dests[i] {
            lent_answer[i] = false;
        }
    }
    // A by-value option parameter the body reassigns arrives holding the
    // caller's blob: it takes a share of that at entry and is an owner from
    // then on, so each overwrite and the return sweep give one back.
    let mut reassigned_param = vec![false; n_locals];
    for stmt in body.blocks.iter().flat_map(|b| &b.stmts) {
        if let StatementKind::Assign { place, .. } = &stmt.kind
            && place.projection.is_empty()
            && (1..=arity).contains(&(place.local.0 as usize))
            && place.local.0 as usize <= n_locals.saturating_sub(1)
            && !body.locals[place.local.0 as usize].region
            && is_guarded_option(body.locals[place.local.0 as usize].ty)
        {
            reassigned_param[place.local.0 as usize] = true;
        }
    }
    let option_holder = |l: Local| -> bool {
        let i = l.0 as usize;
        (i > arity || reassigned_param.get(i).copied().unwrap_or(false))
            && i < n_locals
            && !body.locals[i].region
            && !lent_answer[i]
            && !lent[i]
            && (is_guarded_option(body.locals[i].ty) || counted_answer[i])
    };
    // `result_new` destinations whose payload type carries a copy-blob
    // meta are guarded option holders even when the typer left the
    // destination's type unresolved (`Ok(S { .. })` through a `Var`
    // temp): without the classification, the temp's sweep release is
    // never emitted and the payload blob leaves the function one count
    // high - pinned in the collector buffer, one leak per call.
    let mut mint_holders = vec![false; n_locals];
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign { place, rvalue } = &stmt.kind
                && place.projection.is_empty()
                && (place.local.0 as usize) < n_locals
                && let Rvalue::CallIntrinsic { name, args } = rvalue
                && (*name == "gos_rt_result_new" || *name == "gos_rt_result_new_f64")
                && let Some(Operand::Copy(pp)) = args.get(1)
                && pp.projection.is_empty()
                && (pp.local.0 as usize) < n_locals
                // A copy meta registered on a container type describes its
                // elements, not a blob the carrier owns: only an aggregate
                // kept in a counted copy is one.
                && super::has_counted_blob_meta(tcx, body.locals[pp.local.0 as usize].ty)
            {
                mint_holders[place.local.0 as usize] = true;
            }
        }
    }
    if std::env::var_os("GOS_DEBUG_HOLDERS").is_some() {
        for i in (arity + 1)..n_locals {
            if is_guarded_option(body.locals[i].ty) || mint_holders[i] || counted_answer[i] {
                eprintln!(
                    "holder {} _{} {:?} payload={:?} counted_node={} guarded={} mint={} counted={}",
                    body.name,
                    i,
                    tcx.kind_of(body.locals[i].ty),
                    match tcx.kind_of(body.locals[i].ty) {
                        gossamer_types::TyKind::Adt { substs, .. } =>
                            substs.types().first().map(|t| (
                                tcx.kind_of(*t).clone(),
                                tcx.is_counted_node(*t),
                                tcx.elem_is_addressed_aggregate(*t),
                                tcx.aggr_copy_meta(*t).map(|m| m.to_string())
                            )),
                        _ => None,
                    },
                    0,
                    is_guarded_option(body.locals[i].ty),
                    mint_holders[i],
                    counted_answer[i]
                );
            }
        }
    }
    let option_holders: Vec<Local> = (1..n_locals)
        .filter(|&i| {
            (i > arity || reassigned_param[i])
                && !body.locals[i].region
                && !lent_answer[i]
                && !lent[i]
                && (is_guarded_option(body.locals[i].ty) || mint_holders[i] || counted_answer[i])
        })
        .map(|i| Local(u32::try_from(i).unwrap_or(0)))
        .collect();

    // A field store whose base resolves (through references) to a type
    // with a guarded meta, assigning an option-typed value: the slot's
    // old payload is released and the new one retained in place.
    let peel_ref = |mut ty: gossamer_types::Ty| -> gossamer_types::Ty {
        while let TyKind::Ref { inner, .. } = tcx.kind_of(ty) {
            ty = *inner;
        }
        ty
    };
    // The type a chain of field projections reaches, seeing through a
    // reference at each step. `None` when the path leaves the layout this
    // walk understands.
    let projected_field_ty = |base: gossamer_types::Ty,
                              projection: &[crate::ir::Projection]|
     -> Option<gossamer_types::Ty> {
        let mut ty = peel_ref(base);
        for step in projection {
            let next = match step {
                crate::ir::Projection::Field(idx) => match tcx.kind_of(ty) {
                    TyKind::Adt { def, substs } => tcx
                        .adt_field_tys(*def, substs)
                        .and_then(|tys| tys.get(*idx as usize).copied()),
                    TyKind::Tuple(elems) => elems.get(*idx as usize).copied(),
                    TyKind::Array { elem, len } if (*idx as usize) < len.to_usize() => Some(*elem),
                    _ => None,
                },
                crate::ir::Projection::Index(_) => match tcx.kind_of(ty) {
                    TyKind::Array { elem, .. } | TyKind::Vec(elem) | TyKind::Slice(elem) => {
                        Some(*elem)
                    }
                    _ => None,
                },
                crate::ir::Projection::Deref
                | crate::ir::Projection::Downcast(_)
                | crate::ir::Projection::Discriminant => None,
            }?;
            ty = peel_ref(next);
        }
        Some(ty)
    };
    // The by-value `{disc, payload}` carrier itself, whatever it holds. The
    // slot helpers read the payload word beside the discriminant, so the
    // address handed to one has to name a two-word carrier and nothing else:
    // pointed at a single-word field they would read the field beside it.
    let is_option_slot_ty = |ty: gossamer_types::Ty| -> bool {
        matches!(
            tcx.kind_of(peel_ref(ty)),
            TyKind::Adt { def, .. } if def.local == u32::MAX || def.local == u32::MAX - 1
        )
    };
    // A store through `&mut Option<T>` reaches the caller's carrier: the
    // slot it names takes a share of the payload exactly as an aggregate's
    // own carrier field does.
    let is_carrier_deref_store = |place: &Place, rvalue: &Rvalue| -> bool {
        if place.projection.as_slice() != [crate::ir::Projection::Deref] {
            return false;
        }
        let i = place.local.0 as usize;
        if i >= n_locals {
            return false;
        }
        let TyKind::Ref { inner, .. } = tcx.kind_of(body.locals[i].ty) else {
            return false;
        };
        is_option_slot_ty(*inner) && !matches!(rvalue, Rvalue::Use(Operand::Const(_)))
    };
    let is_option_field_store = |place: &Place, rvalue: &Rvalue| -> bool {
        if is_carrier_deref_store(place, rvalue) {
            return true;
        }
        if place.projection.is_empty()
            || !place.projection.iter().all(|p| {
                matches!(
                    p,
                    crate::ir::Projection::Field(_) | crate::ir::Projection::Index(_)
                )
            })
        {
            return false;
        }
        let i = place.local.0 as usize;
        if i >= n_locals {
            return false;
        }
        // The destination has to be the carrier itself. A store into any
        // other field or element of the same aggregate is an ordinary write.
        let Some(slot_ty) = projected_field_ty(body.locals[i].ty, &place.projection) else {
            return false;
        };
        if !is_option_slot_ty(slot_ty) {
            return false;
        }
        // An element of a sequence of carriers takes its own share the way
        // an aggregate's carrier field does: the sequence owns what it
        // holds, so the temporary the store copied from is free to release
        // its own on the next overwrite and at the return sweep.
        if walk_meta(peel_ref(body.locals[i].ty)).is_none() && !is_guarded_option(slot_ty) {
            return false;
        }
        match rvalue {
            Rvalue::Use(Operand::Copy(src)) if src.projection.is_empty() => {
                option_holder(src.local) || is_guarded_option(body.locals[src.local.0 as usize].ty)
            }
            Rvalue::Use(_) | Rvalue::CallIntrinsic { .. } => {
                // Any other store into a carrier slot replaces whatever it
                // held, so the old payload is released and the new one
                // retained; a payload outside the copy-blob set no-ops.
                true
            }
            _ => false,
        }
    };

    // A store into a field (or element) of an aggregate whose own type
    // carries guarded children: the meta naming them. A carrier slot is the
    // option-slot store's, and a field of a region local is never counted.
    let guarded_field_meta = |place: &Place| -> Option<String> {
        let i = place.local.0 as usize;
        if place.projection.is_empty() || i >= n_locals || body.locals[i].region {
            return None;
        }
        let steps = match place.projection.first() {
            Some(crate::ir::Projection::Deref) => &place.projection[1..],
            _ => &place.projection[..],
        };
        // With no steps left, `*p = value` replaces the whole aggregate.
        if !steps.iter().all(|p| {
            matches!(
                p,
                crate::ir::Projection::Field(_) | crate::ir::Projection::Index(_)
            )
        }) {
            return None;
        }
        let slot_ty = projected_field_ty(body.locals[i].ty, steps)?;
        if is_option_slot_ty(slot_ty) {
            return None;
        }
        walk_meta(peel_ref(slot_ty))
    };

    // Copy-backs of a `&mut` argument's slot into the local it was taken
    // from, `L = *R` or `T = *R; L = T`, where `R` is `&mut L`.
    let copies_back: std::collections::HashSet<(usize, usize)> = {
        let mut referents: std::collections::HashMap<Local, Local> =
            std::collections::HashMap::new();
        let mut loaded_from: std::collections::HashMap<Local, Local> =
            std::collections::HashMap::new();
        for stmt in body.blocks.iter().flat_map(|b| &b.stmts) {
            if let StatementKind::Assign { place, rvalue } = &stmt.kind
                && place.projection.is_empty()
            {
                match rvalue {
                    Rvalue::Ref {
                        place: referent,
                        mutable: true,
                    } if referent.projection.is_empty() => {
                        referents.insert(place.local, referent.local);
                    }
                    Rvalue::Use(Operand::Copy(src))
                        if matches!(src.projection.as_slice(), [crate::ir::Projection::Deref]) =>
                    {
                        loaded_from.insert(place.local, src.local);
                    }
                    _ => {}
                }
            }
        }
        let mut out = std::collections::HashSet::new();
        for (bi, block) in body.blocks.iter().enumerate() {
            for (si, stmt) in block.stmts.iter().enumerate() {
                let StatementKind::Assign {
                    place,
                    rvalue: Rvalue::Use(Operand::Copy(src)),
                } = &stmt.kind
                else {
                    continue;
                };
                if !place.projection.is_empty() {
                    continue;
                }
                let reference = match src.projection.as_slice() {
                    [crate::ir::Projection::Deref] => Some(src.local),
                    [] => loaded_from.get(&src.local).copied(),
                    _ => None,
                };
                if reference.and_then(|r| referents.get(&r)) == Some(&place.local) {
                    out.insert((bi, si));
                }
            }
        }
        out
    };
    let mut gaps: Vec<Vec<Vec<Statement>>> = body
        .blocks
        .iter()
        .map(|b| vec![Vec::new(); b.stmts.len() + 1])
        .collect();
    let mut next_unit = body.locals.len();
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    let mut extra_locals = 0usize;
    let call_stmt = |name: &'static str,
                     args: Vec<Operand>,
                     span: gossamer_lex::Span,
                     next_unit: &mut usize,
                     extra: &mut usize|
     -> Statement {
        let dest = Local(u32::try_from(*next_unit).expect("local overflow"));
        *next_unit += 1;
        *extra += 1;
        Statement {
            kind: StatementKind::Assign {
                place: Place::local(dest),
                rvalue: Rvalue::CallIntrinsic { name, args },
            },
            span,
            inlined: None,
        }
    };
    let walk_args = |l: Local, sym: &str| -> Vec<Operand> {
        vec![
            Operand::Copy(Place::local(l)),
            Operand::Const(ConstValue::Str(sym.to_string())),
        ]
    };

    // The entry block opens with the zero stores that initialise each owned
    // slot of a fresh local. Nothing was stored there before them, so they
    // replace nothing: the slot's old words are uninitialised stack.
    let entry_initialisers = body.blocks.first().map_or(0, |entry| {
        entry
            .stmts
            .iter()
            .take_while(|stmt| {
                matches!(
                    &stmt.kind,
                    StatementKind::Assign {
                        place,
                        rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                    } if place.local != Local::RETURN
                        && (place.local.0 as usize) > arity
                        && place
                            .projection
                            .iter()
                            .all(|p| matches!(p, crate::ir::Projection::Field(_)))
                )
            })
            .count()
    });

    for (bi, block) in body.blocks.iter().enumerate() {
        let len = block.stmts.len();
        let span = block.span;
        for (si, stmt) in block.stmts.iter().enumerate() {
            // A static cell outlives the frame, so it takes its own share of
            // a stored carrier's payload blob, as a container store does; the
            // frame's holder is still released by its own cleanup.
            if let StatementKind::StaticStore {
                target,
                value: Operand::Copy(p),
            } = &stmt.kind
                && p.projection.is_empty()
                && super::is_option_slot_holder(tcx, target.ty)
            {
                gaps[bi][si + 1].push(call_stmt(
                    "gos_rt_option_slot_retain",
                    vec![Operand::Copy(p.clone())],
                    span,
                    &mut next_unit,
                    &mut extra_locals,
                ));
                continue;
            }
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            if bi == 0 && si < entry_initialisers {
                continue;
            }
            if place.projection.is_empty() {
                // Whole-local (re)initialisation of a guarded aggregate:
                // release the previous children, retain the new ones.
                if let Some((_, sym)) = guarded_locals.iter().find(|(l, _)| *l == place.local) {
                    gaps[bi][si].push(call_stmt(
                        "gos_rt_aggr_release_children",
                        walk_args(place.local, sym),
                        span,
                        &mut next_unit,
                        &mut extra_locals,
                    ));
                }
                // A boxed payload read copies the box's words with a share of
                // each counted field already, a view with none to take.
                let payload_read = matches!(rvalue,
                    Rvalue::CallIntrinsic { name, .. } if *name == "gos_enum_load");
                if let Some(sym) = retain_meta_of(place.local)
                    && !matches!(rvalue, Rvalue::Use(Operand::Const(_)))
                    && !payload_read
                    && !payload_view[place.local.0 as usize]
                {
                    gaps[bi][si + 1].push(call_stmt(
                        "gos_rt_aggr_retain_children",
                        walk_args(place.local, &sym),
                        span,
                        &mut next_unit,
                        &mut extra_locals,
                    ));
                }
                // Whole-local (re)initialisation of an option holder.
                if option_holder(place.local) && copies_back.contains(&(bi, si)) {
                    // A copy-back after a call through `&mut` hands the value
                    // the callee left in the slot back to its local. The
                    // callee already gave back what the local held, and the
                    // slot's share becomes the local's, so neither the old
                    // value nor the new one changes count.
                } else if option_holder(place.local) || place.local == Local::RETURN {
                    let holder_ty_ok = if place.local == Local::RETURN {
                        is_guarded_option(body.locals[0].ty)
                    } else {
                        true
                    };
                    if holder_ty_ok {
                        if option_holder(place.local) {
                            gaps[bi][si].push(call_stmt(
                                "gos_rt_option_slot_release",
                                vec![Operand::Copy(Place::local(place.local))],
                                span,
                                &mut next_unit,
                                &mut extra_locals,
                            ));
                        }
                        let is_mint = matches!(
                            rvalue,
                            Rvalue::CallIntrinsic { name, .. }
                                if *name == "gos_rt_result_new"
                                    || *name == "gos_rt_result_new_f64"
                        );
                        let is_const = matches!(rvalue, Rvalue::Use(Operand::Const(_)));
                        if !is_mint && !is_const {
                            gaps[bi][si + 1].push(call_stmt(
                                "gos_rt_option_slot_retain",
                                vec![Operand::Copy(Place::local(place.local))],
                                span,
                                &mut next_unit,
                                &mut extra_locals,
                            ));
                        }
                    }
                }
            } else if is_option_field_store(place, rvalue) {
                // Overwriting an owning option slot in place: release the
                // old payload, store, retain the new one. The helpers read
                // the payload word beside the discriminant, so they take the
                // slot's address: a reference already is that address, while
                // a field names it through the aggregate.
                let slot = if place.projection.as_slice() == [crate::ir::Projection::Deref] {
                    Place::local(place.local)
                } else {
                    place.clone()
                };
                gaps[bi][si].push(call_stmt(
                    "gos_rt_option_slot_release",
                    vec![Operand::Copy(slot.clone())],
                    span,
                    &mut next_unit,
                    &mut extra_locals,
                ));
                gaps[bi][si + 1].push(call_stmt(
                    "gos_rt_option_slot_retain",
                    vec![Operand::Copy(slot)],
                    span,
                    &mut next_unit,
                    &mut extra_locals,
                ));
            } else if let Some(sym) = guarded_field_meta(place) {
                // Overwriting an aggregate field whose layout holds guarded
                // children (a carrier's payload blob below it): the field
                // gives the old children back before the store and takes a
                // share of the new ones after it, as a whole guarded local
                // does. The source keeps its own shares for its own release.
                gaps[bi][si].push(call_stmt(
                    "gos_rt_aggr_release_children",
                    vec![
                        Operand::Copy(place.clone()),
                        Operand::Const(ConstValue::Str(sym.clone())),
                    ],
                    span,
                    &mut next_unit,
                    &mut extra_locals,
                ));
                let payload_read = matches!(rvalue,
                    Rvalue::CallIntrinsic { name, .. } if *name == "gos_enum_load");
                if !matches!(rvalue, Rvalue::Use(Operand::Const(_))) && !payload_read {
                    gaps[bi][si + 1].push(call_stmt(
                        "gos_rt_aggr_retain_children",
                        vec![
                            Operand::Copy(place.clone()),
                            Operand::Const(ConstValue::Str(sym)),
                        ],
                        span,
                        &mut next_unit,
                        &mut extra_locals,
                    ));
                }
            }
        }
        // A container store takes its own share of the carrier's payload:
        // the element lives as long as the container, while the local the
        // value came from is still released on its next overwrite and by
        // the return sweep. `xs[i] = v` also drops what the element held.
        // A by-value parameter is lent, so the caller keeps its share and the
        // container takes one of its own exactly as from a local.
        // A push onto, or an insert into, a vector whose slot layout owns the
        // carrier's payload takes the vector's share itself.
        let push_takes_share = |name: &str, args: &[Operand]| {
            let Some(Operand::Copy(recv)) = args.first() else {
                return false;
            };
            if !recv.projection.is_empty() || (recv.local.0 as usize) >= n_locals {
                return false;
            }
            let store = super::pointee_of(tcx, body.locals[recv.local.0 as usize].ty);
            let elem = match tcx.kind_of(store) {
                gossamer_types::TyKind::Vec(elem)
                    if is_element_push(name) && name.starts_with("gos_rt_vec_push")
                        || name.starts_with("gos_rt_vec_insert") =>
                {
                    Some(*elem)
                }
                gossamer_types::TyKind::Adt { substs, .. }
                    if name.starts_with("gos_rt_deque_push")
                        && super::slots::handle_container(tcx, store)
                            == Some(HandleContainer::Deque) =>
                {
                    substs.types().first().copied()
                }
                _ => None,
            };
            elem.is_some_and(|elem| super::slots::owned_slot_children(tcx, elem).is_some())
        };
        // A map whose values are blobs, or a channel, stores a boxed copy of
        // the carrier, and the box takes its own share of the payload.
        let boxes_its_values = |name: &str, args: &[Operand]| {
            super::param_reads::is_channel_send(name)
                || (name.starts_with("gos_rt_map_insert")
                    || name.starts_with("gos_rt_map_or_insert"))
                    && matches!(args.first(), Some(Operand::Copy(recv))
                    if recv.projection.is_empty()
                        && (recv.local.0 as usize) < n_locals
                        && matches!(
                            tcx.kind_of(pointee_of(tcx, body.locals[recv.local.0 as usize].ty)),
                            gossamer_types::TyKind::HashMap { value, .. }
                                if super::slots::map_value_owner_marker(tcx, *value)
                                    == Some("gos_rt_map_set_blob_values")
                        ))
        };
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            ..
        } = &block.terminator
            && is_consuming_call(name)
            && !push_takes_share(name, args)
            && !boxes_its_values(name, args)
        {
            for arg in args.iter().skip(first_consumed_arg(name)) {
                let Operand::Copy(p) = arg else { continue };
                // A parameter, or an element read from another vector, still
                // belongs to its owner, so the stored copy needs a reference.
                let borrowed = (p.local.0 as usize) < n_locals
                    && !body.locals[p.local.0 as usize].region
                    && is_guarded_option(body.locals[p.local.0 as usize].ty)
                    && ((1..=arity).contains(&(p.local.0 as usize))
                        || reads_borrowed_element(body, p.local));
                if !p.projection.is_empty() || !(option_holder(p.local) || borrowed) {
                    continue;
                }
                if name.starts_with("gos_rt_vec_set")
                    && let Some(Operand::Copy(recv)) = args.first()
                    && let Some(Operand::Copy(index)) = args.get(1)
                    && recv.projection.is_empty()
                    && index.projection.is_empty()
                    && p.local != index.local
                {
                    let element = Place {
                        local: recv.local,
                        projection: vec![crate::ir::Projection::Index(index.local)].into(),
                    };
                    gaps[bi][len].push(call_stmt(
                        "gos_rt_option_slot_release",
                        vec![Operand::Copy(element)],
                        span,
                        &mut next_unit,
                        &mut extra_locals,
                    ));
                }
                gaps[bi][len].push(call_stmt(
                    "gos_rt_option_slot_retain",
                    vec![Operand::Copy(Place::local(p.local))],
                    span,
                    &mut next_unit,
                    &mut extra_locals,
                ));
            }
        }
        // An aggregate-keyed insert consumes its key: the runtime gives back
        // the share each counted slot of the key holds, so the key takes a
        // share of each just before, and keeps its own for its death.
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            ..
        } = &block.terminator
            && super::param_reads::consumes_aggregate_key(name)
            && let Some(Operand::Copy(key)) = args.get(1)
            && key.projection.is_empty()
            && let Some((_, sym)) = guarded_locals.iter().find(|(l, _)| *l == key.local)
        {
            gaps[bi][len].push(call_stmt(
                "gos_rt_aggr_retain_children",
                walk_args(key.local, sym),
                span,
                &mut next_unit,
                &mut extra_locals,
            ));
        }
        // A call destination is minted by the callee: release the old
        // value, never retain the new one.
        if let Terminator::Call { destination, .. } = &block.terminator
            && destination.projection.is_empty()
        {
            if let Some((_, sym)) = guarded_locals.iter().find(|(l, _)| *l == destination.local) {
                gaps[bi][len].push(call_stmt(
                    "gos_rt_aggr_release_children",
                    walk_args(destination.local, sym),
                    span,
                    &mut next_unit,
                    &mut extra_locals,
                ));
            }
            if option_holder(destination.local) {
                gaps[bi][len].push(call_stmt(
                    "gos_rt_option_slot_release",
                    vec![Operand::Copy(Place::local(destination.local))],
                    span,
                    &mut next_unit,
                    &mut extra_locals,
                ));
            }
        }
        // A word load copies an aggregate the addressed storage keeps - a
        // closure's captured value, a container's slot - so the destination,
        // which gives its children back at its death, takes its own shares
        // once the load has answered.
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            destination,
            target: Some(target),
            ..
        } = &block.terminator
            && name == "gos_load"
            && destination.projection.is_empty()
            && let Some((_, sym)) = guarded_locals.iter().find(|(l, _)| *l == destination.local)
            && let Some(head) = gaps.get_mut(target.0 as usize).and_then(|g| g.first_mut())
        {
            head.insert(
                0,
                call_stmt(
                    "gos_rt_aggr_retain_children",
                    walk_args(destination.local, sym),
                    span,
                    &mut next_unit,
                    &mut extra_locals,
                ),
            );
        }
        // `unwrap` copies out the words of a payload its carrier keeps, and the
        // carrier gives those words' children back when it is released, so a
        // destination that releases children of its own takes its shares once
        // the call has answered. A carrier this frame releases is a holder; a
        // carrier parameter is released by the caller.
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            destination,
            target: Some(target),
            ..
        } = &block.terminator
            && matches!(
                name.as_str(),
                "gos_rt_result_unwrap" | "gos_rt_option_unwrap"
            )
            && destination.projection.is_empty()
            && let Some(Operand::Copy(carrier)) = args.first()
            && carrier.projection.is_empty()
            && (carrier.local.0 as usize) < n_locals
            && (option_holder(carrier.local)
                || ((1..=arity).contains(&(carrier.local.0 as usize))
                    && is_guarded_option(body.locals[carrier.local.0 as usize].ty)))
            && let Some(sym) = retain_meta_of(destination.local)
            && let Some(head) = gaps.get_mut(target.0 as usize).and_then(|g| g.first_mut())
        {
            head.insert(
                0,
                call_stmt(
                    "gos_rt_aggr_retain_children",
                    walk_args(destination.local, &sym),
                    span,
                    &mut next_unit,
                    &mut extra_locals,
                ),
            );
        }
        // A carrier read out of a box, or out of a container's own element,
        // points at words the box or the container still owns, so the destination
        // adds a reference right after the call. A map read with a fallback does
        // the same: the value belongs to the map or to the frame. The retain
        // comes first in the block, since a release there may free those words.
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            destination,
            target: Some(target),
            ..
        } = &block.terminator
            && destination.projection.is_empty()
            && option_holder(destination.local)
            && (reads_boxed_carrier(name)
                || name.starts_with("gos_rt_map_get_or")
                || (answers_borrowed_element(name)
                    && !answers_counted_blob(name, destination.local, body, tcx)))
            && let Some(head) = gaps.get_mut(target.0 as usize).and_then(|g| g.first_mut())
        {
            head.insert(
                0,
                call_stmt(
                    "gos_rt_option_slot_retain",
                    vec![Operand::Copy(Place::local(destination.local))],
                    span,
                    &mut next_unit,
                    &mut extra_locals,
                ),
            );
        }
        // A combinator that answers its receiver's `Ok` / `Some` payload as it
        // is leaves that one blob named by two holders, each of which gives a
        // share back at its death, so the second holder takes a share of its
        // own. A receiver lent from a place this frame does not own (a field
        // read through a `Frozen`) gives nothing back, and the answer still
        // does, so it takes the same share. When the answer can instead be a
        // payload a closure built, the share is taken on the receiver before
        // the call, where it names the receiver's payload only.
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            destination,
            target: Some(target),
            ..
        } = &block.terminator
            && destination.projection.is_empty()
            && option_holder(destination.local)
            && let Some((receivers, after)) = passthrough_receivers(name)
            && receivers.iter().all(|&at| {
                matches!(args.get(at), Some(Operand::Copy(carrier))
                    if carrier.projection.is_empty()
                        && (carrier.local.0 as usize) < n_locals
                        && (option_holder(carrier.local)
                            || lent[carrier.local.0 as usize]
                            || ((1..=arity).contains(&(carrier.local.0 as usize))
                                && is_guarded_option(body.locals[carrier.local.0 as usize].ty))))
            })
        {
            if after {
                if let Some(head) = gaps.get_mut(target.0 as usize).and_then(|g| g.first_mut()) {
                    head.insert(
                        0,
                        call_stmt(
                            "gos_rt_option_slot_retain_ok",
                            vec![Operand::Copy(Place::local(destination.local))],
                            span,
                            &mut next_unit,
                            &mut extra_locals,
                        ),
                    );
                }
            } else if let Some(Operand::Copy(carrier)) =
                receivers.first().and_then(|&at| args.get(at))
            {
                gaps[bi][len].push(call_stmt(
                    "gos_rt_option_slot_retain_ok",
                    vec![Operand::Copy(Place::local(carrier.local))],
                    span,
                    &mut next_unit,
                    &mut extra_locals,
                ));
            }
        }
        // A combinator that answers an `Err` receiver unchanged leaves its
        // error blob named by the receiver and the answer, each of which
        // gives a share back. The answer for an `Ok` receiver is what the
        // closure built, so the share is taken on the receiver before the
        // call, where it reaches only an `Err` one.
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            destination,
            ..
        } = &block.terminator
            && destination.projection.is_empty()
            && option_holder(destination.local)
            && let Some(receivers) = super::copies::err_passthrough_receivers(name)
        {
            for &at in receivers {
                if let Some(Operand::Copy(carrier)) = args.get(at)
                    && carrier.projection.is_empty()
                    && (carrier.local.0 as usize) < n_locals
                    && (option_holder(carrier.local)
                        || lent[carrier.local.0 as usize]
                        || ((1..=arity).contains(&(carrier.local.0 as usize))
                            && is_guarded_option(body.locals[carrier.local.0 as usize].ty)))
                {
                    gaps[bi][len].push(call_stmt(
                        "gos_rt_option_slot_retain_err",
                        vec![Operand::Copy(Place::local(carrier.local))],
                        span,
                        &mut next_unit,
                        &mut extra_locals,
                    ));
                }
            }
        }
        if matches!(block.terminator, Terminator::Return) {
            for (l, sym) in guarded_locals.iter().chain(written_guarded_params.iter()) {
                gaps[bi][len].push(call_stmt(
                    "gos_rt_aggr_release_children",
                    walk_args(*l, sym),
                    span,
                    &mut next_unit,
                    &mut extra_locals,
                ));
            }
            for l in &option_holders {
                gaps[bi][len].push(call_stmt(
                    "gos_rt_option_slot_release",
                    vec![Operand::Copy(Place::local(*l))],
                    span,
                    &mut next_unit,
                    &mut extra_locals,
                ));
            }
        }
    }

    if let Some(entry) = gaps.first_mut().and_then(|block| block.first_mut()) {
        let span = body
            .blocks
            .first()
            .map_or_else(Default::default, |b| b.span);
        for (l, sym) in &written_guarded_params {
            entry.push(call_stmt(
                "gos_rt_aggr_retain_children",
                walk_args(*l, sym),
                span,
                &mut next_unit,
                &mut extra_locals,
            ));
        }
    }
    if extra_locals == 0 && guarded_locals.is_empty() && option_holders.is_empty() {
        return;
    }

    // Entry-block zeroing: guarded slots via the runtime walk, option
    // holders via a plain zero store (both {disc, payload} words).
    let mut entry_inits: Vec<Statement> = Vec::new();
    if let Some(first) = body.blocks.first() {
        let span = first.span;
        for (l, sym) in &guarded_locals {
            entry_inits.push(call_stmt(
                "gos_rt_aggr_zero_guarded",
                walk_args(*l, sym),
                span,
                &mut next_unit,
                &mut extra_locals,
            ));
        }
        for l in &option_holders {
            if reassigned_param[l.0 as usize] {
                entry_inits.push(call_stmt(
                    "gos_rt_option_slot_retain",
                    vec![Operand::Copy(Place::local(*l))],
                    span,
                    &mut next_unit,
                    &mut extra_locals,
                ));
                continue;
            }
            entry_inits.push(Statement {
                kind: StatementKind::Assign {
                    place: Place::local(*l),
                    rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                },
                span,
                inlined: None,
            });
        }
    }

    for _ in 0..extra_locals {
        body.locals.push(LocalDecl {
            ty: unit_ty,
            debug_name: None,
            mutable: false,
            region: false,
        });
    }

    let n_blocks = body.blocks.len();
    for bi in 0..n_blocks {
        let orig: Vec<Statement> = std::mem::take(&mut body.blocks[bi].stmts);
        let block_gaps = std::mem::take(&mut gaps[bi]);
        let mut new_stmts: Vec<Statement> = Vec::with_capacity(orig.len() + 4);
        if bi == 0 {
            new_stmts.append(&mut entry_inits);
        }
        let mut orig_iter = orig.into_iter();
        for g in 0..block_gaps.len() {
            new_stmts.extend(block_gaps[g].iter().cloned());
            if let Some(stmt) = orig_iter.next() {
                new_stmts.push(stmt);
            }
        }
        body.blocks[bi].stmts = new_stmts;
    }
}

/// Whether `local` is only set by calls that return an element a container
/// still owns.
fn reads_borrowed_element(body: &Body, local: Local) -> bool {
    let mut definitions = body
        .blocks
        .iter()
        .filter_map(|block| match &block.terminator {
            Terminator::Call {
                callee,
                destination,
                ..
            } if destination.local == local && destination.projection.is_empty() => Some(callee),
            _ => None,
        })
        .peekable();
    definitions.peek().is_some()
        && definitions.all(|callee| {
            matches!(callee, Operand::Const(ConstValue::Str(name))
                if super::answers_borrowed_element(name))
        })
}
