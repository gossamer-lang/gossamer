//! Which parameters and fields a body only reads, and table value copies.

use super::*;

/// True when the body only READS a by-value aggregate parameter: nothing
/// writes its slots, its words are never copied out whole, and no value read
/// out of it reaches a call, container, reference, or global that keeps it
/// past the call.
///
/// Such a parameter needs no share of its own. The caller holds every field
/// for the whole call, so the frame's entry retain and its return release
/// cancel, and eliding the pair is what keeps a read-only accessor on a
/// `Map`-carrying struct proportional to the work it does: a `GosMap` has no
/// reference count, so its retain copies the entire table.
///
/// Handing the parameter whole to another Gossamer function is such a read:
/// the callee books its own share if it needs one, so a nested by-value `self`
/// costs the lookups it performs rather than a copy of the table they read.
///
/// `rc_fields` names the parameter's heap-managed field paths, and only a
/// place that can reach one of them is judged at all: a scalar field owns
/// nothing, so putting one in a tuple, a struct literal, or a container says
/// nothing about who owns the table beside it.
///
/// Conservative by construction - every use the walk does not recognise as a
/// plain read answers `false`, and the parameter keeps its own share.
pub(super) fn param_fields_only_read(
    body: &Body,
    p: Local,
    rc_fields: &AggFieldPaths,
    callees: &crate::opt::CalleeParams,
    tcx: &gossamer_types::TyCtxt,
) -> bool {
    use crate::ir::{Operand, Projection, Rvalue, StatementKind, Terminator};

    // True when a place rooted in `p` can reach one of its heap-managed
    // fields: the whole parameter can, a projection can when it lies on the
    // path to such a field or runs through one, and a projection this walk
    // cannot read as a field path is assumed to. A projection that reaches
    // only scalar slots carries nothing the frame could have to own, so the
    // uses below judge it as they judge an unrelated local.
    let reaches_rc_field = |projection: &[Projection]| {
        let mut path = Vec::with_capacity(projection.len());
        for step in projection {
            match step {
                Projection::Field(f) => path.push(*f),
                Projection::Discriminant => return false,
                _ => return true,
            }
        }
        rc_fields.iter().any(|(field, _)| {
            field.starts_with(path.as_slice()) || path.starts_with(field.as_slice())
        })
    };
    // A place rooted in `p` whose value shares one of its heap fields.
    let touches_rc = |pl: &crate::ir::Place| pl.local == p && reaches_rc_field(&pl.projection);

    // Locals holding a heap-managed value read out of `p`'s slots, through
    // bare copies. Whatever they reach, the parameter's field reaches.
    let mut carries: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut changed = true;
    while changed {
        changed = false;
        for block in &body.blocks {
            for stmt in &block.stmts {
                let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                    continue;
                };
                if !place.projection.is_empty() {
                    continue;
                }
                let Rvalue::Use(Operand::Copy(src)) = rvalue else {
                    continue;
                };
                let carried = if src.local == p {
                    !src.projection.is_empty() && reaches_rc_field(&src.projection)
                } else {
                    src.projection.is_empty() && carries.contains(&src.local.0)
                };
                if carried && carries.insert(place.local.0) {
                    changed = true;
                }
            }
        }
    }

    // Any read of one of the parameter's heap fields, or of a local carrying
    // one.
    let reads = |op: &Operand| match op {
        Operand::Copy(pl) => touches_rc(pl) || carries.contains(&pl.local.0),
        _ => false,
    };
    // The parameter's words copied out whole: the copy names the same heap
    // values under a second owner, and every sharing rule downstream keys on
    // one, so the frame must own what it hands over.
    let copies_whole =
        |op: &Operand| matches!(op, Operand::Copy(pl) if pl.local == p && pl.projection.is_empty());
    // The signature of a call through a function value: a closure or a named
    // function held in a local, called as an `Fn` or a function pointer. Its
    // body is Gossamer code, which books its own share of what it keeps, as a
    // named callee's does.
    let value_signature = |callee: &Operand| match callee {
        Operand::Copy(pl) if pl.projection.is_empty() => {
            match tcx.kind(body.locals[pl.local.0 as usize].ty) {
                Some(gossamer_types::TyKind::FnTrait(sig) | gossamer_types::TyKind::FnPtr(sig)) => {
                    Some(sig.clone())
                }
                _ => None,
            }
        }
        _ => None,
    };
    // A call that keeps what it is handed, or one whose callee this walk
    // cannot name.
    let keeps_args = |callee: &Operand| match callee {
        Operand::Const(ConstValue::Str(name)) => {
            is_consuming_call(name) || stores_aggregate_by_pointer(name)
        }
        Operand::FnRef { .. } => false,
        _ => value_signature(callee).is_none(),
    };
    // A Gossamer callee, as opposed to a runtime symbol. Its own drop pass
    // books whatever share its by-value aggregate parameter needs, into
    // parameter storage that is its frame's rather than the argument's, so
    // handing the whole parameter to one transfers no ownership: this frame
    // outlives the nested call, and whoever owns the fields still owns them
    // across it. A runtime symbol's contract is per-symbol instead, so a
    // whole hand-over to one keeps the share.
    let user_callee = |callee: &Operand| match callee {
        Operand::FnRef { .. } => true,
        Operand::Const(ConstValue::Str(name)) => {
            !name.starts_with("gos_rt_") && name != "gos_load" && name != "gos_store"
        }
        _ => value_signature(callee).is_some(),
    };
    // Whether argument `n` of a call reaches a `&mut` parameter, which writes
    // what it is handed. A function value's own type says; a `Vec` or `Map`
    // passed `&mut` arrives as the handle itself, with no reference to see.
    let takes_mut = |callee: &Operand, n: usize| match value_signature(callee) {
        Some(sig) => sig.inputs.get(n).is_some_and(|ty| {
            matches!(
                tcx.kind(*ty),
                Some(gossamer_types::TyKind::Ref {
                    mutability: gossamer_types::Mutbl::Mut,
                    ..
                })
            )
        }),
        None => callees.takes_mut(callee, n),
    };

    // `prepare(eng, src)` copies `eng` whole into a temporary and passes
    // that; `rows::read(eng.store, ..)` builds the argument from field copies.
    // A temporary defined only that way and used only as an argument to
    // Gossamer callees that do not take it `&mut` is the parameter handed
    // over, which is a read.
    let passed_on = |t: Local| -> bool {
        let mut defs = 0;
        for block in &body.blocks {
            for stmt in &block.stmts {
                let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                    continue;
                };
                if place.local == t {
                    match rvalue {
                        Rvalue::Use(op) if place.projection.is_empty() && copies_whole(op) => {
                            defs += 1;
                        }
                        // `rows::read(eng.store, ..)` builds the argument a
                        // field at a time, each field copy with its own
                        // reference.
                        Rvalue::Aggregate { .. } if place.projection.is_empty() => defs += 1,
                        // The entry zeroing of the copy's slots, or a field
                        // the copy is given a buffer of its own for.
                        Rvalue::Use(_) if !place.projection.is_empty() => {}
                        Rvalue::Use(Operand::Const(ConstValue::Int(0))) => {}
                        _ => return false,
                    }
                    continue;
                }
                let mentions = |op: &Operand| matches!(op, Operand::Copy(pl) if pl.local == t);
                let used = match rvalue {
                    Rvalue::Use(op)
                    | Rvalue::UnaryOp { operand: op, .. }
                    | Rvalue::Cast { operand: op, .. }
                    | Rvalue::Repeat { value: op, .. } => mentions(op),
                    Rvalue::BinaryOp { lhs, rhs, .. } => mentions(lhs) || mentions(rhs),
                    Rvalue::Aggregate { operands, .. } => operands.iter().any(mentions),
                    // The copy's own retains and releases balance its own
                    // references and hand nothing on.
                    Rvalue::CallIntrinsic { name, .. } if is_share_op(name) => false,
                    Rvalue::CallIntrinsic { args, .. } => args.iter().any(mentions),
                    Rvalue::Ref { place: pl, .. } => pl.local == t,
                    Rvalue::Len(pl) => pl.local == t,
                    Rvalue::StaticLoad(_) => false,
                };
                if used {
                    return false;
                }
            }
            if let Terminator::Call {
                callee,
                args,
                destination,
                ..
            } = &block.terminator
            {
                if destination.local == t {
                    return false;
                }
                // `gos_rt_vec_clone_field(t.f)` gives the copy a buffer of its
                // own, which shares nothing with the parameter.
                let clones_own_field = matches!(callee,
                    Operand::Const(ConstValue::Str(name)) if is_value_clone(name));
                for (n, op) in args.iter().enumerate() {
                    if clones_own_field
                        && matches!(op, Operand::Copy(pl) if pl.local == t && !pl.projection.is_empty())
                    {
                        continue;
                    }
                    if matches!(op, Operand::Copy(pl) if pl.local == t)
                        && (!user_callee(callee) || callees.takes_mut(callee, n))
                    {
                        return false;
                    }
                }
            }
        }
        defs == 1
    };

    for block in &body.blocks {
        for stmt in &block.stmts {
            match &stmt.kind {
                StatementKind::Assign { place, rvalue } => {
                    if place.local == p {
                        return false;
                    }
                    // A store through a projection hands the value to whatever
                    // the destination is part of.
                    let stores_into_slot = !place.projection.is_empty();
                    match rvalue {
                        Rvalue::Use(op) => {
                            let handed_on =
                                copies_whole(op) && !stores_into_slot && passed_on(place.local);
                            if (copies_whole(op) && !handed_on) || (stores_into_slot && reads(op)) {
                                return false;
                            }
                        }
                        Rvalue::UnaryOp { operand: op, .. }
                        | Rvalue::Cast { operand: op, .. }
                        | Rvalue::Repeat { value: op, .. } => {
                            if copies_whole(op) || (stores_into_slot && reads(op)) {
                                return false;
                            }
                        }
                        Rvalue::BinaryOp { lhs, rhs, .. } => {
                            if [lhs, rhs]
                                .iter()
                                .any(|op| copies_whole(op) || (stores_into_slot && reads(op)))
                            {
                                return false;
                            }
                        }
                        Rvalue::Len(_) | Rvalue::StaticLoad(_) => {}
                        Rvalue::Ref { place: pl, .. } => {
                            if pl.local == p || carries.contains(&pl.local.0) {
                                return false;
                            }
                        }
                        Rvalue::Aggregate { operands, .. } => {
                            if operands.iter().any(&reads)
                                && !(place.projection.is_empty() && passed_on(place.local))
                            {
                                return false;
                            }
                        }
                        Rvalue::CallIntrinsic { name, args } => {
                            // The field helpers take the ADDRESS of the place
                            // they are handed and write the slot back, so one
                            // over the parameter is a store, not a read.
                            let keeps = is_consuming_call(name)
                                || stores_aggregate_by_pointer(name)
                                || name.starts_with("gos_store")
                                || name.contains("_field_clone")
                                || name.contains("_field_release");
                            if args.iter().any(|op| {
                                copies_whole(op) || ((keeps || stores_into_slot) && reads(op))
                            }) {
                                return false;
                            }
                        }
                    }
                }
                StatementKind::StorageLive(_)
                | StatementKind::StorageDead(_)
                | StatementKind::Nop => {}
                StatementKind::SetDiscriminant { place, .. } => {
                    if place.local == p {
                        return false;
                    }
                }
                StatementKind::StaticStore { value, .. } => {
                    if reads(value) {
                        return false;
                    }
                }
                StatementKind::IterSource { dst, source, .. } => {
                    if dst.local == p || reads(source) {
                        return false;
                    }
                }
                StatementKind::IterAdapter {
                    dst,
                    upstream,
                    closure_or_arg,
                    ..
                } => {
                    if dst.local == p
                        || upstream.local == p
                        || carries.contains(&upstream.local.0)
                        || closure_or_arg.as_ref().is_some_and(&reads)
                    {
                        return false;
                    }
                }
                StatementKind::IterNext {
                    dst_option,
                    iter_place,
                    ..
                } => {
                    if dst_option.local == p
                        || iter_place.local == p
                        || carries.contains(&iter_place.local.0)
                    {
                        return false;
                    }
                }
            }
        }
        match &block.terminator {
            Terminator::Call {
                callee,
                args,
                destination,
                ..
            } => {
                if destination.local == p {
                    return false;
                }
                let keeps = keeps_args(callee);
                let hands_over = !user_callee(callee);
                // A `&mut` parameter writes the frame's own slots, releasing
                // the field values it replaces.
                let writes = |n: usize, op: &Operand| {
                    matches!(op, Operand::Copy(pl) if pl.local == p || carries.contains(&pl.local.0))
                        && takes_mut(callee, n)
                };
                if args.iter().enumerate().any(|(n, op)| {
                    (hands_over && copies_whole(op)) || (keeps && reads(op)) || writes(n, op)
                }) {
                    return false;
                }
            }
            Terminator::Drop { place, .. } => {
                if place.local == p || carries.contains(&place.local.0) {
                    return false;
                }
            }
            Terminator::Goto { .. }
            | Terminator::Return
            | Terminator::SwitchInt { .. }
            | Terminator::Assert { .. }
            | Terminator::Unreachable
            | Terminator::Resume
            | Terminator::Panic { .. } => {}
        }
    }
    true
}

/// A call the second argument's heap ownership moves through: a container
/// push, whatever container it is. The element store owns the pushed value
/// from then on, so the frame must not free it independently.
pub(crate) fn is_element_push(name: &str) -> bool {
    name.starts_with("gos_rt_vec_push")
        || name.starts_with("gos_rt_deque_push")
        || (name.starts_with("gos_rt_bheap_") && name.contains("_push"))
}

/// Consuming calls that mint the container's own share of a stored `Vec` and
/// give it back at the container's teardown.
///
/// The exchange is balanced on both sides, so the frame keeps the release of
/// the sequence it built and reclaims it per site rather than only at the
/// return - which is what a container filled in a loop needs.
pub(super) fn stores_owned_vec_value(name: &str) -> bool {
    is_element_push(name)
        || name.starts_with("gos_rt_map_insert")
        || name.starts_with("gos_rt_map_or_insert")
        || name.starts_with("gos_rt_omap_insert")
        || name.starts_with("gos_rt_set_insert")
        || name.starts_with("gos_rt_ovec_insert")
        || name.starts_with("gos_rt_vec_insert")
        || matches!(
            name,
            "gos_rt_mutex_cell_box_new"
                | "gos_rt_mutex_cell_box_set"
                | "gos_rt_mutex_cell_box_store_unlock"
                | "gos_rt_rwlock_box_new"
                | "gos_rt_rwlock_box_set"
                | "gos_rt_rwlock_box_store_unlock"
        )
}

/// Consuming calls whose container keeps the ARGUMENT'S OWN aggregate word,
/// so a struct argument's heap fields need a share for the stored entry.
///
/// A hash container stores the word it is handed. A sequence container copies
/// the element's slots into its own storage and retains their heap children
/// itself, so a share minted here would never be given back - the entry reads
/// correctly either way, and the extra count leaks. Membership is therefore
/// evidence-driven: a container belongs here only where dropping the share
/// leaves a stored entry reading freed memory.
/// `true` for an aggregate-keyed insert, which keys its entry by the bytes it
/// folds out of the key and gives back the share each counted slot of the key
/// holds.
pub(super) fn consumes_aggregate_key(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_map_insert_skey" | "gos_rt_map_insert_skey_opt" | "gos_rt_map_or_insert_skey"
    )
}

pub(super) fn stores_aggregate_by_pointer(name: &str) -> bool {
    name.starts_with("gos_rt_map_insert")
        || name.starts_with("gos_rt_map_or_insert")
        || name.starts_with("gos_rt_omap_insert")
        || name.starts_with("gos_rt_set_insert")
        || name.starts_with("gos_rt_chan_send")
}

/// `true` when `local`, an argument of the consuming call `name`, is a value
/// the receiving container stores a copy of, so the frame keeps its own: a
/// `Map`, `Set`, or deque value of a map that owns such values entry by entry
/// (`gos_rt_map_set_map_values` and kin), or a `Set`, deque, or heap element
/// of a vector or deque - bare or as the arm of an `Option` / `Result` - whose
/// store copies each one into its slot.
pub(super) fn stores_table_value_copy(
    tcx: &gossamer_types::TyCtxt,
    body: &Body,
    name: &str,
    args: &[Operand],
    local: Local,
) -> bool {
    use gossamer_types::TyKind;
    let Some(Operand::Copy(receiver)) = args.first() else {
        return false;
    };
    if !receiver.projection.is_empty() {
        return false;
    }
    let mut map_ty = body.locals[receiver.local.0 as usize].ty;
    while let TyKind::Ref { inner, .. } = tcx.kind_of(map_ty) {
        map_ty = *inner;
    }
    let element_store = name.starts_with("gos_rt_vec_push")
        || name.starts_with("gos_rt_deque_push")
        || name.starts_with("gos_rt_vec_set")
        || name.starts_with("gos_rt_vec_insert");
    if element_store {
        let is_value = matches!(args.last(), Some(Operand::Copy(p)) if p.local == local);
        let elem = match tcx.kind_of(map_ty) {
            TyKind::Vec(elem) | TyKind::Slice(elem) => Some(*elem),
            TyKind::Adt { substs, .. } if handle_container(tcx, map_ty).is_some() => {
                substs.types().first().copied()
            }
            _ => None,
        };
        let copied_table = |t: gossamer_types::Ty| {
            matches!(tcx.kind_of(t), TyKind::HashMap { .. }) || handle_container(tcx, t).is_some()
        };
        return is_value
            && elem.is_some_and(|elem| {
                handle_container(tcx, elem).is_some()
                    || matches!(tcx.kind_of(elem), TyKind::Adt { def, substs }
                        if (def.local == u32::MAX || def.local == u32::MAX - 1)
                            && substs.types().into_iter().take(2).any(copied_table))
            });
    }
    if !(name.starts_with("gos_rt_map_insert") || name.starts_with("gos_rt_map_or_insert")) {
        return false;
    }
    let TyKind::HashMap { value, .. } = tcx.kind_of(map_ty) else {
        return false;
    };
    let table_value = matches!(tcx.kind_of(*value), TyKind::HashMap { .. })
        || matches!(
            handle_container(tcx, *value),
            Some(HandleContainer::Set | HandleContainer::Deque)
        );
    table_value && matches!(args.last(), Some(Operand::Copy(p)) if p.local == local)
}

/// Gives a container or a `json::Value` stored into a container a value of
/// its own.
///
/// `v.push(x)`, `xs[i] = x`, `m.insert(k, x)`, and their kin keep what they
/// are handed, but a container a binding names is still the binding's: a
/// write through the binding afterwards must not reach the stored element.
/// A `Vec` store takes a share and a `Map`, `Set`, or deque store the handle
/// itself, and neither survives an in-place write, so the stored value is a
/// copy. A `Vec` frees the JSON handles it holds, so a `json::Value` stored
/// into one is a handle of its own onto the same document. A copy of a binding the store is the last use of is handed over
/// instead by the uniqueness pass, so a value built and stored in one go pays
/// nothing. A map that owns its table values copies them itself. A channel
/// send stores its value the same way: the receiver reads what was sent, not
/// what the sender later writes.
pub(crate) fn copy_stored_containers(
    body: &mut Body,
    tcx: &gossamer_types::TyCtxt,
    params_lent: bool,
) {
    use gossamer_types::TyKind;
    let n_blocks = body.blocks.len();
    for bi in 0..n_blocks {
        let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            ..
        } = &body.blocks[bi].terminator
        else {
            continue;
        };
        let Some(value_index) = stored_value_index(name, args) else {
            continue;
        };
        let channel = is_channel_send(name);
        let (Some(Operand::Copy(receiver)), Some(Operand::Copy(value))) =
            (args.first(), args.get(value_index))
        else {
            continue;
        };
        if !receiver.projection.is_empty() || !value.projection.is_empty() {
            continue;
        }
        let value_local = value.local;
        let decl = &body.locals[value_local.0 as usize];
        // A binding or a parameter names a value something else can still
        // reach, and so does a temporary read out of another place; a
        // temporary the lowering built for this store does not.
        // A table read out of a field is freed with the field, whether or not
        // the program reads the field again.
        let field_table = table_payload_kind(tcx, decl.ty).is_some()
            && matches!(
                super::holder_copies::stored_origin(body, tcx, value_local).0,
                super::holder_copies::StoredOrigin::Place
            );
        if decl.debug_name.is_none()
            && !field_table
            && !super::holder_copies::source_outlives_store(
                body,
                tcx,
                value_local,
                (bi, body.blocks[bi].stmts.len()),
                false,
                params_lent,
            )
        {
            continue;
        }
        let mut container = body.locals[receiver.local.0 as usize].ty;
        while let TyKind::Ref { inner, .. } = tcx.kind_of(container) {
            container = *inner;
        }
        // A set's element and a heap's are the argument itself, whatever
        // the handle's own local is typed as.
        let element_store =
            name.starts_with("gos_rt_set_insert") || name.starts_with("gos_rt_bheap_");
        let elem = match tcx.kind_of(container) {
            _ if element_store => decl.ty,
            TyKind::Sender(elem) if channel => *elem,
            TyKind::Vec(elem) | TyKind::Slice(elem) => *elem,
            TyKind::HashMap { value, .. } => *value,
            TyKind::Adt { substs, .. } if handle_container(tcx, container).is_some() => {
                match substs.types().first() {
                    Some(elem) => *elem,
                    None => continue,
                }
            }
            _ => continue,
        };
        let symbol = match tcx.kind_of(elem) {
            TyKind::Vec(_) | TyKind::Slice(_) => "gos_rt_vec_clone",
            TyKind::HashMap { .. } => "gos_rt_map_clone",
            // A `Vec` frees the JSON handles it holds, so it keeps a handle
            // of its own onto the shared document.
            TyKind::JsonValue
                if matches!(tcx.kind_of(container), TyKind::Vec(_) | TyKind::Slice(_)) =>
            {
                "gos_rt_json_clone"
            }
            _ => match handle_container(tcx, elem) {
                Some(HandleContainer::Set) => "gos_rt_set_clone",
                Some(HandleContainer::Deque) => "gos_rt_deque_clone",
                Some(HandleContainer::Heap) => "gos_rt_vec_clone",
                None => continue,
            },
        };
        let args_now = match &body.blocks[bi].terminator {
            Terminator::Call { args, .. } => args.clone(),
            _ => continue,
        };
        if stores_table_value_copy(tcx, body, name, &args_now, value_local) {
            continue;
        }
        let copy_ty = if matches!(
            tcx.kind_of(decl.ty),
            TyKind::Vec(_) | TyKind::Slice(_) | TyKind::HashMap { .. }
        ) || handle_container(tcx, decl.ty).is_some()
        {
            decl.ty
        } else {
            elem
        };
        let in_region = decl.region;
        let copy = Local(u32::try_from(body.locals.len()).expect("local overflow"));
        body.locals.push(crate::ir::LocalDecl {
            ty: copy_ty,
            debug_name: None,
            mutable: false,
            region: in_region,
        });
        let store_id = BlockId(u32::try_from(body.blocks.len()).expect("block overflow"));
        let block = &mut body.blocks[bi];
        let span = block.terminator_span.unwrap_or(block.span);
        let mut store = std::mem::replace(
            &mut block.terminator,
            Terminator::Call {
                callee: Operand::Const(ConstValue::Str(symbol.to_string())),
                args: vec![Operand::Copy(Place::local(value_local))],
                destination: Place::local(copy),
                target: Some(store_id),
            },
        );
        if let Terminator::Call { args, .. } = &mut store {
            args[value_index] = Operand::Copy(Place::local(copy));
        }
        let terminator_span = block.terminator_span;
        let terminator_inlined = block.terminator_inlined.clone();
        body.blocks.push(crate::ir::BasicBlock {
            id: store_id,
            stmts: Vec::new(),
            terminator: store,
            span,
            terminator_span,
            terminator_inlined,
        });
    }
}

/// The argument a runtime entry keeps in its container: a channel's value,
/// a set's element, a heap's element, or a vector's, deque's, or map's
/// stored value. A set insert and a heap push carry the element's
/// descriptor after it, so the element is the second argument there; the
/// others take the value last.
pub(super) fn stored_value_index(name: &str, args: &[Operand]) -> Option<usize> {
    if args.len() < 2 {
        return None;
    }
    let element_second = is_channel_send(name)
        || name.starts_with("gos_rt_set_insert")
        || (name.starts_with("gos_rt_bheap_") && name.contains("_push"));
    let value_last = name.starts_with("gos_rt_vec_push")
        || name.starts_with("gos_rt_deque_push")
        || matches!(
            name,
            "gos_rt_vec_set" | "gos_rt_vec_set_i64" | "gos_rt_vec_set_i64_unchecked"
        )
        || name.starts_with("gos_rt_vec_insert")
        || name.starts_with("gos_rt_map_insert")
        || name.starts_with("gos_rt_map_or_insert");
    if element_second {
        Some(1)
    } else if value_last {
        Some(args.len() - 1)
    } else {
        None
    }
}

/// `true` for the runtime entries that enqueue a value on a channel, whose
/// value is always their second argument.
pub(super) fn is_channel_send(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_chan_send" | "gos_rt_chan_try_send" | "gos_rt_chan_send_select_arm"
    )
}

/// One definition of a local, as `copy_returned_lent_tables` reads it.
#[derive(Clone)]
enum LentDef {
    /// A bare copy of another place.
    Copy(Place),
    /// A table another holder keeps: the payload of a carrier the frame does
    /// not own.
    Lent,
    /// Anything else, which gives the local a value of its own.
    Owned,
}

/// Gives the caller a table of its own when a function returns one it was
/// lent.
///
/// A `Map`, `Set`, deque, heap, or `json::Value` reaches a callee as the
/// caller's handle and carries no count of its holders, so handing that
/// handle back through the return slot would leave the caller freeing its own
/// value when the answer dies. The return copies it instead, whether the value
/// is a parameter, a field of one, or a binding copied from either.
pub(crate) fn copy_returned_lent_tables(
    body: &mut Body,
    tcx: &gossamer_types::TyCtxt,
    user_fn_names: &std::collections::HashSet<String>,
) {
    use gossamer_types::TyKind;
    let n_locals = body.locals.len();
    let arity = body.arity as usize;
    let clone_symbol = |ty: gossamer_types::Ty| match tcx.kind_of(ty) {
        TyKind::HashMap { .. } => Some("gos_rt_map_clone"),
        // A caller frees the `json::Value` handle it is answered, as it frees
        // a table, so a lent one is answered as a handle of its own.
        TyKind::JsonValue => Some("gos_rt_json_clone"),
        _ => match handle_container(tcx, ty) {
            Some(HandleContainer::Set) => Some("gos_rt_set_clone"),
            Some(HandleContainer::Deque) => Some("gos_rt_deque_clone"),
            Some(HandleContainer::Heap) => Some("gos_rt_vec_clone"),
            None => None,
        },
    };
    if n_locals == 0 || clone_symbol(body.locals[0].ty).is_none() {
        return;
    }
    // A local whose every definition holds a lent table: a parameter, a field
    // or element of any aggregate (which keeps and releases its own), an
    // element a container still owns, the payload of a carrier the frame does
    // not own (a `get` on a container, a carrier parameter), or another such
    // local.
    let owned_carrier = frame_owned_carriers(body, user_fn_names);
    let lends_payload = |carrier: Option<&Operand>| {
        matches!(carrier, Some(Operand::Copy(c))
            if !(c.projection.is_empty()
                && (c.local.0 as usize) < n_locals
                && owned_carrier[c.local.0 as usize]))
    };
    // The payload operand of a carrier this body builds in its one
    // definition: its payload is that local's table, lent exactly when the
    // local is.
    let built_from: Vec<Option<Place>> = {
        let mut built: Vec<Vec<Option<Place>>> = vec![Vec::new(); n_locals];
        for block in &body.blocks {
            for stmt in &block.stmts {
                if let StatementKind::Assign { place, rvalue } = &stmt.kind
                    && place.projection.is_empty()
                    && (place.local.0 as usize) < n_locals
                {
                    built[place.local.0 as usize].push(match rvalue {
                        Rvalue::CallIntrinsic {
                            name: "gos_rt_result_new",
                            args,
                        } => match args.get(1) {
                            Some(Operand::Copy(p)) if p.projection.is_empty() => Some(p.clone()),
                            _ => None,
                        },
                        _ => None,
                    });
                }
            }
            if let Terminator::Call { destination, .. } = &block.terminator
                && (destination.local.0 as usize) < n_locals
            {
                built[destination.local.0 as usize].push(None);
            }
        }
        built
            .into_iter()
            .map(|defs| match defs.as_slice() {
                [Some(p)] => Some(p.clone()),
                _ => None,
            })
            .collect()
    };
    let built_payload = |carrier: Option<&Operand>| match carrier {
        Some(Operand::Copy(c)) if c.projection.is_empty() && (c.local.0 as usize) < n_locals => {
            built_from[c.local.0 as usize].clone()
        }
        _ => None,
    };
    let mut defs: Vec<Vec<LentDef>> = vec![Vec::new(); n_locals];
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign { place, rvalue } = &stmt.kind
                && (place.local.0 as usize) < n_locals
            {
                let def = match rvalue {
                    Rvalue::Use(Operand::Copy(src))
                        if place.projection.is_empty() && !src.projection.is_empty() =>
                    {
                        LentDef::Lent
                    }
                    Rvalue::Use(Operand::Copy(src)) if place.projection.is_empty() => {
                        LentDef::Copy(src.clone())
                    }
                    // A `static mut` keeps the table a read of it names.
                    Rvalue::StaticLoad(_) if place.projection.is_empty() => LentDef::Lent,
                    // An enum node keeps the payload a match arm binds.
                    Rvalue::CallIntrinsic {
                        name: "gos_enum_load",
                        ..
                    } if place.projection.is_empty() => LentDef::Lent,
                    Rvalue::CallIntrinsic {
                        name: "gos_rt_result_payload",
                        args,
                    } if place.projection.is_empty() => match built_payload(args.first()) {
                        Some(src) => LentDef::Copy(src),
                        None if lends_payload(args.first()) => LentDef::Lent,
                        None => LentDef::Owned,
                    },
                    _ => LentDef::Owned,
                };
                defs[place.local.0 as usize].push(def);
            }
        }
        if let Terminator::Call {
            callee,
            args,
            destination,
            ..
        } = &block.terminator
            && (destination.local.0 as usize) < n_locals
        {
            let lent = destination.projection.is_empty()
                && matches!(callee, Operand::Const(ConstValue::Str(name))
                    if returns_borrowed_pointer(name)
                        || (moves_table_carrier(name) && lends_payload(args.first())));
            defs[destination.local.0 as usize].push(if lent {
                LentDef::Lent
            } else {
                LentDef::Owned
            });
        }
    }
    let mut lent: Vec<bool> = (0..n_locals).map(|i| (1..=arity).contains(&i)).collect();
    let mut changed = true;
    while changed {
        changed = false;
        for i in arity + 1..n_locals {
            if lent[i] || defs[i].is_empty() {
                continue;
            }
            let all_lent = defs[i].iter().all(|d| match d {
                LentDef::Lent => true,
                LentDef::Copy(src) => {
                    (src.local.0 as usize) < n_locals && lent[src.local.0 as usize]
                }
                LentDef::Owned => false,
            });
            if all_lent {
                lent[i] = true;
                changed = true;
            }
        }
    }
    // Locals whose value reaches the return slot through bare copies.
    let mut flows = vec![false; n_locals];
    flows[Local::RETURN.0 as usize] = true;
    let mut changed = true;
    while changed {
        changed = false;
        for (dest, sources) in defs.iter().enumerate() {
            if !flows[dest] {
                continue;
            }
            for src in sources.iter().filter_map(|d| match d {
                LentDef::Copy(src) => Some(src),
                LentDef::Lent | LentDef::Owned => None,
            }) {
                let i = src.local.0 as usize;
                if src.projection.is_empty() && i < n_locals && !flows[i] {
                    flows[i] = true;
                    changed = true;
                }
            }
        }
    }
    // The copy that carries a lent table out of the lent locals toward the
    // return takes the table of its own; every copy after it moves that one.
    let mut sites: Vec<(usize, usize)> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(src)),
            } = &stmt.kind
                && place.projection.is_empty()
                && (place.local.0 as usize) < n_locals
                && flows[place.local.0 as usize]
                && !lent[place.local.0 as usize]
                && clone_symbol(body.locals[place.local.0 as usize].ty).is_some()
                && (src.local.0 as usize) < n_locals
                && (lent[src.local.0 as usize] || !src.projection.is_empty())
            {
                sites.push((bi, si));
            }
        }
    }
    // Later sites first, so the split blocks keep earlier indices valid.
    for (bi, si) in sites.into_iter().rev() {
        let rest_id = BlockId(u32::try_from(body.blocks.len()).expect("block overflow"));
        let block = &mut body.blocks[bi];
        let span = block.span;
        let StatementKind::Assign {
            place: dest,
            rvalue: Rvalue::Use(Operand::Copy(src)),
        } = block.stmts[si].kind.clone()
        else {
            continue;
        };
        let Some(symbol) = clone_symbol(body.locals[dest.local.0 as usize].ty) else {
            continue;
        };
        let rest_stmts = block.stmts.split_off(si + 1);
        block.stmts.pop();
        let terminator = std::mem::replace(
            &mut block.terminator,
            Terminator::Call {
                callee: Operand::Const(ConstValue::Str(symbol.to_string())),
                args: vec![Operand::Copy(src)],
                destination: dest,
                target: Some(rest_id),
            },
        );
        let terminator_span = block.terminator_span;
        let terminator_inlined = block.terminator_inlined.clone();
        body.blocks.push(crate::ir::BasicBlock {
            id: rest_id,
            stmts: rest_stmts,
            terminator,
            span,
            terminator_span,
            terminator_inlined,
        });
    }
}

pub(crate) fn is_consuming_call(name: &str) -> bool {
    is_element_push(name)
        // `xs[i] = v` writes the value into the element store, which owns its
        // elements from then on, so the store mints the container's share the
        // way a push does.
        || name.starts_with("gos_rt_vec_set_i64")
        || name.starts_with("gos_rt_vec_set_i128")
        || name.starts_with("gos_rt_vec_insert")
        || name.starts_with("gos_rt_set_insert")
        || name.starts_with("gos_rt_map_insert")
        // `HashMap::or_insert` consumes its key and, on an absent key,
        // stores the supplied value. The retained value share becomes the
        // map's ownership; the returned value is separately marked as an
        // interior borrow by `returns_borrowed_pointer`.
        || name.starts_with("gos_rt_map_or_insert")
        || name.starts_with("gos_rt_omap_insert")
        || name.starts_with("gos_rt_ovec_insert")
        || name.starts_with("gos_rt_chan_send")
        // `option.ok_or(err)` packs the error word into the carrier it
        // answers without taking a share of its own, so the carrier's
        // payload release is the error cell's only give-back.
        || name == "gos_rt_result_ok_or"
        // A `MutexCell` or an `RwLock` keeps the boxed value passed to it.
        || matches!(
            name,
            "gos_rt_mutex_cell_box_new"
                | "gos_rt_mutex_cell_box_set"
                | "gos_rt_mutex_cell_box_store_unlock"
                | "gos_rt_rwlock_box_new"
                | "gos_rt_rwlock_box_set"
                | "gos_rt_rwlock_box_store_unlock"
        )
}

/// The index of the first argument a consuming call keeps. Arguments before it
/// name the container it stores into, which the call only reads.
pub(crate) fn first_consumed_arg(name: &str) -> usize {
    usize::from(!matches!(
        name,
        "gos_rt_mutex_cell_box_new" | "gos_rt_rwlock_box_new"
    ))
}

/// Picks the retain/release runtime helper for a heap value by its type. Vecs
/// carry no RC header, so they route through the Vec allocator's reference
/// count (`gos_rt_vec_retain` / `gos_rt_vec_free`); `Weak<T>` routes through the
/// weak helpers; compiler-typed strings route through typed string helpers so
/// generated cleanup does not lock the public raw-string registry; everything
/// else uses the generic `gos_rt_rc_retain` / `gos_rt_rc_release`.
pub(super) fn rc_helper(
    tcx: &gossamer_types::TyCtxt,
    ty: gossamer_types::Ty,
    is_retain: bool,
) -> &'static str {
    use gossamer_types::TyKind;
    if let Some((share, free)) = table_share_helpers(tcx, ty) {
        return if is_retain { share } else { free };
    }
    match tcx.kind_of(ty) {
        TyKind::String => {
            if is_retain {
                "gos_rt_str_retain_typed"
            } else {
                "gos_rt_str_free_typed"
            }
        }
        // A whole-local `Array` gap only arises for vec-carried arrays
        // (monomorphised `[T; N]` parameters); inline fixed arrays never
        // enter the retain/release schedule.
        TyKind::Vec(_) | TyKind::Slice(_) | TyKind::Array { .. } => {
            if is_retain {
                "gos_rt_vec_retain"
            } else {
                "gos_rt_vec_free"
            }
        }
        _ if tcx.is_weak_ty(ty) => {
            if is_retain {
                "gos_rt_rc_weak_retain"
            } else {
                "gos_rt_rc_weak_release"
            }
        }
        TyKind::Iterator(item) => {
            let pair = lazy_iter_is_pair_state(tcx, *item);
            match (is_retain, pair) {
                (true, false) => "gos_rt_lazy_iter_retain_i64",
                (true, true) => "gos_rt_lazy_iter_retain_pair_i64",
                (false, false) => "gos_rt_lazy_iter_drop_i64",
                (false, true) => "gos_rt_lazy_iter_drop_pair_i64",
            }
        }
        _ => {
            if is_retain {
                "gos_rt_rc_retain"
            } else {
                "gos_rt_rc_release"
            }
        }
    }
}

/// Whether `name` only adds or gives back references to what its argument
/// names: a retain, a release, a free, or a field clone or release.
fn is_share_op(name: &str) -> bool {
    name.ends_with("_retain")
        || name.ends_with("_retain_typed")
        || name.ends_with("_release")
        || name.ends_with("_free")
        || name.ends_with("_free_typed")
        || name.ends_with("_field_clone")
        || name == "gos_rt_aggr_release_children"
        || name == "gos_rt_aggr_zero_guarded"
        || name.starts_with("gos_rt_option_slot_")
        || name.starts_with("gos_rt_result_payload_retain")
        || name.starts_with("gos_rt_result_payload_release")
        || name == crate::lower::RELEASE_TEMP_MARKER
        || name == crate::lower::RELEASE_BINDING_MARKER
}

/// Whether `name` copies the container its argument names into new storage.
fn is_value_clone(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_vec_clone"
            | "gos_rt_vec_clone_field"
            | "gos_rt_map_clone"
            | "gos_rt_set_clone"
            | "gos_rt_deque_clone"
            | "gos_rt_queue_clone"
            | "gos_rt_stack_clone"
    )
}
