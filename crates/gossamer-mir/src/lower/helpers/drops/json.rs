//! JSON runtime entries and borrowed vector receivers.

use super::*;

/// A JSON handle in a struct field or an enum's payload belongs to that value.
/// Gives a binding read from one a new handle before the value can be
/// overwritten or released, including one returned directly to the caller. An
/// `Option` or `Result` read out of an enum's payload is given one the same
/// way.
pub(crate) fn clone_json_field_reads(body: &mut Body, tcx: &gossamer_types::TyCtxt) {
    let reloads = references_of_one_variable(body);
    for block in &mut body.blocks {
        for si in 1..block.stmts.len() {
            name_reloaded_reference(tcx, &body.locals, &reloads, &mut block.stmts[si - 1..=si]);
        }
    }
    for bi in 0..body.blocks.len() {
        let mut stmts = Vec::with_capacity(body.blocks[bi].stmts.len());
        for mut stmt in std::mem::take(&mut body.blocks[bi].stmts) {
            let span = stmt.span;
            let StatementKind::Assign { place, rvalue } = &mut stmt.kind else {
                stmts.push(stmt);
                continue;
            };
            let ty = body.locals[place.local.0 as usize].ty;
            let whole = is_json_ty(tcx, ty);
            if !place.projection.is_empty() || !(whole || carries_json(tcx, ty)) {
                stmts.push(stmt);
                continue;
            }
            match rvalue {
                // A carrier read back after a call given a `&mut` of it is the same value.
                Rvalue::Use(Operand::Copy(source))
                    if !whole
                        && source.projection.as_slice() == [crate::ir::Projection::Deref]
                        && reloads.contains(&(place.local, source.local)) =>
                {
                    stmts.push(stmt);
                }
                Rvalue::Use(Operand::Copy(source)) if !source.projection.is_empty() => {
                    *rvalue = own_handle_of(source.clone(), whole);
                    stmts.push(stmt);
                }
                Rvalue::CallIntrinsic {
                    name: "gos_enum_load" | "gos_load_i128",
                    ..
                } => {
                    let owner = place.clone();
                    let read = push_json_local(body, ty);
                    *place = Place::local(read);
                    stmts.push(stmt);
                    stmts.push(assign_at(
                        owner,
                        own_handle_of(Place::local(read), whole),
                        span,
                    ));
                }
                _ => stmts.push(stmt),
            }
        }
        body.blocks[bi].stmts = stmts;
    }
}

/// Rewrites `read = *r; carrier = read`, which brings an `Option` or a `Result`
/// back after a call given `r = &mut carrier`, to assign `carrier = *r`. The
/// value already belongs to the variable, so the read takes no handle.
fn name_reloaded_reference(
    tcx: &gossamer_types::TyCtxt,
    locals: &[LocalDecl],
    reloads: &std::collections::HashSet<(Local, Local)>,
    pair: &mut [Statement],
) {
    let [read, reload] = pair else { return };
    let StatementKind::Assign {
        place: read,
        rvalue: Rvalue::Use(Operand::Copy(source)),
    } = &mut read.kind
    else {
        return;
    };
    let StatementKind::Assign {
        place: carrier,
        rvalue: Rvalue::Use(Operand::Copy(value)),
    } = &mut reload.kind
    else {
        return;
    };
    if source.projection.as_slice() == [crate::ir::Projection::Deref]
        && carrier.projection.is_empty()
        && value == read
        && read.projection.is_empty()
        && carries_json(tcx, locals[read.local.0 as usize].ty)
        && reloads.contains(&(carrier.local, source.local))
    {
        *value = source.clone();
        *read = carrier.clone();
    }
}

/// Whether `ty` is an `Option` or a `Result` whose first payload is a
/// `json::Value`.
pub(super) fn carries_json(tcx: &gossamer_types::TyCtxt, ty: gossamer_types::Ty) -> bool {
    matches!(tcx.kind_of(ty), gossamer_types::TyKind::Adt { def, substs }
        if (def.local == u32::MAX || def.local == u32::MAX - 1)
            && substs.types().first().is_some_and(|payload| is_json_ty(tcx, *payload)))
}

/// `true` when `name` answers a handle a container still holds (an element
/// of a `Vec`, a deque, a map, or an aggregate), which the frame borrows.
fn reads_container_handle(name: &str) -> bool {
    matches!(
        name,
        "gos_load" | "gos_enum_load" | "gos_load_i128" | "gos_rt_vec_first"
    ) || name.starts_with("gos_rt_deque_peek")
        || name.starts_with("gos_rt_vec_get")
        || name.starts_with("gos_rt_iter")
        || name.starts_with("gos_rt_deque_get")
        || name.starts_with("gos_rt_map_get")
        || name.starts_with("gos_rt_map_or_insert")
}

/// Gives a `Some(v)` / `Ok(v)` / `Err(v)` built from a `json::Value` a
/// container still holds a handle of its own.
///
/// A carrier frees the handle it holds, as the container frees its elements,
/// so a carrier built straight from a borrowed element would free that handle
/// a second time.
pub(crate) fn clone_lent_json_payloads(body: &mut Body, tcx: &gossamer_types::TyCtxt) {
    use gossamer_types::TyKind;
    let n_locals = body.locals.len();
    let is_json = |ty| matches!(tcx.kind_of(ty), TyKind::JsonValue);
    // A local is lent when every write to it reads a container's handle or
    // copies another lent local.
    let mut writes: Vec<Vec<Option<u32>>> = vec![Vec::new(); n_locals];
    let mut lent = vec![false; n_locals];
    let mut seen_other = vec![false; n_locals];
    for block in &body.blocks {
        for stmt in &block.stmts {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            let d = place.local.0 as usize;
            if !place.projection.is_empty() || d >= n_locals {
                continue;
            }
            match rvalue {
                Rvalue::CallIntrinsic { name, .. } if reads_container_handle(name) => {
                    writes[d].push(None);
                }
                Rvalue::Use(Operand::Copy(src)) if src.projection.is_empty() => {
                    writes[d].push(Some(src.local.0));
                }
                _ => seen_other[d] = true,
            }
        }
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            destination,
            ..
        } = &block.terminator
        {
            let d = destination.local.0 as usize;
            if destination.projection.is_empty() && d < n_locals {
                if reads_container_handle(name) {
                    writes[d].push(None);
                } else {
                    seen_other[d] = true;
                }
            }
        }
    }
    let mut changed = true;
    while changed {
        changed = false;
        for d in 0..n_locals {
            if lent[d] || seen_other[d] || writes[d].is_empty() || !is_json(body.locals[d].ty) {
                continue;
            }
            let all_lent = writes[d].iter().all(|w| match w {
                None => true,
                Some(src) => lent.get(*src as usize).copied().unwrap_or(false),
            });
            if all_lent {
                lent[d] = true;
                changed = true;
            }
        }
    }
    if !lent.iter().any(|l| *l) {
        return;
    }
    for block in &mut body.blocks {
        let mut index = 0;
        while index < block.stmts.len() {
            let payload = match &block.stmts[index].kind {
                StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name, args },
                    ..
                } if *name == "gos_rt_result_new" => match args.get(1) {
                    Some(Operand::Copy(p))
                        if p.projection.is_empty()
                            && lent.get(p.local.0 as usize).copied().unwrap_or(false) =>
                    {
                        Some(p.local)
                    }
                    _ => None,
                },
                _ => None,
            };
            let Some(payload) = payload else {
                index += 1;
                continue;
            };
            let own = Local(u32::try_from(body.locals.len()).expect("local index fits in u32"));
            body.locals.push(LocalDecl {
                ty: body.locals[payload.0 as usize].ty,
                debug_name: None,
                mutable: false,
                region: false,
            });
            let span = block.stmts[index].span;
            if let StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { args, .. },
                ..
            } = &mut block.stmts[index].kind
            {
                args[1] = Operand::Copy(Place::local(own));
            }
            block.stmts.insert(
                index,
                Statement {
                    kind: StatementKind::Assign {
                        place: Place::local(own),
                        rvalue: Rvalue::CallIntrinsic {
                            name: "gos_rt_json_clone",
                            args: vec![Operand::Copy(Place::local(payload))],
                        },
                    },
                    span,
                    inlined: None,
                },
            );
            index += 2;
        }
    }
}

/// `true` when `name` is a runtime entry that takes a `json::Value` handle.
/// `xml::encode` reads the tree `xml::parse` returns, which is a `json::Value`.
pub(super) fn json_runtime_entry(name: &str) -> bool {
    name.starts_with("gos_rt_json_")
        || matches!(
            name,
            "gos_rt_xml_encode"
                | "gos_rt_yaml_encode"
                | "gos_rt_toml_encode"
                | "gos_rt_serde_rd_new_value"
                | "gos_rt_serde_wr_json"
        )
}

/// `true` when `name` builds a string from its arguments (an `f"..."`), which
/// only reads them.
fn formats_its_arguments(name: &str) -> bool {
    matches!(
        name,
        "__concat" | "__debug" | "println" | "print" | "eprintln" | "eprint"
    )
}

/// `true` when `name` is a json runtime entry that reads its handle argument
/// and returns something that never aliases it.
pub(super) fn json_entry_borrows(name: &str) -> bool {
    json_runtime_entry(name)
        && !matches!(
            name,
            "gos_rt_json_identity" | "gos_rt_json_free" | "gos_rt_json_free_slots"
        )
}

/// Whether `stmt` is a release of `carrier` that frees a counted blob payload
/// and leaves any other payload, a `json::Value` handle among them, as it is.
fn releases_blob_payload_only(stmt: &Statement, carrier: Local) -> bool {
    let StatementKind::Assign {
        rvalue: Rvalue::CallIntrinsic { name, args },
        ..
    } = &stmt.kind
    else {
        return false;
    };
    let of_carrier = |op: &Operand| matches!(op, Operand::Copy(p) if p.projection.is_empty() && p.local == carrier);
    match args.as_slice() {
        [released] if name.starts_with("gos_rt_option_slot_release") => of_carrier(released),
        // Kind 0 for the `Ok` arm: the release frees only the error.
        [released, Operand::Const(ConstValue::Int(0)), _]
            if *name == "gos_rt_result_payload_release" =>
        {
            of_carrier(released)
        }
        _ => false,
    }
}

/// Whether nothing reads `carrier` on any path that starts at one of the
/// blocks `work`, before it is written again. A release that leaves a handle
/// alone is no read.
fn handle_unread_from(body: &Body, mut work: Vec<usize>, carrier: Local) -> bool {
    let kept = |stmts: &[Statement]| -> Vec<Statement> {
        stmts
            .iter()
            .filter(|stmt| !releases_blob_payload_only(stmt, carrier))
            .cloned()
            .collect()
    };
    let mut seen = vec![false; body.blocks.len()];
    while let Some(b) = work.pop() {
        if b >= body.blocks.len() || std::mem::replace(&mut seen[b], true) {
            continue;
        }
        let block = &body.blocks[b];
        match scan_for_local(&kept(&block.stmts), Some(&block.terminator), carrier) {
            LocalScan::Mentioned => return false,
            LocalScan::Redefined => {}
            LocalScan::Clear => work.extend(successors_of(&block.terminator)),
        }
    }
    true
}

/// Whether nothing reads `carrier` after statement `si` of block `bi`, on any
/// path, before it is written again, counting a release that leaves a handle
/// alone as no read: such a release does not touch the handle, so the read
/// before it took it.
fn handle_read_is_last(body: &Body, bi: usize, si: usize, carrier: Local) -> bool {
    let block = &body.blocks[bi];
    let rest: Vec<Statement> = block.stmts[si + 1..]
        .iter()
        .filter(|stmt| !releases_blob_payload_only(stmt, carrier))
        .cloned()
        .collect();
    match scan_for_local(&rest, Some(&block.terminator), carrier) {
        LocalScan::Mentioned => false,
        LocalScan::Redefined => true,
        LocalScan::Clear => handle_unread_from(body, successors_of(&block.terminator), carrier),
    }
}

/// The entry that runs the JSON update `name` on a handle the caller gives up.
/// An object nothing else reads is changed in place.
fn json_update_taking(name: &str) -> Option<&'static str> {
    (name == "gos_rt_json_set").then_some("gos_rt_json_set_take")
}

/// Hands a JSON update the handle of its document when the frame frees that
/// handle as soon as the update returns.
///
/// `doc = json::set(doc, key, value)` lowers to a call that reads `doc`, a
/// free of `doc`, and a store of the result. The update would copy the object
/// it is about to drop. Its `_take` entry consumes the handle instead, so the
/// free goes and the object is changed where it lies.
pub(crate) fn reuse_freed_json_updates(body: &mut Body) {
    let mut entries = vec![0usize; body.blocks.len()];
    for block in &body.blocks {
        for next in successors_of(&block.terminator) {
            if let Some(count) = entries.get_mut(next) {
                *count += 1;
            }
        }
    }
    for bi in 0..body.blocks.len() {
        let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            target: Some(target),
            ..
        } = &body.blocks[bi].terminator
        else {
            continue;
        };
        let Some(taking) = json_update_taking(name) else {
            continue;
        };
        let Some(Operand::Copy(document)) = args.first() else {
            continue;
        };
        if !document.projection.is_empty() {
            continue;
        }
        let document = document.local;
        // `json::set(doc, key, doc)` reads `doc` again after the update consumes it.
        let read_again = args[1..]
            .iter()
            .any(|arg| matches!(arg, Operand::Copy(place) if place.local == document));
        let next = target.0 as usize;
        if read_again || next == bi || entries.get(next) != Some(&1) {
            continue;
        }
        // The frees that open the next block run before anything reads the document again.
        let freed = body.blocks[next].stmts.iter().position(|stmt| {
            matches!(
                &stmt.kind,
                StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name, args },
                    ..
                } if *name == "gos_rt_json_free"
                    && matches!(args.as_slice(), [Operand::Copy(place)]
                        if place.projection.is_empty() && place.local == document)
            )
        });
        let Some(freed) = freed else {
            continue;
        };
        let only_frees_before = body.blocks[next].stmts[..freed].iter().all(|stmt| {
            matches!(
                &stmt.kind,
                StatementKind::Nop
                    | StatementKind::Assign {
                        rvalue: Rvalue::CallIntrinsic {
                            name: "gos_rt_json_free",
                            ..
                        },
                        ..
                    }
            )
        });
        if !only_frees_before {
            continue;
        }
        body.blocks[next].stmts[freed].kind = StatementKind::Nop;
        if let Terminator::Call { callee, .. } = &mut body.blocks[bi].terminator {
            *callee = Operand::Const(ConstValue::Str(taking.to_string()));
        }
    }
}

/// Whether a value set at one of `inits` can still be in its local when the
/// local is `set` again or the function returns, without passing one of the
/// `given_away` sites. Sites are `(block, statement)`, with `usize::MAX` for
/// the call that ends the block.
fn may_keep_value(
    body: &Body,
    inits: &[(usize, usize)],
    set: &[(usize, usize)],
    given_away: &[(usize, usize)],
) -> bool {
    inits.iter().any(|&(init, at)| {
        let next_in_block = |sites: &[(usize, usize)], block: usize, after: Option<usize>| {
            sites
                .iter()
                .filter(|&&(b, si)| b == block && after.is_none_or(|after| si > after))
                .map(|&(_, si)| si)
                .min()
        };
        let mut work = vec![(init, Some(at))];
        let mut seen = vec![false; body.blocks.len()];
        while let Some((block, after)) = work.pop() {
            let gives = next_in_block(given_away, block, after);
            let sets = next_in_block(set, block, after);
            match (gives, sets) {
                (Some(gives), Some(sets)) if sets < gives => return true,
                (Some(_), _) => continue,
                (None, Some(_)) => return true,
                (None, None) => {}
            }
            if matches!(body.blocks[block].terminator, Terminator::Return) {
                return true;
            }
            for next in successors_of(&body.blocks[block].terminator) {
                if !std::mem::replace(&mut seen[next], true) {
                    work.push((next, None));
                }
            }
        }
        false
    })
}

/// The whole-local copies that give a `json::Value` local a value something
/// else holds (a borrowed local's, or a parameter's), for each local that a
/// call, or a local with such a value, also gives a new value.
///
/// Such a local is rebuilt: `let mut doc = param; doc = json::set(doc, ..)`.
/// The function frees the later values but not the first, so each assignment
/// is judged separately.
fn lent_inits_of_rebuilt_locals(
    body: &Body,
    tcx: &gossamer_types::TyCtxt,
    borrowed: &[bool],
) -> Vec<(usize, usize)> {
    use gossamer_types::TyKind;
    let n_locals = body.locals.len();
    let arity = body.arity as usize;
    let is_json = |local: usize| {
        local < n_locals && matches!(tcx.kind_of(body.locals[local].ty), TyKind::JsonValue)
    };
    let lent_source = |local: usize| {
        is_json(local) && (borrowed.get(local) == Some(&true) || (1..=arity).contains(&local))
    };
    // A call that may return a handle something else holds.
    let may_lend = |name: &str| {
        reads_container_handle(name)
            || name.starts_with("gos_rt_option_")
            || name.starts_with("gos_rt_result_")
    };
    let mut lent: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n_locals];
    let mut own = vec![false; n_locals];
    let mut unknown = vec![false; n_locals];
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            let dest = place.local.0 as usize;
            if !place.projection.is_empty() || dest <= arity || !is_json(dest) {
                continue;
            }
            match rvalue {
                Rvalue::Use(Operand::Copy(source)) if source.projection.is_empty() => {
                    let source = source.local.0 as usize;
                    if lent_source(source) {
                        lent[dest].push((bi, si));
                    } else if is_json(source) {
                        own[dest] = true;
                    } else {
                        unknown[dest] = true;
                    }
                }
                Rvalue::Use(Operand::Const(_)) => {}
                Rvalue::CallIntrinsic { name, .. } if !may_lend(name) => own[dest] = true,
                _ => unknown[dest] = true,
            }
        }
        if let Terminator::Call {
            callee,
            destination,
            ..
        } = &block.terminator
        {
            let dest = destination.local.0 as usize;
            if destination.projection.is_empty() && dest > arity && is_json(dest) {
                match callee {
                    Operand::Const(ConstValue::Str(name)) if may_lend(name) => {
                        unknown[dest] = true;
                    }
                    _ => own[dest] = true,
                }
            }
        }
    }
    (0..n_locals)
        .filter(|&local| own[local] && !unknown[local])
        .flat_map(|local| lent[local].iter().copied())
        .collect()
}

/// Frees provably single-owner `json::Value` handle locals.
///
/// `gos_rt_json_parse` / `gos_rt_json_get` mint one heap handle per
/// call (a `Box<GosJson>` holding an `Arc` share of the parsed tree);
/// nothing reclaimed them, so every parse in a loop leaked the whole
/// document. A local qualifies when every whole-local write is a call
/// destination or a null/zero init, and its value never escapes: it
/// may only be read as an argument to `gos_rt_json_*` runtime entries
/// (which borrow). Qualifying locals get `gos_rt_json_free` before
/// each re-initialising call and at every return. Aliased, stored,
/// returned, or user-call-passed handles keep today's (leaking)
/// behaviour - a leak is recoverable, a dangling handle is not.
pub(crate) fn insert_json_frees(
    body: &mut Body,
    tcx: &gossamer_types::TyCtxt,
    callees: &crate::opt::CalleeParams,
) {
    own_values_from_parameters(body, tcx);
    copy_stored_values(body, tcx);
    free_carriers_replaced_through_references(body, tcx);
    free_carried_values_replaced_in_lists(body, tcx);
    free_carried_values_replaced_in_arrays(body, tcx);
    copy_values_handed_over_early(body, tcx);
    let referenced = own_values_behind_references(body, tcx);
    own_elements_of_written_containers(body, tcx, callees);
    loop {
        let lent_inits = json_frees_pass(body, tcx);
        if lent_inits.is_empty() {
            copy_unfreed_values_before_references(body, &referenced);
            return;
        }
        // A local that starts with a value something else holds, and gets new
        // values later, takes a new handle on the first one. It then owns every
        // value it has, and the pass can free each when the next replaces it.
        for (bi, si) in lent_inits {
            if let StatementKind::Assign { rvalue, .. } = &mut body.blocks[bi].stmts[si].kind
                && let Rvalue::Use(source) = rvalue
            {
                let whole_value = matches!(source, Operand::Copy(place)
                    if is_json_ty(tcx, body.locals[place.local.0 as usize].ty));
                *rvalue = Rvalue::CallIntrinsic {
                    name: if whole_value {
                        "gos_rt_json_clone"
                    } else {
                        "gos_rt_json_own_payload"
                    },
                    args: vec![source.clone()],
                };
            }
        }
    }
}

/// Whether `ty` is `json::Value`.
fn is_json_ty(tcx: &gossamer_types::TyCtxt, ty: gossamer_types::Ty) -> bool {
    matches!(tcx.kind_of(ty), gossamer_types::TyKind::JsonValue)
}

/// The statement `place = rvalue` at `span`.
fn assign_at(place: Place, rvalue: Rvalue, span: gossamer_lex::Span) -> Statement {
    Statement {
        kind: StatementKind::Assign { place, rvalue },
        span,
        inlined: None,
    }
}

/// A new handle onto the value `source` reads.
fn json_clone_of(source: Place) -> Rvalue {
    Rvalue::CallIntrinsic {
        name: "gos_rt_json_clone",
        args: vec![Operand::Copy(source)],
    }
}

/// A new handle onto the `json::Value` that `source` holds, or carries in its
/// `Some` / `Ok` when it is not the `whole` value.
fn own_handle_of(source: Place, whole: bool) -> Rvalue {
    Rvalue::CallIntrinsic {
        name: if whole {
            "gos_rt_json_clone"
        } else {
            "gos_rt_json_own_payload"
        },
        args: vec![Operand::Copy(source)],
    }
}

/// Adds a `json::Value` local to `body`.
fn push_json_local(body: &mut Body, ty: gossamer_types::Ty) -> Local {
    let local = Local(u32::try_from(body.locals.len()).expect("local overflow"));
    body.locals.push(LocalDecl {
        ty,
        debug_name: None,
        mutable: false,
        region: false,
    });
    local
}

/// Sends the result of the call that ends block `bi` to a new local, and
/// returns that local with a new block that runs right after the call and
/// before its old target.
fn split_call_result(body: &mut Body, bi: usize, ty: gossamer_types::Ty) -> Option<(Local, usize)> {
    let Terminator::Call {
        target: Some(next), ..
    } = &body.blocks[bi].terminator
    else {
        return None;
    };
    let next = *next;
    let read = push_json_local(body, ty);
    let edge = body.blocks.len();
    let mut block = body.blocks[bi].clone();
    block.id = BlockId(u32::try_from(edge).expect("block overflow"));
    block.stmts = Vec::new();
    block.terminator = Terminator::Goto { target: next };
    let id = block.id;
    body.blocks.push(block);
    if let Terminator::Call {
        destination,
        target,
        ..
    } = &mut body.blocks[bi].terminator
    {
        *destination = Place::local(read);
        *target = Some(id);
    }
    Some((read, edge))
}

/// The `(variable, reference)` pairs where the reference is only ever a `&mut`
/// of that variable.
fn references_of_one_variable(body: &Body) -> std::collections::HashSet<(Local, Local)> {
    let mut of: std::collections::HashMap<Local, Option<Local>> = std::collections::HashMap::new();
    for block in &body.blocks {
        for stmt in &block.stmts {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            if !place.projection.is_empty() {
                continue;
            }
            let variable = match rvalue {
                Rvalue::Ref {
                    mutable: true,
                    place: variable,
                } if variable.projection.is_empty() => Some(variable.local),
                _ => None,
            };
            of.entry(place.local)
                .and_modify(|known| {
                    if *known != variable {
                        *known = None;
                    }
                })
                .or_insert(variable);
        }
        if let Terminator::Call { destination, .. } = &block.terminator
            && destination.projection.is_empty()
        {
            of.insert(destination.local, None);
        }
    }
    of.into_iter()
        .filter_map(|(reference, variable)| Some((variable?, reference)))
        .collect()
}

/// Makes every `json::Value` reached through a `&mut` have one owner, and
/// returns the locals the body takes a `&mut` of.
///
/// `*doc = next` frees the value `doc` had, so that value must belong to the
/// variable behind the reference and to nothing else. A store takes a new
/// handle on `next`, then frees the old value. A variable the body passes as
/// `&mut` takes a new handle on each value it is given, and each copy made of
/// it (`let was = doc`, `rows.push(doc)`) takes one too. Reads through the
/// reference already do ([`clone_json_field_reads`]).
fn own_values_behind_references(body: &mut Body, tcx: &gossamer_types::TyCtxt) -> Vec<Local> {
    free_values_replaced_through_references(body, tcx);
    let mut referenced: Vec<Local> = Vec::new();
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign {
                rvalue:
                    Rvalue::Ref {
                        mutable: true,
                        place,
                    },
                ..
            } = &stmt.kind
                && place.projection.is_empty()
                && is_json_ty(tcx, body.locals[place.local.0 as usize].ty)
                && !referenced.contains(&place.local)
            {
                referenced.push(place.local);
            }
        }
    }
    if referenced.is_empty() {
        return referenced;
    }
    let is_referenced = |op: &Operand| match op {
        Operand::Copy(place)
            if place.projection.is_empty() && referenced.contains(&place.local) =>
        {
            Some(place.local)
        }
        _ => None,
    };
    let reads_only = |name: &str| json_entry_borrows(name) || formats_its_arguments(name);
    let reloads = references_of_one_variable(body);
    for bi in 0..body.blocks.len() {
        let mut stmts = Vec::with_capacity(body.blocks[bi].stmts.len());
        for mut stmt in std::mem::take(&mut body.blocks[bi].stmts) {
            let span = stmt.span;
            let StatementKind::Assign { place, rvalue } = &mut stmt.kind else {
                stmts.push(stmt);
                continue;
            };
            let copied: Vec<&mut Operand> = match rvalue {
                Rvalue::CallIntrinsic { name, args } if !reads_only(name) => {
                    args.iter_mut().collect()
                }
                Rvalue::Aggregate { operands, .. } => operands.iter_mut().collect(),
                Rvalue::Repeat { value, .. } => vec![value],
                _ => Vec::new(),
            };
            for operand in copied {
                if let Some(source) = is_referenced(operand) {
                    let ty = body.locals[source.0 as usize].ty;
                    let copy = push_json_local(body, ty);
                    let clone = json_clone_of(Place::local(source));
                    stmts.push(assign_at(Place::local(copy), clone, span));
                    *operand = Operand::Copy(Place::local(copy));
                }
            }
            let given = place.projection.is_empty() && referenced.contains(&place.local);
            // `doc = *r` after a call given `r = &mut doc` brings back what the call left there,
            // for a backend that keeps `doc` in a register. The value is `doc`'s already, so this
            // is a move: the call freed the old one.
            if given
                && let Rvalue::CallIntrinsic {
                    name: "gos_rt_json_clone",
                    args,
                } = &*rvalue
                && let [Operand::Copy(source)] = args.as_slice()
                && reloads.contains(&(place.local, source.local))
            {
                *rvalue = Rvalue::Use(Operand::Copy(source.clone()));
                stmts.push(stmt);
                continue;
            }
            // `*r` may be `doc` itself, whose old value is freed before the new one is set, so
            // the read finishes in a separate local.
            if given
                && let Rvalue::Use(Operand::Copy(source)) = &*rvalue
                && (!source.projection.is_empty() || source.local == place.local)
            {
                *rvalue = json_clone_of(source.clone());
            }
            let reads_place = matches!(&*rvalue, Rvalue::CallIntrinsic { args, .. }
                if args.iter().any(|op| matches!(op, Operand::Copy(source)
                    if !source.projection.is_empty() || referenced.contains(&source.local))));
            if let Rvalue::Use(Operand::Copy(source)) = &*rvalue {
                if given || (source.projection.is_empty() && referenced.contains(&source.local)) {
                    *rvalue = json_clone_of(source.clone());
                }
            } else if given
                && !matches!(rvalue, Rvalue::Use(_))
                && (reads_place
                    || !matches!(rvalue, Rvalue::CallIntrinsic { name, .. }
                        if json_entry_borrows(name)))
            {
                let owner = place.local;
                let ty = body.locals[owner.0 as usize].ty;
                let read = push_json_local(body, ty);
                *place = Place::local(read);
                stmts.push(stmt);
                let clone = json_clone_of(Place::local(read));
                stmts.push(assign_at(Place::local(owner), clone, span));
                continue;
            }
            stmts.push(stmt);
        }
        let span = body.blocks[bi].span;
        let mut copies: Vec<(usize, Local)> = Vec::new();
        let mut lent_result = None;
        if let Terminator::Call {
            callee,
            args,
            destination,
            ..
        } = &body.blocks[bi].terminator
        {
            let (borrows, answers_own) = match callee {
                Operand::Const(ConstValue::Str(name)) => {
                    (reads_only(name), json_entry_borrows(name))
                }
                Operand::FnRef { .. } => (true, true),
                _ => (false, false),
            };
            if !borrows {
                copies.extend(
                    args.iter()
                        .enumerate()
                        .filter_map(|(at, op)| is_referenced(op).map(|source| (at, source))),
                );
            }
            let reads_place = args.iter().any(|op| {
                matches!(op, Operand::Copy(source) if !source.projection.is_empty()
                || referenced.contains(&source.local)
                || matches!(
                    tcx.kind_of(body.locals[source.local.0 as usize].ty),
                    gossamer_types::TyKind::Ref { .. }
                ))
            });
            if (!answers_own || reads_place)
                && destination.projection.is_empty()
                && referenced.contains(&destination.local)
            {
                lent_result = Some(destination.local);
            }
        }
        for (at, source) in copies {
            let ty = body.locals[source.0 as usize].ty;
            let copy = push_json_local(body, ty);
            let clone = json_clone_of(Place::local(source));
            stmts.push(assign_at(Place::local(copy), clone, span));
            if let Terminator::Call { args, .. } = &mut body.blocks[bi].terminator {
                args[at] = Operand::Copy(Place::local(copy));
            }
        }
        body.blocks[bi].stmts = stmts;
        if let Some(owner) = lent_result {
            let ty = body.locals[owner.0 as usize].ty;
            if let Some((read, edge)) = split_call_result(body, bi, ty) {
                let clone = json_clone_of(Place::local(read));
                body.blocks[edge]
                    .stmts
                    .push(assign_at(Place::local(owner), clone, span));
            }
        }
    }
    referenced
}

/// `true` when `name` stores an `Option` or a `Result` in a container that
/// copies its payload, which leaves the one it was given to the frame.
fn copies_carrier_into_container(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_vec_push"
            | "gos_rt_vec_push_owned"
            | "gos_rt_vec_insert"
            | "gos_rt_vec_insert_safe"
            | "gos_rt_vec_insert_slots_safe"
            | "gos_rt_deque_push_back_wide"
            | "gos_rt_deque_push_front_wide"
    ) || (name.starts_with("gos_rt_map_") && name.contains("insert"))
}

/// Whether every read of the reference `slot` is an argument of a call that
/// copies the element it points to into a container.
fn only_copied_into_container(body: &Body, slot: Local) -> bool {
    body.blocks.iter().all(|block| {
        let read_by_statement = block.stmts.iter().any(|stmt| {
            let mut read = false;
            if let StatementKind::Assign { rvalue, .. } = &stmt.kind {
                for_each_rvalue_place(rvalue, &mut |place| read |= place.local == slot);
            }
            read
        });
        let kept_by_call = match &block.terminator {
            Terminator::Call { callee, args, .. } => {
                args.iter()
                    .any(|arg| matches!(arg, Operand::Copy(place) if place.local == slot))
                    && !matches!(callee, Operand::Const(ConstValue::Str(name))
                        if copies_carrier_into_container(name))
            }
            _ => false,
        };
        !read_by_statement && !kept_by_call
    })
}

/// Makes each store of an `Option` or a `Result` through a `&mut` free the
/// `json::Value` it replaces, and takes a new handle on the new one.
fn free_carriers_replaced_through_references(body: &mut Body, tcx: &gossamer_types::TyCtxt) {
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    for bi in 0..body.blocks.len() {
        let mut stmts = Vec::with_capacity(body.blocks[bi].stmts.len());
        for mut stmt in std::mem::take(&mut body.blocks[bi].stmts) {
            let span = stmt.span;
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(value)),
            } = &mut stmt.kind
                && place.projection.as_slice() == [crate::ir::Projection::Deref]
                && value.projection.is_empty()
                && carries_json(tcx, body.locals[value.local.0 as usize].ty)
            {
                let owned = push_json_local(body, body.locals[value.local.0 as usize].ty);
                let sink = push_json_local(body, unit_ty);
                let own = own_handle_of(value.clone(), false);
                stmts.push(assign_at(Place::local(owned), own, span));
                stmts.push(assign_at(
                    Place::local(sink),
                    release_carried(place.clone()),
                    span,
                ));
                *value = Place::local(owned);
            }
            stmts.push(stmt);
        }
        body.blocks[bi].stmts = stmts;
    }
}

/// The release of the `json::Value` the carrier at `place` holds.
fn release_carried(place: Place) -> Rvalue {
    Rvalue::CallIntrinsic {
        name: "gos_rt_result_payload_release",
        args: vec![
            Operand::Copy(place),
            Operand::Const(ConstValue::Int(i128::from(JSON_PAYLOAD_KIND))),
            Operand::Const(ConstValue::Int(0)),
        ],
    }
}

/// Makes each store of an `Option` or a `Result` into an element of a fixed
/// array free the `json::Value` it replaces, and gives the element a new
/// handle.
fn free_carried_values_replaced_in_arrays(body: &mut Body, tcx: &gossamer_types::TyCtxt) {
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    for bi in 0..body.blocks.len() {
        let mut stmts = Vec::with_capacity(body.blocks[bi].stmts.len());
        for mut stmt in std::mem::take(&mut body.blocks[bi].stmts) {
            if let StatementKind::Assign { place, rvalue } = &mut stmt.kind
                && let Some(elem) = super::slots::replaced_array_element(tcx, &body.locals, place)
                && carries_json(tcx, elem)
            {
                let span = stmt.span;
                let release = release_carried(place.clone());
                let sink = push_json_local(body, unit_ty);
                if let Rvalue::Use(Operand::Copy(value)) = rvalue {
                    let own = own_handle_of(value.clone(), false);
                    let owned = Place::local(push_json_local(body, elem));
                    stmts.push(assign_at(owned.clone(), own, span));
                    *value = owned;
                }
                stmts.push(assign_at(Place::local(sink), release, span));
            }
            stmts.push(stmt);
        }
        body.blocks[bi].stmts = stmts;
    }
}

/// Makes each store of an `Option` or a `Result` into a list element free the
/// `json::Value` it replaces, and gives the element a new handle.
fn free_carried_values_replaced_in_lists(body: &mut Body, tcx: &gossamer_types::TyCtxt) {
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    for bi in 0..body.blocks.len() {
        let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            ..
        } = &body.blocks[bi].terminator
        else {
            continue;
        };
        let (
            "gos_rt_vec_set_i128",
            [
                Operand::Copy(list),
                Operand::Copy(index),
                Operand::Copy(value),
            ],
        ) = (name.as_str(), args.as_slice())
        else {
            continue;
        };
        let value_ty = body.locals[value.local.0 as usize].ty;
        if !value.projection.is_empty()
            || !list.projection.is_empty()
            || !index.projection.is_empty()
            || !carries_json(tcx, value_ty)
        {
            continue;
        }
        let replaced = Place {
            local: list.local,
            projection: vec![crate::ir::Projection::Index(index.local)].into(),
        };
        let value = value.clone();
        let span = body.blocks[bi].span;
        let owned = push_json_local(body, value_ty);
        let sink = push_json_local(body, unit_ty);
        let own = Rvalue::CallIntrinsic {
            name: "gos_rt_json_own_payload",
            args: vec![Operand::Copy(value)],
        };
        let release = release_carried(replaced);
        let block = &mut body.blocks[bi];
        block.stmts.push(assign_at(Place::local(owned), own, span));
        block
            .stmts
            .push(assign_at(Place::local(sink), release, span));
        if let Terminator::Call { args, .. } = &mut block.terminator {
            args[2] = Operand::Copy(Place::local(owned));
        }
    }
}

/// `carrier.unwrap_or(default)`, whose result is the handle of one of its two
/// arguments. The frame keeps both, and takes a new handle on the result.
const UNWRAP_OR: &str = "gos_rt_result_unwrap_or";

/// `true` when `name` sends a value on a channel.
pub(super) fn sends_on_a_channel(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_chan_send" | "gos_rt_chan_try_send" | "gos_rt_chan_send_select_arm"
    )
}

/// `true` when `name` reads the payload out of an `Option` or a `Result`.
fn extracts_payload(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_result_payload"
            | "gos_rt_result_unwrap"
            | "gos_rt_option_unwrap"
            | "gos_rt_result_expect"
    ) || reads_boxed_carrier(name)
        || name.starts_with("gos_rt_result_unwrap_or")
}

/// Takes a new handle for each `json::Value` a body copies out of a parameter,
/// which stays the caller's: a copy of the parameter, and the payload of one
/// that is an `Option` or a `Result`. The payload of any other carrier is
/// copied out the same way when the carrier is read again, since the carrier
/// then still owns the handle.
fn own_values_from_parameters(body: &mut Body, tcx: &gossamer_types::TyCtxt) {
    let from_parameter = |body: &Body, op: Option<&Operand>| match op {
        Some(Operand::Copy(place))
            if place.projection.is_empty() && (1..=body.arity).contains(&place.local.0) =>
        {
            Some(body.locals[place.local.0 as usize].ty)
        }
        _ => None,
    };
    let carrier_of = |body: &Body, args: &[Operand]| match args.first() {
        Some(Operand::Copy(place))
            if place.projection.is_empty()
                && carries_json(tcx, body.locals[place.local.0 as usize].ty) =>
        {
            Some(place.local)
        }
        _ => None,
    };
    for bi in 0..body.blocks.len() {
        let kept: Vec<bool> = body.blocks[bi]
            .stmts
            .iter()
            .enumerate()
            .map(|(si, stmt)| match &stmt.kind {
                StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name, args },
                    ..
                } if extracts_payload(name) => carrier_of(body, args)
                    .is_some_and(|carrier| !handle_read_is_last(body, bi, si, carrier)),
                _ => false,
            })
            .collect();
        let mut stmts = Vec::with_capacity(body.blocks[bi].stmts.len());
        for (mut stmt, kept) in std::mem::take(&mut body.blocks[bi].stmts)
            .into_iter()
            .zip(kept)
        {
            let span = stmt.span;
            let StatementKind::Assign { place, rvalue } = &mut stmt.kind else {
                stmts.push(stmt);
                continue;
            };
            let dest_ty = body.locals[place.local.0 as usize].ty;
            match rvalue {
                Rvalue::Use(op) if place.projection.is_empty() => {
                    let name = match from_parameter(body, Some(op)) {
                        Some(ty) if is_json_ty(tcx, ty) => Some("gos_rt_json_clone"),
                        Some(ty) if carries_json(tcx, ty) => Some("gos_rt_json_own_payload"),
                        _ => None,
                    };
                    if let Some(name) = name {
                        *rvalue = Rvalue::CallIntrinsic {
                            name,
                            args: vec![op.clone()],
                        };
                    }
                    stmts.push(stmt);
                }
                Rvalue::CallIntrinsic { name, args }
                    if extracts_payload(name)
                        && place.projection.is_empty()
                        && is_json_ty(tcx, dest_ty)
                        && (kept
                            || *name == UNWRAP_OR
                            || from_parameter(body, args.first()).is_some()) =>
                {
                    let owner = place.clone();
                    let read = push_json_local(body, dest_ty);
                    *place = Place::local(read);
                    stmts.push(stmt);
                    stmts.push(assign_at(owner, json_clone_of(Place::local(read)), span));
                }
                // The box of an option in an option keeps the handle in it.
                Rvalue::CallIntrinsic { name, .. }
                    if reads_boxed_carrier(name)
                        && place.projection.is_empty()
                        && carries_json(tcx, dest_ty) =>
                {
                    let owner = place.clone();
                    let read = push_json_local(body, dest_ty);
                    *place = Place::local(read);
                    stmts.push(stmt);
                    let own = own_handle_of(Place::local(read), false);
                    stmts.push(assign_at(owner, own, span));
                }
                _ => stmts.push(stmt),
            }
        }
        body.blocks[bi].stmts = stmts;
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            destination,
            ..
        } = &body.blocks[bi].terminator
            && reads_boxed_carrier(name)
            && destination.projection.is_empty()
            && carries_json(tcx, body.locals[destination.local.0 as usize].ty)
        {
            let owner = destination.clone();
            let ty = body.locals[owner.local.0 as usize].ty;
            let span = body.blocks[bi].span;
            if let Some((read, edge)) = split_call_result(body, bi, ty) {
                let own = own_handle_of(Place::local(read), false);
                body.blocks[edge].stmts.push(assign_at(owner, own, span));
            }
        }
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            destination,
            ..
        } = &body.blocks[bi].terminator
            && extracts_payload(name)
            && destination.projection.is_empty()
            && is_json_ty(tcx, body.locals[destination.local.0 as usize].ty)
            && (from_parameter(body, args.first()).is_some()
                || name == UNWRAP_OR
                || (carrier_of(body, args).is_some_and(|carrier| {
                    let next = successors_of(&body.blocks[bi].terminator);
                    !handle_unread_from(body, next, carrier)
                })))
        {
            let owner = destination.clone();
            let ty = body.locals[owner.local.0 as usize].ty;
            let span = body.blocks[bi].span;
            if let Some((read, edge)) = split_call_result(body, bi, ty) {
                let clone = json_clone_of(Place::local(read));
                body.blocks[edge].stmts.push(assign_at(owner, clone, span));
            }
        }
    }
}

/// Gives the `Some` / `Ok` a function builds, and the aggregate it returns, a
/// new handle on each `json::Value` the body still reads afterwards.
///
/// `Some(v)` takes over the handle in `v`. With `v` read again, or put into a
/// second `Some`, two owners would free the same handle.
fn copy_values_handed_over_early(body: &mut Body, tcx: &gossamer_types::TyCtxt) {
    let mut sites: Vec<(usize, usize, usize, Local)> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            // An aggregate adds a reference to each carrier it is built from
            // (`own_carrier_payloads`), so only a plain value needs a handle there.
            let (handed, carriers): (Vec<(usize, &Operand)>, bool) = match rvalue {
                Rvalue::CallIntrinsic {
                    name: "gos_rt_result_new",
                    args,
                } => (args.iter().enumerate().skip(1).collect(), true),
                Rvalue::Aggregate { operands, .. } if place.local.0 == 0 => {
                    (operands.iter().enumerate().collect(), false)
                }
                _ => continue,
            };
            for (at, op) in &handed {
                if let Operand::Copy(source) = op
                    && source.projection.is_empty()
                    && (is_json_ty(tcx, body.locals[source.local.0 as usize].ty)
                        || carriers && carries_json(tcx, body.locals[source.local.0 as usize].ty))
                    && ((1..=body.arity).contains(&source.local.0)
                        || !stmt_is_last_use(body, bi, si, source.local)
                        || handed.iter().any(|(other, op)| {
                            other > at && matches!(op, Operand::Copy(p) if p.local == source.local)
                        }))
                {
                    sites.push((bi, si, *at, source.local));
                }
            }
        }
    }
    for &(bi, si, at, source) in sites.iter().rev() {
        let ty = body.locals[source.0 as usize].ty;
        let copy = push_json_local(body, ty);
        let stmt = &mut body.blocks[bi].stmts[si];
        let span = stmt.span;
        if let StatementKind::Assign {
            rvalue:
                Rvalue::CallIntrinsic { args: ops, .. } | Rvalue::Aggregate { operands: ops, .. },
            ..
        } = &mut stmt.kind
        {
            ops[at] = Operand::Copy(Place::local(copy));
        }
        let clone = assign_at(
            Place::local(copy),
            own_handle_of(Place::local(source), is_json_ty(tcx, ty)),
            span,
        );
        body.blocks[bi].stmts.insert(si, clone);
    }
}

/// Copies the handle of each `json::Value` stored in a map or sent on a
/// channel. The map frees its handle with the entry, and the receiver frees
/// the one it is sent.
fn copy_stored_values(body: &mut Body, tcx: &gossamer_types::TyCtxt) {
    let stores = |name: &str| {
        name.starts_with("gos_rt_map_") && name.contains("insert") || sends_on_a_channel(name)
    };
    for bi in 0..body.blocks.len() {
        let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            ..
        } = &body.blocks[bi].terminator
        else {
            continue;
        };
        if !stores(name) {
            continue;
        }
        let stored: Vec<(usize, Place)> = args
            .iter()
            .enumerate()
            .skip(1)
            .filter_map(|(at, op)| match op {
                Operand::Copy(place)
                    if place.projection.is_empty()
                        && is_json_ty(tcx, body.locals[place.local.0 as usize].ty) =>
                {
                    Some((at, place.clone()))
                }
                _ => None,
            })
            .collect();
        let span = body.blocks[bi].span;
        for (at, source) in stored {
            let ty = body.locals[source.local.0 as usize].ty;
            let copy = push_json_local(body, ty);
            body.blocks[bi]
                .stmts
                .push(assign_at(Place::local(copy), json_clone_of(source), span));
            if let Terminator::Call { args, .. } = &mut body.blocks[bi].terminator {
                args[at] = Operand::Copy(Place::local(copy));
            }
        }
    }
}

/// Makes each store of a `json::Value` through a `&mut` free the value it
/// replaces.
fn free_values_replaced_through_references(body: &mut Body, tcx: &gossamer_types::TyCtxt) {
    use crate::ir::Projection;
    let value_behind = |body: &Body, place: &Place| match (
        place.projection.as_slice(),
        tcx.kind_of(body.locals[place.local.0 as usize].ty),
    ) {
        ([Projection::Deref], gossamer_types::TyKind::Ref { inner, .. })
            if is_json_ty(tcx, *inner) =>
        {
            Some(*inner)
        }
        _ => None,
    };
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    for bi in 0..body.blocks.len() {
        let span = body.blocks[bi].span;
        if let Terminator::Call { destination, .. } = &body.blocks[bi].terminator
            && let Some(ty) = value_behind(body, destination)
        {
            let slot = destination.clone();
            if let Some((read, edge)) = split_call_result(body, bi, ty) {
                body.blocks[edge].stmts.push(assign_at(
                    slot,
                    Rvalue::Use(Operand::Copy(Place::local(read))),
                    span,
                ));
            }
        }
    }
    for bi in 0..body.blocks.len() {
        let mut stmts = Vec::with_capacity(body.blocks[bi].stmts.len());
        for stmt in std::mem::take(&mut body.blocks[bi].stmts) {
            let span = stmt.span;
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                stmts.push(stmt);
                continue;
            };
            let Some(ty) = value_behind(body, place) else {
                stmts.push(stmt);
                continue;
            };
            let slot = place.clone();
            // The new handle is taken first, since the value stored may be read from the one
            // being replaced.
            let next = push_json_local(body, ty);
            match rvalue {
                Rvalue::Use(Operand::Copy(source)) => {
                    let clone = json_clone_of(source.clone());
                    stmts.push(assign_at(Place::local(next), clone, span));
                }
                other => {
                    let read = push_json_local(body, ty);
                    stmts.push(assign_at(Place::local(read), other.clone(), span));
                    let clone = json_clone_of(Place::local(read));
                    stmts.push(assign_at(Place::local(next), clone, span));
                }
            }
            let released = Local(u32::try_from(body.locals.len()).expect("local overflow"));
            body.locals.push(LocalDecl {
                ty: unit_ty,
                debug_name: None,
                mutable: false,
                region: false,
            });
            stmts.push(assign_at(
                Place::local(released),
                Rvalue::CallIntrinsic {
                    name: "gos_rt_json_field_release",
                    args: vec![Operand::Copy(slot.clone())],
                },
                span,
            ));
            stmts.push(assign_at(
                slot,
                Rvalue::Use(Operand::Copy(Place::local(next))),
                span,
            ));
        }
        body.blocks[bi].stmts = stmts;
    }
}

/// Gives a variable the frame does not free a new value before each `&mut` of
/// it, since a store through the reference frees what it finds.
fn copy_unfreed_values_before_references(body: &mut Body, referenced: &[Local]) {
    let unfreed: Vec<Local> = referenced
        .iter()
        .copied()
        .filter(|local| {
            !body.blocks.iter().flat_map(|b| &b.stmts).any(|stmt| {
                matches!(&stmt.kind, StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name: "gos_rt_json_free", args },
                    ..
                } if matches!(args.as_slice(), [Operand::Copy(place)]
                    if place.projection.is_empty() && place.local == *local))
            })
        })
        .collect();
    if unfreed.is_empty() {
        return;
    }
    for block in &mut body.blocks {
        let mut stmts = Vec::with_capacity(block.stmts.len());
        for stmt in std::mem::take(&mut block.stmts) {
            if let StatementKind::Assign {
                rvalue:
                    Rvalue::Ref {
                        mutable: true,
                        place,
                    },
                ..
            } = &stmt.kind
                && place.projection.is_empty()
                && unfreed.contains(&place.local)
            {
                let clone = json_clone_of(place.clone());
                stmts.push(assign_at(place.clone(), clone, stmt.span));
            }
            stmts.push(stmt);
        }
        block.stmts = stmts;
    }
}

/// `true` when `name` reads the element of a sequence, a deque, or a map by
/// position or key, returning the handle the container holds.
fn reads_element_by_position(name: &str) -> bool {
    name.starts_with("gos_rt_vec_get")
        || name == "gos_rt_vec_first"
        || name.starts_with("gos_rt_deque_get")
        || name.starts_with("gos_rt_deque_peek")
        || name.starts_with("gos_rt_map_get")
        || name.starts_with("gos_rt_map_or_insert")
}

/// `true` when the runtime entry `name` leaves every element a container
/// holds in place: it reads the container, adds to it, or counts it.
fn keeps_container_elements(name: &str) -> bool {
    const KEEPING: &[&str] = &[
        "gos_rt_vec_get",
        "gos_rt_vec_first",
        "gos_rt_deque_peek",
        "gos_rt_vec_len",
        "gos_rt_len",
        "gos_rt_vec_is_empty",
        "gos_rt_vec_push",
        "gos_rt_vec_unshare",
        "gos_rt_vec_reserve",
        "gos_rt_vec_set_slot_children",
        "gos_rt_vec_retain",
        "gos_rt_vec_release",
        "gos_rt_vec_free",
        "gos_rt_iter",
        "gos_rt_deque_get",
        "gos_rt_deque_len",
        "gos_rt_map_get",
        "gos_rt_map_len",
        "gos_rt_json_",
    ];
    KEEPING.iter().any(|prefix| name.starts_with(prefix))
}

/// Whether every use of the container `local` in `body` leaves the elements it
/// holds in place: it is given a value once, and after that only read, added
/// to, counted, or passed by value. A container read out of a field keeps them
/// when the value with that field is never written or passed as `&mut`, and
/// neither is anything else read out of it.
fn container_keeps_its_elements(
    body: &Body,
    tcx: &gossamer_types::TyCtxt,
    callees: &crate::opt::CalleeParams,
    local: Local,
) -> bool {
    let elements_kept = |local| uses_keep_elements(body, tcx, callees, local);
    let holder = body
        .blocks
        .iter()
        .flat_map(|b| &b.stmts)
        .find_map(|stmt| match &stmt.kind {
            StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(src)),
            } if place.local == local
                && place.projection.is_empty()
                && !src.projection.is_empty() =>
            {
                Some(src.local)
            }
            _ => None,
        });
    match holder {
        None => elements_kept(local),
        Some(holder) => {
            elements_kept(local)
                && body.blocks.iter().flat_map(|b| &b.stmts).all(|stmt| {
                    let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                        return true;
                    };
                    if place.local == holder {
                        return place.projection.is_empty();
                    }
                    match rvalue {
                        Rvalue::Use(Operand::Copy(src))
                            if src.local == holder && place.projection.is_empty() =>
                        {
                            place.local == local || elements_kept(place.local)
                        }
                        Rvalue::Ref { place, .. } => place.local != holder,
                        _ => true,
                    }
                })
                && body.blocks.iter().all(|block| match &block.terminator {
                    Terminator::Call { callee, args, .. } => {
                        args.iter().enumerate().all(|(index, arg)| {
                            !matches!(arg, Operand::Copy(place) if place.local == holder)
                                || !callees.may_write(body, tcx, callee, index)
                        })
                    }
                    _ => true,
                })
        }
    }
}

/// Whether every use of `local` itself leaves the elements it holds in place.
fn uses_keep_elements(
    body: &Body,
    tcx: &gossamer_types::TyCtxt,
    callees: &crate::opt::CalleeParams,
    local: Local,
) -> bool {
    let names = |op: &Operand| matches!(op, Operand::Copy(place) if place.local == local);
    let mut definitions = 0usize;
    for block in &body.blocks {
        for stmt in &block.stmts {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                if crate::opt::stmt_mentions_local(stmt, local) {
                    return false;
                }
                continue;
            };
            if place.local == local {
                if !place.projection.is_empty() {
                    return false;
                }
                if !matches!(rvalue, Rvalue::Use(Operand::Const(_))) {
                    definitions += 1;
                }
            }
            let kept = match rvalue {
                Rvalue::CallIntrinsic { name, args } => {
                    !args.iter().any(names) || keeps_container_elements(name)
                }
                Rvalue::Len(_) => true,
                other => !crate::opt::rvalue_mentions_local(other, local),
            };
            if !kept {
                return false;
            }
        }
        match &block.terminator {
            Terminator::Call {
                callee,
                args,
                destination,
                ..
            } => {
                if destination.local == local {
                    if !destination.projection.is_empty() {
                        return false;
                    }
                    definitions += 1;
                }
                let kept = |index: usize| match callee {
                    Operand::Const(ConstValue::Str(name)) if !callees.is_program_fn(name) => {
                        keeps_container_elements(name)
                    }
                    // A by-value argument is the callee's copy to change.
                    _ => !callees.may_write(body, tcx, callee, index),
                };
                if names(callee)
                    || args
                        .iter()
                        .enumerate()
                        .any(|(index, arg)| names(arg) && !kept(index))
                {
                    return false;
                }
            }
            Terminator::Drop { place, .. } if place.local == local => return false,
            _ => {}
        }
    }
    definitions <= 1
}

/// Whether the element the call ending block `read` takes out of a container is
/// used once, by the call ending the next block, which only looks at it:
/// `json::len(rows[i])`. Nothing between the two can change the container, so
/// the element is still in it.
fn element_only_looked_at(body: &Body, read: usize) -> bool {
    let Terminator::Call {
        destination,
        target: Some(next),
        ..
    } = &body.blocks[read].terminator
    else {
        return false;
    };
    let element = destination.local;
    let using = next.as_u32() as usize;
    let Some(block) = body.blocks.get(using) else {
        return false;
    };
    let Terminator::Call {
        callee: Operand::Const(ConstValue::Str(name)),
        args,
        destination: answer,
        ..
    } = &block.terminator
    else {
        return false;
    };
    let plain = |stmt: &Statement| match &stmt.kind {
        StatementKind::Assign { rvalue, .. } => !matches!(rvalue, Rvalue::CallIntrinsic { .. }),
        StatementKind::Nop => true,
        _ => false,
    };
    let names = |operand: &Operand| matches!(operand, Operand::Copy(p) if p.local == element);
    looks_at_json(name)
        && answer.local != element
        && args.iter().filter(|arg| names(arg)).count() == 1
        && block.stmts.iter().all(plain)
        && body.blocks.iter().enumerate().all(|(index, other)| {
            other
                .stmts
                .iter()
                .all(|stmt| !crate::opt::stmt_mentions_local(stmt, element))
                && (index == using
                    || index == read
                    || !crate::opt::term_mentions_local(&other.terminator, element))
        })
}

/// Whether the runtime entry `name` reads the `json::Value` it is given and
/// keeps nothing of it: what it returns is a number, a flag, or a copy.
fn looks_at_json(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_json_len"
            | "gos_rt_json_len_opt"
            | "gos_rt_json_is_null"
            | "gos_rt_json_as_i64"
            | "gos_rt_json_as_i64_opt"
            | "gos_rt_json_as_u64_opt"
            | "gos_rt_json_as_f64"
            | "gos_rt_json_as_f64_opt"
            | "gos_rt_json_as_bool"
            | "gos_rt_json_as_bool_opt"
            | "gos_rt_json_as_str"
            | "gos_rt_json_as_str_opt"
    )
}

/// Gives a `json::Value` read out of a container a new handle when the frame
/// may take that element out of the container afterwards.
///
/// `let first = rows[0]` reads the handle `rows` holds, and `rows[0] = other`
/// frees it. Where every use of the container leaves its elements in place,
/// the read stays a borrow.
fn own_elements_of_written_containers(
    body: &mut Body,
    tcx: &gossamer_types::TyCtxt,
    callees: &crate::opt::CalleeParams,
) {
    use gossamer_types::TyKind;
    let is_json = |body: &Body, local: Local| {
        matches!(
            tcx.kind_of(body.locals[local.0 as usize].ty),
            TyKind::JsonValue
        )
    };
    // An `Option<json::Value>` such a read returns has the same handle.
    let carries_json =
        |body: &Body, local: Local| carries_json(tcx, body.locals[local.0 as usize].ty);
    let mut keeps: std::collections::HashMap<Local, bool> = std::collections::HashMap::new();
    let mut sites: Vec<usize> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            destination,
            target: Some(_),
        } = &block.terminator
        else {
            continue;
        };
        let Some(Operand::Copy(container)) = args.first() else {
            continue;
        };
        if !reads_element_by_position(name)
            || !container.projection.is_empty()
            || !destination.projection.is_empty()
            || !(is_json(body, destination.local) || carries_json(body, destination.local))
        {
            continue;
        }
        let kept = *keeps
            .entry(container.local)
            .or_insert_with(|| container_keeps_its_elements(body, tcx, callees, container.local));
        if !kept && !element_only_looked_at(body, bi) {
            sites.push(bi);
        }
    }
    for bi in sites {
        let Terminator::Call {
            destination,
            target: Some(next),
            ..
        } = &body.blocks[bi].terminator
        else {
            continue;
        };
        let (element, next) = (destination.local, *next);
        let read = Local(u32::try_from(body.locals.len()).expect("local overflow"));
        body.locals.push(LocalDecl {
            ty: body.locals[element.0 as usize].ty,
            debug_name: None,
            mutable: false,
            region: false,
        });
        // The copy runs on the edge out of the read, so another way into the
        // next block does not run it.
        let copy = BlockId(u32::try_from(body.blocks.len()).expect("block overflow"));
        let span = body.blocks[bi].span;
        let mut block = body.blocks[bi].clone();
        block.id = copy;
        let owning = if is_json(body, element) {
            "gos_rt_json_clone"
        } else {
            "gos_rt_json_own_payload"
        };
        block.stmts = vec![Statement {
            kind: StatementKind::Assign {
                place: Place::local(element),
                rvalue: Rvalue::CallIntrinsic {
                    name: owning,
                    args: vec![Operand::Copy(Place::local(read))],
                },
            },
            span,
            inlined: None,
        }];
        block.terminator = Terminator::Goto { target: next };
        body.blocks.push(block);
        if let Terminator::Call {
            destination,
            target,
            ..
        } = &mut body.blocks[bi].terminator
        {
            *destination = Place::local(read);
            *target = Some(copy);
        }
    }
}

/// One run of [`insert_json_frees`]. Returns the copies that need a new handle,
/// as `(block, statement)`, having changed nothing: a copy of a value something
/// else holds into a local that also gets new values, and a copy of a value that
/// is used elsewhere too. With none, inserts the frees and returns an empty list.
fn json_frees_pass(body: &mut Body, tcx: &gossamer_types::TyCtxt) -> Vec<(usize, usize)> {
    use gossamer_types::TyKind;
    let n_locals = body.locals.len();
    let arity = body.arity as usize;
    let mut candidate = vec![false; n_locals];
    // A carrier local whose `Some` / `Ok` payload is a handle owns that
    // handle: `json::get(v, k)` mints one per call and the arm is the only
    // thing naming it, so the give-back is the carrier's rather than a
    // separate local's.
    let mut is_carrier = vec![false; n_locals];
    let mut any = false;
    for i in (arity + 1)..n_locals {
        if body.locals[i].region {
            continue;
        }
        match tcx.kind_of(body.locals[i].ty) {
            TyKind::JsonValue => {
                candidate[i] = true;
                any = true;
            }
            TyKind::Adt { def, substs }
                if (def.local == u32::MAX || def.local == u32::MAX - 1)
                    && substs
                        .types()
                        .first()
                        .is_some_and(|p| matches!(tcx.kind_of(*p), TyKind::JsonValue)) =>
            {
                candidate[i] = true;
                is_carrier[i] = true;
                any = true;
            }
            _ => {}
        }
    }
    if !any {
        return Vec::new();
    }
    let is_json_rt = json_runtime_entry;
    // Entries that read a carrier's arm and hand nothing of its payload out.
    let carrier_query = |name: &str| {
        matches!(
            name,
            "gos_rt_result_is_ok" | "gos_rt_result_is_err" | "gos_rt_result_disc"
        )
    };
    // Combinators that hand the payload to a closure, as (carrier, env)
    // argument positions. `filter` is deliberately absent: it answers the very
    // payload it was given.
    let combinator_slots = |name: &str| -> Option<(usize, usize)> {
        match name {
            "gos_rt_option_and_then" | "gos_rt_result_and_then" | "gos_rt_result_map" => {
                Some((0, 1))
            }
            "gos_rt_option_map_i64" => Some((1, 0)),
            _ => None,
        }
    };
    // The closure each env local carries, from the `gos_fn_addr` the lowering
    // stores at offset 8. An env written with more than one closure answers
    // `None`, so a reused env is judged as unknown rather than as the last
    // name written into it.
    let closure_of_env = {
        let mut fn_addr: std::collections::HashMap<u32, &str> = std::collections::HashMap::new();
        let mut const_int: std::collections::HashMap<u32, i128> = std::collections::HashMap::new();
        for block in &body.blocks {
            for stmt in &block.stmts {
                let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                    continue;
                };
                match rvalue {
                    Rvalue::CallIntrinsic { name, args } if *name == "gos_fn_addr" => {
                        if let Some(Operand::Const(ConstValue::Str(n))) = args.first() {
                            fn_addr.insert(place.local.0, n.as_str());
                        }
                    }
                    Rvalue::Use(Operand::Const(ConstValue::Int(n))) => {
                        const_int.insert(place.local.0, *n);
                    }
                    _ => {}
                }
            }
        }
        // The callable slot the closure lowering writes: offset 8 of the env
        // block, spelled either as a literal or as a local holding it.
        let is_callable_slot = |op: &Operand| match op {
            Operand::Const(ConstValue::Int(n)) => *n == 8,
            Operand::Copy(p) => const_int.get(&p.local.0) == Some(&8),
            _ => false,
        };
        let mut env: std::collections::HashMap<u32, Option<&str>> =
            std::collections::HashMap::new();
        for block in &body.blocks {
            for stmt in &block.stmts {
                let StatementKind::Assign { rvalue, .. } = &stmt.kind else {
                    continue;
                };
                let Rvalue::CallIntrinsic { name, args } = rvalue else {
                    continue;
                };
                if *name != "gos_store" {
                    continue;
                }
                let [Operand::Copy(target), offset, Operand::Copy(value)] = args.as_slice() else {
                    continue;
                };
                if !is_callable_slot(offset) {
                    continue;
                }
                let stored = fn_addr.get(&value.local.0).copied();
                env.entry(target.local.0)
                    .and_modify(|slot| {
                        if *slot != stored {
                            *slot = None;
                        }
                    })
                    .or_insert(stored);
            }
        }
        env
    };
    let combinator_borrows = |name: &str, args: &[Operand], local: u32| -> bool {
        let Some((carrier_idx, env_idx)) = combinator_slots(name) else {
            return false;
        };
        if !matches!(args.get(carrier_idx), Some(Operand::Copy(p)) if p.local.0 == local) {
            return false;
        }
        let Some(Operand::Copy(env)) = args.get(env_idx) else {
            return false;
        };
        closure_of_env
            .get(&env.local.0)
            .copied()
            .flatten()
            .is_some()
    };
    // A handle read out of a container is the container's, not the frame's:
    // the container hands back the slot's word and reclaims it at its own
    // death, so freeing it here would give the same handle back twice. A
    // `gos_load` reads a word out of an aggregate (a tuple or struct element
    // a loop destructures), whose owner reclaims it the same way.
    let borrows_from_container = reads_container_handle;
    // A handle read through a borrowed carrier is borrowed too: unwrapping or
    // extracting the payload of a `map.get(k)` answers the container's own
    // handle, so the frame holds no share of it to give back. A payload read
    // out of a carrier that is read again - on a later iteration, or by its
    // own release - is a borrow of that carrier's handle as well; ownership
    // moves when the carrier is dead after the extraction, or when the
    // lowering consumes it by resetting it to an empty `Err` right after.
    let resets = |stmt: Option<&Statement>, carrier: u32| {
        matches!(
            stmt.map(|s| &s.kind),
            Some(StatementKind::Assign {
                place,
                rvalue: Rvalue::CallIntrinsic { name, args },
            }) if place.local.0 == carrier
                && place.projection.is_empty()
                && *name == "gos_rt_result_new"
                && args.iter().all(|a| matches!(a, Operand::Const(_)))
        )
    };
    let carrier_arg = |args: &[Operand]| match args.first() {
        Some(Operand::Copy(p)) if p.projection.is_empty() => Some(p.local.0),
        _ => None,
    };
    // Reads that take a handle out of a carrier the frame keeps only to give
    // back its other arm: `(block, statement, carrier, handle)`. The carrier
    // is emptied right after such a read, so its own release finds nothing.
    let mut taken: Vec<(usize, usize, u32, usize)> = Vec::new();
    let borrowed = {
        let mut borrowed = vec![false; n_locals];
        for (bi, block) in body.blocks.iter().enumerate() {
            for (si, stmt) in block.stmts.iter().enumerate() {
                if let StatementKind::Assign {
                    place,
                    rvalue: Rvalue::CallIntrinsic { name, args },
                } = &stmt.kind
                    && place.projection.is_empty()
                    && (place.local.0 as usize) < n_locals
                    && extracts_payload(name)
                    && let Some(carrier) = carrier_arg(args)
                    && !resets(block.stmts.get(si + 1), carrier)
                    && (*name == UNWRAP_OR
                        || reads_boxed_carrier(name)
                        || (1..=body.arity).contains(&carrier)
                        || !stmt_is_last_use(body, bi, si, Local(carrier)))
                {
                    let handle = place.local.0 as usize;
                    // A `Result<json::Value, E>` whose `E` is a struct is
                    // released at every exit for that struct's sake. Such a
                    // release never reaches a handle, so a handle read out
                    // before it, with no other read after, is the frame's.
                    let takes_handle = *name == "gos_rt_result_payload"
                        && (carrier as usize) < n_locals
                        && is_carrier[carrier as usize]
                        && matches!(tcx.kind_of(body.locals[handle].ty), TyKind::JsonValue)
                        && handle_read_is_last(body, bi, si, Local(carrier));
                    if takes_handle {
                        taken.push((bi, si, carrier, handle));
                    } else {
                        borrowed[handle] = true;
                    }
                }
            }
            if let Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                args,
                destination,
                target,
                ..
            } = &block.terminator
                && destination.projection.is_empty()
                && (destination.local.0 as usize) < n_locals
                && extracts_payload(name)
                && let Some(carrier) = carrier_arg(args)
            {
                let consumed = target.is_some_and(|t| {
                    body.blocks
                        .get(t.0 as usize)
                        .is_some_and(|next| resets(next.stmts.first(), carrier))
                });
                if name == UNWRAP_OR
                    || reads_boxed_carrier(name)
                    || (!consumed
                        && ((1..=body.arity).contains(&carrier)
                            || !terminator_is_last_use(body, bi, Local(carrier))))
                {
                    borrowed[destination.local.0 as usize] = true;
                }
            }
        }
        let reads_carrier =
            |name: &str| name.starts_with("gos_rt_option_") || name.starts_with("gos_rt_result_");
        let mut changed = true;
        while changed {
            changed = false;
            let mut mark = |i: usize, borrowed: &mut Vec<bool>| {
                if i < n_locals && !borrowed[i] {
                    borrowed[i] = true;
                    changed = true;
                }
            };
            let from_borrowed = |args: &[Operand], borrowed: &[bool]| {
                args.iter().any(|a| {
                    matches!(a, Operand::Copy(p)
                        if (p.local.0 as usize) < n_locals && borrowed[p.local.0 as usize])
                })
            };
            for block in &body.blocks {
                for stmt in &block.stmts {
                    let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                        continue;
                    };
                    if !place.projection.is_empty() {
                        continue;
                    }
                    let dest = place.local.0 as usize;
                    let is_borrowed = match rvalue {
                        Rvalue::CallIntrinsic { name, args } => {
                            borrows_from_container(name)
                                || (reads_carrier(name) && from_borrowed(args, &borrowed))
                        }
                        Rvalue::Use(Operand::Copy(src)) => {
                            (src.local.0 as usize) < n_locals && borrowed[src.local.0 as usize]
                        }
                        _ => false,
                    };
                    if is_borrowed {
                        mark(dest, &mut borrowed);
                    }
                }
                if let Terminator::Call {
                    callee: Operand::Const(ConstValue::Str(name)),
                    args,
                    destination,
                    ..
                } = &block.terminator
                    && destination.projection.is_empty()
                    && (borrows_from_container(name)
                        || (reads_carrier(name) && from_borrowed(args, &borrowed)))
                {
                    mark(destination.local.0 as usize, &mut borrowed);
                }
            }
        }
        borrowed
    };
    let lent_inits = lent_inits_of_rebuilt_locals(body, tcx, &borrowed);
    if !lent_inits.is_empty() {
        return lent_inits;
    }
    for (i, is_borrowed) in borrowed.iter().enumerate() {
        if *is_borrowed {
            candidate[i] = false;
        }
    }
    // Whole-local handle moves (`v = Copy(tmp)` with both sides
    // JSON-typed): ownership transfers when the move is the source's
    // ONLY value read and its only such move - the destination owns
    // the handle, the source is never freed. Pre-scan to identify
    // them so the escape check below can treat the move as allowed.
    // Locals that own a handle, directly or through a carrier's arm. A move
    // hands ownership on within one class; the two are never interchangeable,
    // since one names the handle and the other names the arm holding it.
    let jv: Vec<bool> = (0..n_locals)
        .map(|i| matches!(tcx.kind_of(body.locals[i].ty), TyKind::JsonValue) || is_carrier[i])
        .collect();
    let mut value_reads = vec![0usize; n_locals];
    let mut move_edges: Vec<(usize, usize, usize, usize)> = Vec::new(); // (src, dest, bi, si)
    for (bi, block) in body.blocks.iter().enumerate() {
        let mut count_op = |op: &Operand| {
            if let Operand::Copy(p) = op
                && p.projection.is_empty()
                && (p.local.0 as usize) < n_locals
            {
                value_reads[p.local.0 as usize] += 1;
            }
        };
        for (si, stmt) in block.stmts.iter().enumerate() {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            match rvalue {
                Rvalue::Use(Operand::Copy(src)) => {
                    if place.projection.is_empty()
                        && src.projection.is_empty()
                        && (place.local.0 as usize) < n_locals
                        && (src.local.0 as usize) < n_locals
                        && jv[place.local.0 as usize]
                        && jv[src.local.0 as usize]
                        && is_carrier[place.local.0 as usize] == is_carrier[src.local.0 as usize]
                    {
                        move_edges.push((src.local.0 as usize, place.local.0 as usize, bi, si));
                    } else {
                        count_op(&Operand::Copy(src.clone()));
                    }
                }
                Rvalue::CallIntrinsic { name, args } if is_json_rt(name) => {
                    // Borrowing json-runtime args are not value reads.
                    let _ = args;
                }
                Rvalue::CallIntrinsic { args, .. } => {
                    for a in args {
                        count_op(a);
                    }
                }
                Rvalue::BinaryOp { lhs, rhs, .. } => {
                    count_op(lhs);
                    count_op(rhs);
                }
                Rvalue::UnaryOp { operand, .. } | Rvalue::Cast { operand, .. } => count_op(operand),
                Rvalue::Aggregate { operands, .. } => {
                    for a in operands {
                        count_op(a);
                    }
                }
                Rvalue::Repeat { value, .. } => count_op(value),
                Rvalue::Ref { .. } | Rvalue::Len(_) => {}
                Rvalue::Use(_) => {}
                Rvalue::StaticLoad(_) => {}
            }
        }
        if let Terminator::Call { callee, args, .. } = &block.terminator {
            let allowed = matches!(callee, Operand::Const(ConstValue::Str(n))
                if is_json_rt(n) || formats_its_arguments(n));
            if !allowed {
                for a in args {
                    count_op(a);
                }
            }
        }
    }
    // A source moves cleanly when it has exactly one outgoing move and
    // no other value reads.
    let mut moved_from = vec![false; n_locals];
    let mut move_inits: Vec<(usize, usize, usize)> = Vec::new(); // (dest, bi, si)
    {
        let mut out_moves = vec![0usize; n_locals];
        for &(src, _, _, _) in &move_edges {
            out_moves[src] += 1;
        }
        // A copy is a move when nothing reads its source again. Any other copy takes a
        // new handle, and the frame frees both.
        let mut shared: Vec<(usize, usize)> = Vec::new();
        for &(src, dest, bi, si) in &move_edges {
            let local = Local(u32::try_from(src).expect("local overflow"));
            if stmt_is_last_use(body, bi, si, local) {
                moved_from[src] = true;
                move_inits.push((dest, bi, si));
            } else if candidate[src] || is_carrier[src] {
                shared.push((bi, si));
            }
        }
        if !shared.is_empty() {
            return shared;
        }
    }
    // A handle put into the `Some` / `Ok` a function builds, or into the
    // aggregate it returns, moves there.
    let handed_at: Vec<Vec<(usize, usize)>> = {
        let mut handoffs: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n_locals];
        let mut note = |op: &Operand, site: (usize, usize)| {
            if let Operand::Copy(p) = op
                && p.projection.is_empty()
                && (p.local.0 as usize) < n_locals
                && matches!(
                    tcx.kind_of(body.locals[p.local.0 as usize].ty),
                    TyKind::JsonValue
                )
            {
                handoffs[p.local.0 as usize].push(site);
            }
        };
        for (bi, block) in body.blocks.iter().enumerate() {
            for (si, stmt) in block.stmts.iter().enumerate() {
                let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                    continue;
                };
                match rvalue {
                    Rvalue::CallIntrinsic { name, args } if *name == "gos_rt_result_new" => {
                        if let Some(payload) = args.get(1) {
                            note(payload, (bi, si));
                        }
                    }
                    Rvalue::Aggregate { operands, .. } if place.local.0 == 0 => {
                        for operand in operands {
                            note(operand, (bi, si));
                        }
                    }
                    _ => {}
                }
            }
        }
        handoffs
    };
    // A read withdraws the local unless the site allows its class: a handle
    // and a carrier reach different entry points, so each has its own verdict.
    fn check_op(
        op: &Operand,
        allowed: bool,
        allowed_carrier: bool,
        carrier: &[bool],
        c: &mut [bool],
    ) {
        if let Operand::Copy(p) = op
            && (p.local.0 as usize) < c.len()
            && c[p.local.0 as usize]
        {
            let ok = if carrier[p.local.0 as usize] {
                allowed_carrier
            } else {
                allowed
            };
            if !ok {
                c[p.local.0 as usize] = false;
            }
        }
    }
    let reloads = references_of_one_variable(body);
    // Where a carrier gives its handle away: the last read of its payload.
    let mut extracted: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n_locals];
    // Init sites per local: (block, stmt-or-terminator marker).
    let mut init_sites: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n_locals];
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            // Reads: any appearance as a Copy operand outside a
            // json-runtime call argument escapes the handle.
            match rvalue {
                Rvalue::CallIntrinsic { name, args } => {
                    let allowed = is_json_rt(name);
                    // A new reference, or a release of the error arm alone, leaves the
                    // variable the handle it had.
                    let keeps_the_handle = *name == "gos_rt_result_payload_retain"
                        || *name == "gos_rt_result_payload_release"
                            && matches!(args.get(1), Some(Operand::Const(ConstValue::Int(0))));
                    if extracts_payload(name)
                        && let Some(carrier) = carrier_arg(args)
                        && handle_read_is_last(body, bi, si, Local(carrier))
                    {
                        extracted[carrier as usize].push((bi, si));
                    }
                    let queries = carrier_query(name)
                        || extracts_payload(name)
                        || keeps_the_handle
                        || *name == "gos_rt_json_own_payload"
                        // A box counts the handle in a carrier put into it.
                        || *name == "gos_rt_result_new"
                        // A closure's environment adds a reference right after the store.
                        || *name == "gos_store_i128"
                            && block.stmts[si + 1..].iter().take(2).any(|next| {
                                matches!(
                                    &next.kind,
                                    StatementKind::Assign {
                                        rvalue: Rvalue::CallIntrinsic {
                                            name: "gos_rt_result_payload_retain",
                                            args: retained,
                                        },
                                        ..
                                    } if retained.first() == args.get(2)
                                )
                            });
                    for a in args {
                        let carrier_ok = queries
                            || matches!(a, Operand::Copy(p) if combinator_borrows(name, args, p.local.0));
                        let handed = matches!(a, Operand::Copy(p)
                            if handed_at
                                .get(p.local.0 as usize)
                                .is_some_and(|sites| sites.contains(&(bi, si))));
                        check_op(
                            a,
                            allowed || handed,
                            carrier_ok,
                            &is_carrier,
                            &mut candidate,
                        );
                    }
                }
                Rvalue::Use(op) => {
                    let clean_move = matches!(
                        op,
                        Operand::Copy(p)
                            if p.projection.is_empty()
                                && (p.local.0 as usize) < n_locals
                                && moved_from[p.local.0 as usize]
                                && place.projection.is_empty()
                                && (place.local.0 as usize) < n_locals
                                && jv[place.local.0 as usize]
                    );
                    // An array element store takes a new handle right after the copy.
                    let copied_into_slot = matches!(
                        block.stmts.get(si + 1).map(|next| &next.kind),
                        Some(StatementKind::Assign {
                            rvalue: Rvalue::CallIntrinsic {
                                name: "gos_rt_json_field_clone" | "gos_rt_result_payload_retain",
                                args,
                            },
                            ..
                        }) if !place.projection.is_empty()
                            && matches!(args.first(), Some(Operand::Copy(slot)) if slot == place)
                    );
                    check_op(
                        op,
                        clean_move || copied_into_slot,
                        clean_move || copied_into_slot,
                        &is_carrier,
                        &mut candidate,
                    );
                }
                Rvalue::BinaryOp { lhs, rhs, .. } => {
                    check_op(lhs, false, false, &is_carrier, &mut candidate);
                    check_op(rhs, false, false, &is_carrier, &mut candidate);
                }
                Rvalue::UnaryOp { operand, .. } | Rvalue::Cast { operand, .. } => {
                    check_op(operand, false, false, &is_carrier, &mut candidate);
                }
                Rvalue::Aggregate { operands, .. } => {
                    let fields =
                        aggregate_rc_field_paths(tcx, body.locals[place.local.0 as usize].ty);
                    // The return value takes its `json::Value`s as they are: its
                    // fields are the caller's from here on.
                    let acquires = place.local.0 != 0;
                    for (index, a) in operands.iter().enumerate() {
                        // The aggregate's field acquisition clones this handle
                        // into its destination slot. Its source remains owned
                        // by the frame and must be released too.
                        let cloned = fields.iter().any(|(path, kind)| {
                            (acquires && matches!(kind, FieldRcKind::Json)
                                || matches!(
                                    kind,
                                    FieldRcKind::Carrier {
                                        ok: JSON_PAYLOAD_KIND,
                                        ..
                                    }
                                ))
                                && path.as_slice() == [index as u32]
                        });
                        let handed = matches!(a, Operand::Copy(p)
                            if handed_at
                                .get(p.local.0 as usize)
                                .is_some_and(|sites| sites.contains(&(bi, si))));
                        check_op(a, cloned || handed, cloned, &is_carrier, &mut candidate);
                    }
                }
                Rvalue::Repeat { value, .. } => {
                    check_op(value, false, false, &is_carrier, &mut candidate);
                }
                // `own_values_behind_references` made the variable the one owner of its value,
                // so what a call leaves in it is still the frame's to free.
                Rvalue::Ref {
                    mutable: true,
                    place: rp,
                } if rp.projection.is_empty()
                    && (is_json_ty(tcx, body.locals[rp.local.0 as usize].ty)
                        || is_carrier[rp.local.0 as usize]) => {}
                // A container copies the element a slot reference points to.
                Rvalue::Ref {
                    mutable: false,
                    place: rp,
                } if rp.projection.is_empty()
                    && is_carrier[rp.local.0 as usize]
                    && only_copied_into_container(body, place.local) => {}
                Rvalue::Ref { place: rp, .. } => {
                    if candidate.get(rp.local.0 as usize).copied().unwrap_or(false) {
                        candidate[rp.local.0 as usize] = false;
                    }
                }
                Rvalue::Len(_) => {}
                Rvalue::StaticLoad(_) => {}
            }
            // Writes to the candidate itself.
            if place.projection.is_empty() && (place.local.0 as usize) < n_locals {
                let i = place.local.0 as usize;
                if candidate[i] {
                    match rvalue {
                        Rvalue::CallIntrinsic { name, .. } if borrows_from_container(name) => {
                            candidate[i] = false;
                        }
                        Rvalue::CallIntrinsic { .. } => init_sites[i].push((bi, si)),
                        Rvalue::Use(Operand::Const(ConstValue::Int(_))) => {}
                        // The variable's value, read back after a call given a `&mut` of it.
                        Rvalue::Use(Operand::Copy(src))
                            if src.projection.as_slice() == [crate::ir::Projection::Deref]
                                && reloads.contains(&(place.local, src.local)) => {}
                        // A move carries the source's ownership, so it hands
                        // over a free only when the source had one to give.
                        Rvalue::Use(Operand::Copy(src))
                            if src.projection.is_empty()
                                && (src.local.0 as usize) < n_locals
                                && moved_from[src.local.0 as usize] =>
                        {
                            if candidate[src.local.0 as usize] {
                                init_sites[i].push((bi, si));
                            } else {
                                candidate[i] = false;
                            }
                        }
                        _ => candidate[i] = false,
                    }
                }
            } else if !place.projection.is_empty()
                && (place.local.0 as usize) < n_locals
                && candidate[place.local.0 as usize]
            {
                candidate[place.local.0 as usize] = false;
            }
        }
        match &block.terminator {
            Terminator::Call {
                callee,
                args,
                destination,
                ..
            } => {
                let callee_name = match callee {
                    Operand::Const(ConstValue::Str(n)) => Some(n.as_str()),
                    _ => None,
                };
                // An argument to a function or a closure is a borrow: the callee takes a
                // new handle for whatever it keeps or returns
                // (`own_values_from_parameters`).
                let user_call_borrows = runs_program_code(callee);
                let allowed = callee_name
                    .is_some_and(|n| is_json_rt(n) || formats_its_arguments(n))
                    || user_call_borrows;
                let queries = callee_name.is_some_and(carrier_query);
                let extracts = callee_name.is_some_and(extracts_payload);
                if extracts
                    && callee_name != Some(UNWRAP_OR)
                    && let Some(carrier) = carrier_arg(args)
                    && handle_unread_from(body, successors_of(&block.terminator), Local(carrier))
                {
                    extracted[carrier as usize].push((bi, usize::MAX));
                }
                for a in args {
                    if let Operand::Copy(p) = a
                        && (p.local.0 as usize) < n_locals
                        && candidate[p.local.0 as usize]
                    {
                        let ok = if is_carrier[p.local.0 as usize] {
                            queries
                                || extracts
                                || user_call_borrows
                                || callee_name.is_some_and(formats_its_arguments)
                                || callee_name.is_some_and(copies_carrier_into_container)
                                || callee_name.is_some_and(sends_on_a_channel)
                                || callee_name
                                    .is_some_and(|n| combinator_borrows(n, args, p.local.0))
                        } else {
                            allowed || callee_name == Some(UNWRAP_OR)
                        };
                        if !ok {
                            candidate[p.local.0 as usize] = false;
                        }
                    }
                }
                if destination.projection.is_empty()
                    && (destination.local.0 as usize) < n_locals
                    && candidate[destination.local.0 as usize]
                {
                    if callee_name.is_some_and(borrows_from_container) {
                        candidate[destination.local.0 as usize] = false;
                    } else {
                        init_sites[destination.local.0 as usize].push((bi, usize::MAX));
                    }
                }
            }
            Terminator::SwitchInt { discriminant, .. } => {
                if let Operand::Copy(p) = discriminant
                    && (p.local.0 as usize) < n_locals
                    && candidate[p.local.0 as usize]
                {
                    candidate[p.local.0 as usize] = false;
                }
            }
            _ => {}
        }
    }
    // Where each `json::Value` local gives its value away: a move, or a value
    // put into the `Ok` or the aggregate the function returns.
    let mut given_away = handed_at;
    for &(src, _, bi, si) in &move_edges {
        if moved_from[src] {
            given_away[src].push((bi, si));
        }
    }
    for (sites, extracted) in given_away.iter_mut().zip(extracted) {
        sites.extend(extracted);
    }
    // An empty carrier has nothing to free, so only the other values count.
    let sets_a_value = |&(bi, si): &(usize, usize)| {
        !matches!(
            body.blocks[bi].stmts.get(si).map(|stmt| &stmt.kind),
            Some(StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { name: "gos_rt_result_new", args },
                ..
            }) if args.iter().all(|arg| matches!(arg, Operand::Const(_)))
        )
    };
    // A local that always gives its value away before it is set again or the
    // function returns has nothing left to free. Any other is freed at those
    // points, and cleared where it gives the value away.
    let qualified: Vec<usize> = (0..n_locals)
        .filter(|&i| {
            let values: Vec<_> = init_sites[i].iter().copied().filter(sets_a_value).collect();
            candidate[i]
                && !values.is_empty()
                && (given_away[i].is_empty()
                    || may_keep_value(body, &values, &init_sites[i], &given_away[i]))
        })
        .collect();
    if qualified.is_empty() {
        return Vec::new();
    }
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    let mut next_local = body.locals.len();
    let free_stmt = |l: usize, span: gossamer_lex::Span, next: &mut usize| -> Statement {
        let dest = Local(u32::try_from(*next).expect("local overflow"));
        *next += 1;
        let operand = Operand::Copy(Place::local(Local(u32::try_from(l).unwrap_or(0))));
        // A carrier gives back the handle its `Some` / `Ok` arm names; the
        // other arm's payload word belongs to the error value. Kind 3 is the
        // `json::Value` payload.
        let rvalue = if is_carrier[l] {
            Rvalue::CallIntrinsic {
                name: "gos_rt_result_ok_payload_release",
                args: vec![operand, Operand::Const(ConstValue::Int(3))],
            }
        } else {
            Rvalue::CallIntrinsic {
                name: "gos_rt_json_free",
                args: vec![operand],
            }
        };
        Statement {
            kind: StatementKind::Assign {
                place: Place::local(dest),
                rvalue,
            },
            span,
            inlined: None,
        }
    };
    // Per-block gap lists: stmt-index -> stmts to insert before it,
    // plus an end-of-block list for Return frees.
    let nb = body.blocks.len();
    let mut pre_gaps: Vec<Vec<(usize, Statement)>> = vec![Vec::new(); nb];
    let mut end_gaps: Vec<Vec<Statement>> = vec![Vec::new(); nb];
    for &l in &qualified {
        // Free the previous value before each re-initialising call
        // (first execution frees the zero init, which is null-safe).
        for &(bi, si) in &init_sites[l] {
            let span = body.blocks[bi].span;
            if si == usize::MAX {
                end_gaps[bi].push(free_stmt(l, span, &mut next_local));
            } else {
                pre_gaps[bi].push((si, free_stmt(l, span, &mut next_local)));
            }
        }
    }
    for (bi, block) in body.blocks.iter().enumerate() {
        if matches!(block.terminator, Terminator::Return) {
            let span = block.span;
            for &l in &qualified {
                end_gaps[bi].push(free_stmt(l, span, &mut next_local));
            }
        }
    }
    let mut handed_to_calls = Vec::new();
    for &l in &qualified {
        let mut sites = given_away[l].clone();
        sites.dedup();
        for (bi, si) in sites {
            let cleared = Place::local(Local(u32::try_from(l).expect("local overflow")));
            let nothing = Rvalue::Use(Operand::Const(ConstValue::Int(0)));
            if si == usize::MAX {
                // The call reads a copy, so that the carrier is empty before the call returns.
                handed_to_calls.push((bi, cleared, nothing));
                continue;
            }
            pre_gaps[bi].push((si + 1, assign_at(cleared, nothing, body.blocks[bi].span)));
        }
    }
    for &(bi, si, carrier, handle) in &taken {
        // A carrier that turned out to hold another holder's handle keeps it.
        if borrowed[handle] {
            continue;
        }
        pre_gaps[bi].push((
            si + 1,
            Statement {
                kind: StatementKind::Assign {
                    place: Place::local(Local(carrier)),
                    rvalue: Rvalue::CallIntrinsic {
                        name: "gos_rt_result_new",
                        args: vec![
                            Operand::Const(ConstValue::Int(1)),
                            Operand::Const(ConstValue::Int(0)),
                        ],
                    },
                },
                span: body.blocks[bi].span,
                inlined: None,
            },
        ));
    }
    for bi in (0..nb).rev() {
        pre_gaps[bi].sort_by_key(|(si, _)| std::cmp::Reverse(*si));
        let drained: Vec<(usize, Statement)> = std::mem::take(&mut pre_gaps[bi]);
        for (si, stmt) in drained {
            body.blocks[bi].stmts.insert(si, stmt);
        }
        for stmt in std::mem::take(&mut end_gaps[bi]) {
            body.blocks[bi].stmts.push(stmt);
        }
    }
    let mut call_copies = Vec::new();
    for (bi, carrier, nothing) in handed_to_calls {
        let copy = Local(u32::try_from(next_local).expect("local overflow"));
        next_local += 1;
        call_copies.push((copy, body.locals[carrier.local.0 as usize].ty));
        let span = body.blocks[bi].span;
        let source = carrier.clone();
        let block = &mut body.blocks[bi];
        block.stmts.push(assign_at(
            Place::local(copy),
            Rvalue::Use(Operand::Copy(source.clone())),
            span,
        ));
        block.stmts.push(assign_at(carrier, nothing, span));
        if let Terminator::Call { args, .. } = &mut block.terminator
            && let Some(read @ Operand::Copy(_)) = args.first_mut()
        {
            *read = Operand::Copy(Place::local(copy));
        }
    }
    // The pre-init frees below read the local's previous value; only
    // some locals get the MIR zero-init, so make it explicit for every
    // qualified local (free of null is a no-op).
    if !body.blocks.is_empty() {
        let span = body.blocks[0].span;
        for (k, &l) in qualified.iter().enumerate() {
            body.blocks[0].stmts.insert(
                k,
                Statement {
                    kind: StatementKind::Assign {
                        place: Place::local(Local(u32::try_from(l).unwrap_or(0))),
                        rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                    },
                    span,
                    inlined: None,
                },
            );
        }
    }
    for _ in body.locals.len()..next_local {
        body.locals.push(LocalDecl {
            ty: unit_ty,
            debug_name: None,
            mutable: false,
            region: false,
        });
    }
    for (copy, ty) in call_copies {
        body.locals[copy.0 as usize].ty = ty;
    }
    Vec::new()
}

/// A vector helper that reads or writes through the vector it is handed
/// without taking a share of it or keeping a pointer to it.
///
/// Such a call stands beside the value rather than between it and the local a
/// later move hands it to, so it does not make the vector's ownership
/// ambiguous.
pub(super) fn borrows_vec_receiver(name: &str) -> bool {
    if !name.starts_with("gos_rt_vec_") {
        return matches!(name, "gos_rt_len");
    }
    !matches!(
        name,
        "gos_rt_vec_free"
            | "gos_rt_vec_retain"
            | "gos_rt_vec_mark_shared"
            | "gos_rt_vec_assign"
            | "gos_rt_vec_clone"
            | "gos_rt_vec_set_slot_children"
            | "gos_rt_vec_set_elem_meta"
    )
}

/// Gives back the share a frame minted for a holder when the binding that
/// minted it is rebound.
///
/// A store into a heap object takes a share of the value it writes, and the
/// frame keeps its own. Rebinding the frame's name to the object that now
/// holds the value leaves that share with no name, so it is returned here.
pub(crate) fn release_rebound_rc_locals(body: &mut Body, tcx: &gossamer_types::TyCtxt) {
    let n_locals = body.locals.len();
    let arity = body.arity as usize;
    if n_locals == 0 {
        return;
    }
    let is_rc = |l: Local| -> bool {
        let i = l.0 as usize;
        i > arity && i < n_locals && tcx.is_rc_managed(body.locals[i].ty) && !body.locals[i].region
    };
    let bare_arg = |args: &[Operand]| -> Option<Local> {
        match args.first() {
            Some(Operand::Copy(p)) if p.projection.is_empty() => Some(p.local),
            _ => None,
        }
    };
    let mut sites: Vec<(usize, usize, Local)> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        // Locals this block minted a holder's share for, still unbalanced.
        let mut minted: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
        for (si, stmt) in block.stmts.iter().enumerate() {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            if let Rvalue::CallIntrinsic { name, args } = rvalue {
                match *name {
                    "gos_rt_rc_retain" => {
                        if let Some(l) = bare_arg(args)
                            && is_rc(l)
                        {
                            minted.insert(l.0);
                        }
                        continue;
                    }
                    "gos_rt_rc_release" => {
                        if let Some(l) = bare_arg(args) {
                            minted.remove(&l.0);
                        }
                        continue;
                    }
                    _ => {}
                }
            }
            if !place.projection.is_empty() || !minted.contains(&place.local.0) {
                continue;
            }
            // A rebinding that names another value, not one derived from the
            // local itself.
            let rebinds = match rvalue {
                Rvalue::Use(Operand::Copy(src)) => {
                    src.projection.is_empty() && src.local != place.local
                }
                _ => false,
            };
            if rebinds {
                sites.push((bi, si, place.local));
            }
            minted.remove(&place.local.0);
        }
    }
    if sites.is_empty() {
        return;
    }
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    for (bi, si, local) in sites.into_iter().rev() {
        let span = body.blocks[bi].stmts[si].span;
        let dest = Local(u32::try_from(body.locals.len()).expect("local overflow"));
        body.locals.push(LocalDecl {
            ty: unit_ty,
            debug_name: None,
            mutable: false,
            region: false,
        });
        body.blocks[bi]
            .stmts
            .insert(si, rc_call_stmt("gos_rt_rc_release", dest, local, span));
    }
}
