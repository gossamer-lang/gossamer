//! Table and response carriers, and their payload kinds.

use super::*;

/// Runtime calls that only READ the `http::Response` they are given: the box
/// they are handed does not outlive the call and is not what they answer.
///
/// Reclaiming a response is safe exactly where the frame can see its whole
/// life, and a call outside this set can hand the box on - `with_header`
/// answers the very same pointer - so a response that reaches one is left to
/// whoever ends up holding it.
pub(super) fn reads_response_only(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_http_response_status"
            | "gos_rt_http_response_body"
            | "gos_rt_http_response_raw_bytes"
            | "gos_rt_http_response_headers"
            | "gos_rt_http_response_get_header"
            | "gos_rt_http_response_content_type"
            | "gos_rt_http_response_location"
            | "gos_rt_http_response_with_field"
            | "gos_rt_http_response_free"
    )
}

/// Whether `name` builds an empty map, in the spelling of the language or of
/// the runtime. Every pass that tags, frees, or tracks a new map asks this, so
/// an ordered map is handled as a hashed one is.
pub(crate) fn constructs_map(name: &str) -> bool {
    matches!(
        bare_collection_name(name),
        "gos_rt_map_new"
            | "gos_rt_map_new_with_capacity"
            | "gos_rt_map_new_with_capacity_typed"
            | "Map::new"
            | "Map::with_capacity"
            | "HashMap::new"
            | "HashMap::with_capacity"
            | "BTreeMap::new"
    )
}

/// A collection function's name without the module path it was reached by.
fn bare_collection_name(name: &str) -> &str {
    let name = name.strip_prefix("std::").unwrap_or(name);
    name.strip_prefix("collections::").unwrap_or(name)
}

/// Whether a call of `name` answers a map the caller must free.
pub(super) fn answers_owned_map(name: &str) -> bool {
    constructs_map(name)
        || matches!(
            bare_collection_name(name),
            "gos_rt_map_clone"
                | "gos_rt_map_window"
                | "Map::from"
                | "HashMap::from"
                | "BTreeMap::from"
        )
        || name.starts_with("gos_rt_map_range_")
        || takes_element_out(name)
        || name.starts_with("gos_rt_chan_recv")
        || name.starts_with("gos_rt_chan_try_recv")
}

/// Whether `name` answers, in a carrier, an element it took out of its
/// container, which no longer holds it: a pop from a `Vec`, a deque (and so a
/// `Queue` or `Stack`), or an ordered map, or a `Vec` remove.
pub(super) fn takes_element_out(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_vec_pop_opt"
            | "gos_rt_vec_remove_safe"
            | "gos_rt_deque_pop_front"
            | "gos_rt_deque_pop_back"
    ) || name.starts_with("gos_rt_map_pop")
}

/// The `gos_rt_result_payload_release` kind of a table payload - `5` a `Map`,
/// `6` a `Set`, `7` a `Deque` / `Queue` / `Stack`, `9` a heap - or `None` for
/// any other type. A carrier holding one owns it outright.
pub(crate) fn table_payload_kind(
    tcx: &gossamer_types::TyCtxt,
    ty: gossamer_types::Ty,
) -> Option<i64> {
    match tcx.kind_of(ty) {
        gossamer_types::TyKind::HashMap { .. } => Some(5),
        _ => match handle_container(tcx, ty) {
            Some(HandleContainer::Set) => Some(6),
            Some(HandleContainer::Deque) => Some(7),
            Some(HandleContainer::Heap) => Some(9),
            None => None,
        },
    }
}

/// Whether a carrier payload kind names a table (see [`table_payload_kind`]).
pub(super) const fn is_table_kind(kind: i64) -> bool {
    matches!(kind, 5..=7 | 9)
}

/// Whether a call of `callee` runs a function or a closure of the program,
/// rather than an entry of the runtime.
pub(super) fn runs_program_code(callee: &Operand) -> bool {
    match callee {
        // A call through a local runs a closure or a function named as a value.
        Operand::FnRef { .. } | Operand::Copy(_) => true,
        Operand::Const(ConstValue::Str(s)) => {
            (!s.starts_with("gos_rt_") && !s.starts_with("__"))
                || s.starts_with(gossamer_hir::LIFTED_CLOSURE_PREFIX)
        }
        Operand::Const(_) => false,
    }
}

/// The free for a `Set`, deque, or heap a Gossamer function or closure
/// answers: always the caller's own, one the callee built or the copy it makes
/// of one it was lent (see `copy_returned_lent_tables`).
fn answered_table_free(
    tcx: &gossamer_types::TyCtxt,
    ty: gossamer_types::Ty,
    callee: &Operand,
) -> Option<&'static str> {
    if !runs_program_code(callee) {
        return None;
    }
    match handle_container(tcx, ty)? {
        HandleContainer::Set => Some("gos_rt_set_free"),
        HandleContainer::Deque => Some("gos_rt_deque_free"),
        HandleContainer::Heap => Some("gos_rt_vec_free"),
    }
}

/// The `(retain, free)` pair that counts the holders of a table, or `None` for
/// any other type.
pub(super) fn table_share_helpers(
    tcx: &gossamer_types::TyCtxt,
    ty: gossamer_types::Ty,
) -> Option<(&'static str, &'static str)> {
    match table_payload_kind(tcx, ty)? {
        5 => Some(("gos_rt_map_retain", "gos_rt_map_free")),
        6 => Some(("gos_rt_set_retain", "gos_rt_set_free")),
        7 => Some(("gos_rt_deque_retain", "gos_rt_deque_free")),
        _ => Some(("gos_rt_vec_retain", "gos_rt_vec_free")),
    }
}

/// Gives every table read out of an `Option` or a `Result` a share of its own,
/// so the binding frees what it holds and the carrier keeps the rest.
///
/// A binding the program writes takes a copy instead: writes to it must not
/// reach the carrier's table.
pub(super) fn share_extracted_tables(body: &mut Body, tcx: &gossamer_types::TyCtxt) {
    let n_locals = body.locals.len();
    // A temporary whose value is copied into a `mut` binding is written there.
    let mut written: Vec<bool> = body.locals.iter().map(|decl| decl.mutable).collect();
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
                && written[place.local.0 as usize]
                && !written[src.local.0 as usize]
            {
                written[src.local.0 as usize] = true;
                changed = true;
            }
        }
    }
    let helper = |local: Local| -> Option<&'static str> {
        let i = local.0 as usize;
        let ty = body.locals.get(i)?.ty;
        let (share, _) = table_share_helpers(tcx, ty)?;
        if written[i] {
            return super::value_field_kind(tcx, ty)?
                .value_container_helpers()
                .map(|(copy, _)| copy);
        }
        Some(share)
    };
    let mut sites: Vec<(usize, usize, Local, &'static str)> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            if let StatementKind::Assign {
                place,
                rvalue:
                    Rvalue::CallIntrinsic {
                        name: "gos_rt_result_payload",
                        ..
                    },
            } = &stmt.kind
                && place.projection.is_empty()
                && let Some(name) = helper(place.local)
            {
                sites.push((bi, si + 1, place.local, name));
            }
        }
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            destination,
            target: Some(target),
            ..
        } = &block.terminator
            && moves_table_carrier(name)
            && destination.projection.is_empty()
            && let Some(name) = helper(destination.local)
        {
            sites.push((target.0 as usize, 0, destination.local, name));
        }
    }
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    sites.sort_by_key(|&(bi, si, _, _)| (bi, si));
    for (bi, si, local, name) in sites.into_iter().rev() {
        let dest = Local(u32::try_from(body.locals.len()).expect("local overflow"));
        body.locals.push(LocalDecl {
            ty: unit_ty,
            debug_name: None,
            mutable: false,
            region: false,
        });
        let span = body.blocks[bi].span;
        body.blocks[bi].stmts.insert(
            si,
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
            },
        );
    }
}

/// The free a table payload's binding owes, or `None` for a non-table type.
pub(super) fn table_free(
    tcx: &gossamer_types::TyCtxt,
    ty: gossamer_types::Ty,
) -> Option<&'static str> {
    match table_payload_kind(tcx, ty)? {
        5 => Some("gos_rt_map_free"),
        6 => Some("gos_rt_set_free"),
        9 => Some("gos_rt_vec_free"),
        _ => Some("gos_rt_deque_free"),
    }
}

/// Whether a call's answer is a carrier whose table the caller owns: a
/// Gossamer function hands its caller the carrier it answers, and a receive,
/// pop, or remove hands over a table its source no longer holds.
pub(super) fn answers_owned_table_carrier(
    callee: &Operand,
    user_fn_names: &std::collections::HashSet<String>,
) -> bool {
    match callee {
        // A function named directly, or a closure called through its `Fn`
        // value: either answers a value of its own.
        Operand::FnRef { .. } | Operand::Copy(_) => true,
        // A Gossamer function called by name: a method, or one the compiler
        // writes (a decode root).
        Operand::Const(ConstValue::Str(name)) => {
            user_fn_names.contains(name.as_str())
                || takes_element_out(name)
                || answers_replaced_map_value(name)
                || hands_over_element(name)
                || name.starts_with("gos_rt_chan_recv")
                || name.starts_with("gos_rt_chan_try_recv")
                || name == "gos_rt_join"
        }
        Operand::Const(_) => false,
    }
}

/// Whether `name` answers a carrier holding a value made for the caller: the
/// element an iterator's advance yields, or what a `find_map` callback answers.
fn hands_over_element(name: &str) -> bool {
    name.starts_with("gos_rt_lazy_iter_next_") || name.starts_with("gos_rt_iter_find_map_")
}

/// A map insert answering the value it replaced, which the caller owns.
fn answers_replaced_map_value(name: &str) -> bool {
    name.starts_with("gos_rt_map_insert") && name.ends_with("_opt")
}

/// Runtime entries that answer their carrier argument's table arm unchanged in
/// a carrier of their own: `opt.ok_or(e)` and `opt.ok_or_else(f)`.
pub(super) fn passes_table_through(name: &str) -> bool {
    matches!(name, "gos_rt_result_ok_or" | "gos_rt_result_ok_or_else")
}

/// Runtime entries that read a table carrier and keep nothing of it:
/// `unwrap_or` on an `Option<Map>` answers a map of the caller's own.
pub(super) fn reads_table_carrier(name: &str) -> bool {
    name == "gos_rt_result_unwrap_or_map"
}

/// Runtime entries that answer the table a carrier holds, or a fallback, as it
/// stands. The answer takes a share of its own (`share_extracted_tables`).
pub(super) fn moves_table_carrier(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_option_unwrap"
            | "gos_rt_result_unwrap"
            | "gos_rt_option_expect"
            | "gos_rt_result_expect"
            | "gos_rt_result_unwrap_or"
    )
}

/// The carriers this frame owns, by local: their table payloads are the
/// frame's own.
///
/// A channel receive hands over a table of its own, and so does a Gossamer
/// call. A copy of such a carrier carries that with it. Any other carrier - a parameter, or a `get` on a container - lends its
/// payload.
pub(super) fn frame_owned_carriers(
    body: &Body,
    user_fn_names: &std::collections::HashSet<String>,
) -> Vec<bool> {
    let n_all = body.locals.len();
    let mut owned_carrier = vec![false; n_all];
    for block in &body.blocks {
        if let Terminator::Call {
            callee,
            destination,
            ..
        } = &block.terminator
            && destination.projection.is_empty()
            && (destination.local.0 as usize) < n_all
            && answers_owned_table_carrier(callee, user_fn_names)
        {
            owned_carrier[destination.local.0 as usize] = true;
        }
    }
    loop {
        let mut changed = false;
        for stmt in body.blocks.iter().flat_map(|b| &b.stmts) {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(src)),
            } = &stmt.kind
                && place.projection.is_empty()
                && src.projection.is_empty()
                && (place.local.0 as usize) < n_all
                && (src.local.0 as usize) < n_all
                && owned_carrier[src.local.0 as usize]
                && !owned_carrier[place.local.0 as usize]
            {
                owned_carrier[place.local.0 as usize] = true;
                changed = true;
            }
        }
        for block in &body.blocks {
            if let Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                args,
                destination,
                ..
            } = &block.terminator
                && passes_table_through(name)
                && destination.projection.is_empty()
                && (destination.local.0 as usize) < n_all
                && !owned_carrier[destination.local.0 as usize]
                && matches!(args.first(), Some(Operand::Copy(src))
                    if src.projection.is_empty()
                        && (src.local.0 as usize) < n_all
                        && owned_carrier[src.local.0 as usize])
            {
                owned_carrier[destination.local.0 as usize] = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    owned_carrier
}

/// Adds a reference for the caller to each table a body returns out of a
/// variable that is assigned more than once, or that only some paths return.
/// Returns those variables.
///
/// The function then releases the variable's tables on every path: each one when
/// the next replaces it, and the last at the return.
fn share_returned_rebound_tables(
    body: &mut Body,
    tcx: &gossamer_types::TyCtxt,
) -> std::collections::HashSet<Local> {
    let Some((share, _)) = table_share_helpers(tcx, body.locals[0].ty) else {
        return std::collections::HashSet::new();
    };
    let mut definitions = vec![0usize; body.locals.len()];
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign { place, rvalue } = &stmt.kind
                && place.projection.is_empty()
                && !matches!(rvalue, Rvalue::Use(Operand::Const(_)))
            {
                definitions[place.local.0 as usize] += 1;
            }
        }
        if let Terminator::Call { destination, .. } = &block.terminator
            && destination.projection.is_empty()
        {
            definitions[destination.local.0 as usize] += 1;
        }
    }
    // `if c { return q }` leaves `q` to this function on the other path. A vector
    // there is freed by `gos_rt_vec_free_unless_returned`.
    let counts_partial_returns =
        super::param_reads::table_clone_symbol(tcx, body.locals[0].ty).is_some();
    let mut returned: Vec<Option<Local>> = Vec::new();
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign { place, rvalue } = &stmt.kind
                && *place == Place::local(Local::RETURN)
            {
                returned.push(match rvalue {
                    Rvalue::Use(Operand::Copy(src)) if src.projection.is_empty() => Some(src.local),
                    _ => None,
                });
            }
        }
        if let Terminator::Call { destination, .. } = &block.terminator
            && *destination == Place::local(Local::RETURN)
        {
            returned.push(None);
        }
    }
    let returned_on_some_paths =
        |table: Local| counts_partial_returns && returned.iter().any(|other| *other != Some(table));
    let mut sites: Vec<(usize, usize, Local)> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(src)),
            } = &stmt.kind
                && *place == Place::local(Local::RETURN)
                && src.projection.is_empty()
                && src.local.0 > body.arity
                // The variable a set literal is built in has no set type.
                && (counts_partial_returns
                    || body.locals[src.local.0 as usize].ty == body.locals[0].ty)
                && (definitions[src.local.0 as usize] > 1 || returned_on_some_paths(src.local))
            {
                sites.push((bi, si, src.local));
            }
        }
    }
    if sites.is_empty() {
        return std::collections::HashSet::new();
    }
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    for &(bi, si, table) in sites.iter().rev() {
        let sink = Local(u32::try_from(body.locals.len()).expect("local overflow"));
        body.locals.push(LocalDecl {
            ty: unit_ty,
            debug_name: None,
            mutable: false,
            region: false,
        });
        let block = &mut body.blocks[bi];
        let span = block.stmts[si].span;
        block.stmts.insert(
            si + 1,
            Statement {
                kind: StatementKind::Assign {
                    place: Place::local(sink),
                    rvalue: Rvalue::CallIntrinsic {
                        name: share,
                        args: vec![Operand::Copy(Place::local(table))],
                    },
                },
                span,
                inlined: None,
            },
        );
    }
    sites.into_iter().map(|(_, _, table)| table).collect()
}

/// Whether every value a return finds in the return slot was copied there from a
/// parameter and counted for the caller: the last write of the slot on each path
/// that reaches the return.
fn returns_counted_parameter(
    body: &Body,
    predecessors: &[Vec<usize>],
    return_block: usize,
) -> bool {
    let arity = body.arity as usize;
    let last_write = |block: &BasicBlock| -> Option<bool> {
        block.stmts.iter().enumerate().rev().find_map(|(at, stmt)| {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                return None;
            };
            if *place != Place::local(Local::RETURN) {
                return None;
            }
            let Rvalue::Use(Operand::Copy(src)) = rvalue else {
                return Some(false);
            };
            let parameter =
                src.projection.is_empty() && (1..=arity).contains(&(src.local.0 as usize));
            let counted = block.stmts[at + 1..].iter().any(|next| {
                matches!(&next.kind, StatementKind::Assign {
                        rvalue: Rvalue::CallIntrinsic { name: "gos_rt_vec_retain", args },
                        ..
                    } if matches!(args.as_slice(), [Operand::Copy(shared)]
                        if shared == src || *shared == Place::local(Local::RETURN)))
            });
            Some(parameter && counted)
        })
    };
    let mut seen = vec![false; body.blocks.len()];
    let mut pending = vec![return_block];
    seen[return_block] = true;
    while let Some(bi) = pending.pop() {
        match last_write(&body.blocks[bi]) {
            Some(true) => continue,
            Some(false) => return false,
            None => {}
        }
        if bi == 0 {
            return false;
        }
        for &pred in &predecessors[bi] {
            if matches!(&body.blocks[pred].terminator, Terminator::Call { destination, .. }
                if destination.local == Local::RETURN)
            {
                return false;
            }
            if !std::mem::replace(&mut seen[pred], true) {
                pending.push(pred);
            }
        }
    }
    true
}

/// Releases a frame's reference to a vector at each return that already counted
/// the returned value for the caller, even when that is the same vector.
pub(crate) fn free_owners_beside_returned_parameters(body: &mut Body) {
    let mut predecessors = vec![Vec::new(); body.blocks.len()];
    for (bi, block) in body.blocks.iter().enumerate() {
        for succ in successors_of(&block.terminator) {
            predecessors[succ].push(bi);
        }
    }
    for bi in 0..body.blocks.len() {
        if !matches!(body.blocks[bi].terminator, Terminator::Return)
            || !returns_counted_parameter(body, &predecessors, bi)
        {
            continue;
        }
        for stmt in &mut body.blocks[bi].stmts {
            if let StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { name, args },
                ..
            } = &mut stmt.kind
                && *name == "gos_rt_vec_free_unless_returned"
            {
                *name = "gos_rt_vec_free";
                args.truncate(1);
            }
        }
    }
}

/// A variable that takes a table from more than one place, and the variable one
/// of those tables is copied from.
pub(crate) struct MergedTable {
    into: Local,
    from: Local,
}

/// Rewrites each table copy into a variable that several paths set, when one of
/// them reads the table out of an `Option` or a `Result`, or copies a variable
/// that several paths set: `let m = match found { Some(m) => m, None => other }`.
///
/// Which variable releases the table depends on the path, so `m` has a reference
/// for each table it is given. The copies become clones here, which the release
/// passes free like any other new table. [`count_merged_tables`] turns each back
/// into a copy with an added reference.
fn clone_merged_tables(body: &mut Body, tcx: &gossamer_types::TyCtxt) -> Vec<MergedTable> {
    let n = body.locals.len();
    let arity = body.arity as usize;
    let mut definitions = vec![0u32; n];
    let mut other_definition = vec![false; n];
    let mut sources: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut extracted = vec![false; n];
    for block in &body.blocks {
        for stmt in &block.stmts {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            let d = place.local.0 as usize;
            if !place.projection.is_empty() {
                continue;
            }
            match rvalue {
                Rvalue::Use(Operand::Const(ConstValue::Int(0))) => continue,
                Rvalue::Use(Operand::Copy(src)) if src.projection.is_empty() => {
                    sources[d].push(src.local.0 as usize);
                }
                Rvalue::CallIntrinsic {
                    name: "gos_rt_result_payload",
                    ..
                } => {
                    extracted[d] = true;
                    other_definition[d] = true;
                }
                _ => other_definition[d] = true,
            }
            definitions[d] += 1;
        }
        if let Terminator::Call {
            callee,
            destination,
            ..
        } = &block.terminator
            && destination.projection.is_empty()
        {
            let d = destination.local.0 as usize;
            definitions[d] += 1;
            if let Operand::Const(ConstValue::Str(name)) = callee {
                extracted[d] |= moves_table_carrier(name);
                other_definition[d] |= returns_borrowed_pointer(name);
            }
        }
    }
    let same_table = |a: usize, b: usize| body.locals[a].ty == body.locals[b].ty;
    let varies_by_path = |from: usize| {
        let mut at = from;
        for _ in 0..8 {
            if extracted[at] || definitions[at] > 1 {
                return true;
            }
            match sources[at].as_slice() {
                [only] if definitions[at] == 1 => at = *only,
                _ => return false,
            }
        }
        false
    };
    let merged: Vec<bool> = (0..n)
        .map(|i| {
            i > arity
                && definitions[i] > 1
                && !other_definition[i]
                && !body.locals[i].region
                && super::param_reads::table_clone_symbol(tcx, body.locals[i].ty).is_some()
                && sources[i]
                    .iter()
                    .all(|&from| from != i && same_table(from, i) && !sources[from].contains(&i))
                && sources[i].iter().any(|&from| varies_by_path(from))
        })
        .collect();
    let mut out = Vec::new();
    let mut bi = 0;
    while bi < body.blocks.len() {
        let site = body.blocks[bi].stmts.iter().position(|stmt| {
            matches!(&stmt.kind, StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(src)),
            } if place.projection.is_empty()
                && src.projection.is_empty()
                && merged[place.local.0 as usize])
        });
        if let Some(si) = site
            && let StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(src)),
            } = &body.blocks[bi].stmts[si].kind
            && let Some(clone) =
                super::param_reads::table_clone_symbol(tcx, body.locals[place.local.0 as usize].ty)
        {
            let (into, from) = (place.local, src.local);
            let next = BlockId(u32::try_from(body.blocks.len()).expect("block index fits in u32"));
            let block = &mut body.blocks[bi];
            let rest = block.stmts.split_off(si + 1);
            block.stmts.pop();
            let terminator = std::mem::replace(
                &mut block.terminator,
                Terminator::Call {
                    callee: Operand::Const(ConstValue::Str(clone.to_string())),
                    args: vec![Operand::Copy(Place::local(from))],
                    destination: Place::local(into),
                    target: Some(next),
                },
            );
            let after = BasicBlock {
                id: next,
                stmts: rest,
                terminator,
                span: block.span,
                terminator_span: block.terminator_span.take(),
                terminator_inlined: block.terminator_inlined.clone(),
            };
            body.blocks.push(after);
            out.push(MergedTable { into, from });
        }
        bi += 1;
    }
    out
}

/// Turns each clone [`clone_merged_tables`] left into a copy of the table and an
/// added reference.
pub(crate) fn count_merged_tables(
    body: &mut Body,
    tcx: &gossamer_types::TyCtxt,
    merged: &[MergedTable],
) {
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    for table in merged {
        let ty = body.locals[table.into.0 as usize].ty;
        let (Some((retain, _)), Some(clone)) = (
            table_share_helpers(tcx, ty),
            super::param_reads::table_clone_symbol(tcx, ty),
        ) else {
            continue;
        };
        let from = Operand::Copy(Place::local(table.from));
        let sink = Local(u32::try_from(body.locals.len()).expect("local index fits in u32"));
        let Some((block, target)) = body.blocks.iter_mut().find_map(|block| {
            let Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                args,
                destination,
                target: Some(target),
            } = &block.terminator
            else {
                return None;
            };
            let target = *target;
            (name == clone
                && *destination == Place::local(table.into)
                && args.as_slice() == [from.clone()])
            .then_some((block, target))
        }) else {
            continue;
        };
        let span = block.span;
        let assign = |place: Place, rvalue: Rvalue| Statement {
            kind: StatementKind::Assign { place, rvalue },
            span,
            inlined: None,
        };
        block.stmts.extend([
            assign(Place::local(table.into), Rvalue::Use(from.clone())),
            assign(
                Place::local(sink),
                Rvalue::CallIntrinsic {
                    name: retain,
                    args: vec![from],
                },
            ),
        ]);
        block.terminator = Terminator::Goto { target };
        body.locals.push(LocalDecl {
            ty: unit_ty,
            debug_name: None,
            mutable: false,
            region: false,
        });
    }
}

pub(crate) fn insert_drops_at_returns(
    body: &mut Body,
    tcx: &gossamer_types::TyCtxt,
    user_fn_names: &std::collections::HashSet<String>,
) -> Vec<MergedTable> {
    use gossamer_types::TyKind;

    if body.locals.is_empty() {
        return Vec::new();
    }
    share_extracted_tables(body, tcx);
    let merged_tables = clone_merged_tables(body, tcx);
    let returned_shared = share_returned_rebound_tables(body, tcx);
    // Balanced share for a Vec element pushed into a vec: the container's
    // element teardown (`gos_rt_vec_free`'s VEC element kind) releases one
    // share per slot, so the push must mint the container's own share
    // here while the frame keeps its per-site/at-return free - correct on
    // every path, including a conditional push that never runs.
    {
        let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
        let mut retains: Vec<(usize, Local)> = Vec::new();
        for (bi, block) in body.blocks.iter().enumerate() {
            if let Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                args,
                ..
            } = &block.terminator
                && is_element_push(name)
                && let Some(Operand::Copy(p)) = args.get(1)
                && p.projection.is_empty()
                && (p.local.0 as usize) < body.locals.len()
                && matches!(
                    tcx.kind_of(body.locals[p.local.0 as usize].ty),
                    TyKind::Vec(_) | TyKind::Slice(_)
                )
                && !body.locals[p.local.0 as usize].region
            {
                retains.push((bi, p.local));
            }
        }
        for (bi, l) in retains {
            let dest = Local(u32::try_from(body.locals.len()).expect("local overflow"));
            body.locals.push(LocalDecl {
                ty: unit_ty,
                debug_name: None,
                mutable: false,
                region: false,
            });
            let span = body.blocks[bi].span;
            body.blocks[bi].stmts.push(Statement {
                kind: StatementKind::Assign {
                    place: Place::local(dest),
                    rvalue: Rvalue::CallIntrinsic {
                        name: "gos_rt_vec_retain",
                        args: vec![Operand::Copy(Place::local(l))],
                    },
                },
                span,
                inlined: None,
            });
        }
    }
    // Per-local: the constructor symbol that allocated it (if
    // any). `None` means the local was either never assigned, was
    // assigned by something other than a recognised constructor,
    // or has been disqualified by a subsequent re-assignment.
    let mut owner_ctor: Vec<Option<&'static str>> = vec![None; body.locals.len()];
    let borrowed_carrier = borrowed_carriers(body);
    let mut moved_into_return: Vec<bool> = vec![false; body.locals.len()];
    // An iterator a caller passes by value is this frame's from then on: the
    // caller gives up its owner record at the call, so what this frame
    // neither returns nor hands on is released here.
    for (i, slot) in owner_ctor
        .iter_mut()
        .enumerate()
        .skip(1)
        .take(body.arity as usize)
    {
        if let TyKind::Iterator(item) = tcx.kind_of(body.locals[i].ty) {
            *slot = Some(if lazy_iter_is_pair_state(tcx, *item) {
                "gos_rt_lazy_iter_drop_pair_i64"
            } else {
                "gos_rt_lazy_iter_drop_i64"
            });
        }
    }

    // Drop-before-overwrite sites for aggregate-typed locals. Each
    // entry `(block_idx, stmt_idx, local, size_bytes)` means
    // "insert `gos_rt_aggr_free(local, size)` before block
    // `block_idx`'s statement at index `stmt_idx`". The null check
    // inside `gos_rt_aggr_free` makes this a no-op on the first
    // assignment (the local holds 0/null pre-init) and reclaims
    // the previous allocation on every subsequent assignment
    // - closing the loop-body aggregate-leak case.
    let mut drop_before_sites: Vec<(usize, usize, Local, i64)> = Vec::new();

    // A value of `Iterator<(i64, i64)>` is the two-word pair state and every
    // other iterator the one-word state, whichever call built it.
    let iterator_free = |ty: Ty, _callee: &Operand| -> Option<&'static str> {
        let TyKind::Iterator(item) = tcx.kind_of(ty) else {
            return None;
        };
        if lazy_iter_is_pair_state(tcx, *item) {
            Some("gos_rt_lazy_iter_drop_pair_i64")
        } else {
            Some("gos_rt_lazy_iter_drop_i64")
        }
    };

    let ctor_to_free = |name: &str| -> Option<&'static str> {
        match name {
            // Runtime-symbol form (used by some peephole sites).
            _ if constructs_map(name) => Some("gos_rt_map_free"),
            "gos_rt_vec_new"
            | "gos_rt_vec_with_capacity"
            | "gos_rt_vec_repeat_primitive"
            | "gos_rt_bheap_max_new_i64"
            | "gos_rt_bheap_max_from_vec_i64"
            | "gos_rt_bheap_min_new_i64"
            | "gos_rt_bheap_min_from_vec_i64"
            | "gos_rt_bheap_max_from_vec_f64"
            | "gos_rt_bheap_min_from_vec_f64"
            | "gos_rt_bheap_new_typed"
            | "gos_rt_bheap_max_from_vec_desc"
            | "gos_rt_bheap_min_from_vec_desc" => Some("gos_rt_vec_free"),
            // Always returns a freshly allocated vec the frame owns,
            // whatever the destination's inferred type (a cloned borrowed
            // row lands in a Slice-typed local the type-based inference
            // below does not cover).
            "gos_rt_vec_clone" | "gos_rt_vec_clone_field" => Some("gos_rt_vec_free"),
            // A mutable window is a header of its own over another vec's
            // elements; the frame reclaims that header, and the runtime frees
            // nothing it aliases.
            "gos_rt_vec_window" => Some("gos_rt_vec_free"),
            // A binding taken from a container copies its storage, so the
            // copy is the frame's to reclaim exactly as a constructed one is.
            // A queue and a stack share the deque header, so they share its
            // reclamation too.
            "gos_rt_set_clone" => Some("gos_rt_set_free"),
            // A window or a range is a set of its own holding the elements
            // between two ranks or bounds, built for the read that takes it.
            "gos_rt_set_window"
            | "gos_rt_set_range_i64"
            | "gos_rt_set_range_str"
            | "gos_rt_set_range_skey"
            | "gos_rt_set_range_ekey" => Some("gos_rt_set_free"),
            "gos_rt_map_clone" => Some("gos_rt_map_free"),
            "gos_rt_deque_clone" | "gos_rt_queue_clone" | "gos_rt_stack_clone" => {
                Some("gos_rt_deque_free")
            }
            "gos_rt_set_new"
            | "gos_rt_btree_set_new"
            | "gos_rt_set_from_vec_i64"
            | "gos_rt_set_from_vec_str"
            | "gos_rt_btree_set_from_vec_i64"
            | "gos_rt_btree_set_from_vec_str"
            | "gos_rt_set_union"
            | "gos_rt_set_intersection"
            | "gos_rt_set_intersection_skey"
            | "gos_rt_set_difference"
            | "gos_rt_set_symmetric_difference" => Some("gos_rt_set_free"),
            // Iterator over a Vec - the destination local is typed as
            // the source Vec so the `.next()` dispatch can recover the
            // element type. Without this entry the type-based
            // `inferred_free` path would schedule `gos_rt_vec_free` on
            // a `*mut GosArrIter`, mis-interpreting its bytes as a
            // `GosVec` header and corrupting the heap on free.
            "gos_rt_arr_iter" => Some("gos_rt_arr_iter_free"),
            // Path-form constructors emitted by the call lowerer.
            // The cranelift backend's `lower_intrinsic_call` table
            // routes these straight to the runtime helper, so the
            // drop pass needs to recognise both forms.
            "Vec::new" | "Vec::with_capacity" => Some("gos_rt_vec_free"),
            "Set::new"
            | "collections::Set::new"
            | "HashSet::new"
            | "collections::HashSet::new"
            | "BTreeSet::new"
            | "collections::BTreeSet::new" => Some("gos_rt_set_free"),
            "gos_rt_deque_new"
            | "gos_rt_deque_new_typed"
            | "gos_rt_deque_from_vec"
            | "Deque::new"
            | "collections::Deque::new"
            | "VecDeque::new"
            | "collections::VecDeque::new"
            | "gos_rt_deque_from_vec_i64"
            | "gos_rt_queue_new"
            | "Queue::new"
            | "collections::Queue::new"
            | "VecQueue::new"
            | "collections::VecQueue::new"
            | "gos_rt_queue_from_vec_i64"
            | "gos_rt_stack_new"
            | "Stack::new"
            | "collections::Stack::new"
            | "VecStack::new"
            | "collections::VecStack::new"
            | "gos_rt_stack_from_vec_i64" => Some("gos_rt_deque_free"),
            _ => None,
        }
    };

    let arity = body.arity as usize;
    let last_block = body.blocks.len();

    // A table read out of a carrier took a share of its own
    // (`share_extracted_tables`), which is this frame's to free.
    let takes_owned_table = |rvalue: &Rvalue, dest: usize| -> Option<&'static str> {
        let free = table_free(tcx, body.locals[dest].ty)?;
        matches!(
            rvalue,
            Rvalue::CallIntrinsic {
                name: "gos_rt_result_payload",
                ..
            }
        )
        .then_some(free)
    };

    // Pass 1: discover constructor-allocated locals. Track every
    // assignment that *might* invalidate ownership (re-assignment,
    // projection writes) so we can disqualify aliasing patterns.
    //
    // Also disqualifies any local passed as a Copy arg to a Call
    // whose callee may capture its arguments (any user FnRef, or a
    // named runtime helper outside the non-capturing whitelist).
    // Without this disqualification, the drop pass would free a
    // container whose pointer is now retained inside the callee
    // (e.g. `flag::parse(os::args())` slurps the args vec; freeing
    // the args vec after the call orphans the parsed `rest`
    // strings).
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign { place, rvalue } = &stmt.kind {
                let idx = place.local.0 as usize;
                if !place.projection.is_empty() {
                    // Writing through a projection on this local
                    // doesn't move ownership, so it stays valid.
                    continue;
                }
                if idx == 0 || idx <= arity || idx >= owner_ctor.len() {
                    continue;
                }
                // note: `Rvalue::Aggregate` /
                // `Rvalue::Repeat` are NOT tracked here. The LLVM
                // backend (used by `gos build`) lowers aggregates
                // to stack slots that die with the function frame
                // - no leak. The Cranelift backend (used by the
                // in-process JIT for `gos`) routes them through
                // `gos_rt_aggr_alloc`, which lives in the
                // process-wide registry; long-running JIT bodies
                // can call `gos_rt_gc_reset` at safepoints to
                // reclaim. Emitting `gos_rt_aggr_free` here would
                // double-free the stack slot under LLVM, which is
                // the default backend.
                // Re-assignment of an owning local - disqualify.
                if owner_ctor[idx].is_some() && !matches!(rvalue, Rvalue::CallIntrinsic { .. }) {
                    owner_ctor[idx] = None;
                }
                if owner_ctor[idx].is_none()
                    && let Some(free) = takes_owned_table(rvalue, idx)
                {
                    owner_ctor[idx] = Some(free);
                }
            }
        }
        if let Terminator::Call {
            callee,
            destination,
            args,
            ..
        } = &block.terminator
        {
            let idx = destination.local.0 as usize;
            if idx == 0 || idx <= arity || idx >= owner_ctor.len() {
                continue;
            }
            if !destination.projection.is_empty() {
                continue;
            }
            // Any local of a heap-container type that's the
            // destination of a Call also owns the result - the
            // callee returned a freshly-allocated container that
            // this frame must drop unless it's then moved into
            // the return slot. Match by static type, since the
            // callee name ("count_kmers", arbitrary user fn)
            // doesn't telegraph ownership.
            //
            // A handful of runtime callees return *borrowed*
            // pointers - `gos_rt_os_args` hands back the global
            // `ARGS_VEC` sentinel that lives for the whole
            // process; passing it to `gos_rt_vec_free` aborts in
            // `__libc_free` on the next-pointer probe. Skip the
            // inferred_free assignment for those.
            let dest_ty = body.locals[idx].ty;
            // A table unwrapped out of a carrier took a share of its own
            // (`share_extracted_tables`).
            let unwrapped_table = match callee {
                Operand::Const(ConstValue::Str(s)) if moves_table_carrier(s) => {
                    table_free(tcx, dest_ty)
                }
                _ => None,
            };
            // A payload unwrapped out of a carrier that views a container's
            // element (`rows[i].unwrap()`, `xs.first().unwrap()`) stays the
            // container's: the frame gives back only what it owns.
            let unwraps_viewed_element = matches!(
                callee,
                Operand::Const(ConstValue::Str(s))
                    if matches!(
                        s.as_str(),
                        "gos_rt_option_unwrap" | "gos_rt_result_unwrap" | "gos_rt_option_expect"
                            | "gos_rt_result_expect"
                    )
            ) && matches!(
                args.first(),
                Some(Operand::Copy(c))
                    if c.projection.is_empty()
                        && borrowed_carrier.get(c.local.0 as usize).copied().unwrap_or(false)
            );
            let borrowed_callee = (unwraps_viewed_element && unwrapped_table.is_none())
                || matches!(
                    callee,
                    Operand::Const(ConstValue::Str(s))
                        if returns_borrowed_pointer(s.as_str())
                );
            let inferred_free: Option<&'static str> = if borrowed_callee {
                None
            } else {
                // A Gossamer function answering `[T]` - a slice parameter it
                // returns, or the runtime-length carrier of a const generic
                // `[T; N]` - hands the caller a share of its own.
                let gossamer_callee = match callee {
                    Operand::FnRef { .. } => true,
                    Operand::Const(ConstValue::Str(s)) => {
                        !s.starts_with("gos_rt_") && !s.starts_with("__")
                    }
                    _ => false,
                };
                match tcx.kind_of(dest_ty) {
                    TyKind::HashMap { .. } => Some("gos_rt_map_free"),
                    TyKind::Vec(_) => Some("gos_rt_vec_free"),
                    TyKind::Slice(_) if gossamer_callee => Some("gos_rt_vec_free"),
                    _ if unwrapped_table.is_some() => unwrapped_table,
                    _ => answered_table_free(tcx, dest_ty, callee)
                        .or_else(|| iterator_free(dest_ty, callee)),
                }
            };
            // A constructor the program declares shares its spelling with a
            // standard one (`Stack::new`) but builds a value of its own type.
            let program_value = matches!(
                tcx.kind_of(dest_ty),
                TyKind::Adt { def, .. } if def.local < u32::MAX - 64
            );
            if let Operand::Const(ConstValue::Str(name)) = callee
                && !program_value
            {
                if let Some(free) = ctor_to_free(name.as_str()) {
                    if owner_ctor[idx].is_none_or(|held| held == free) {
                        owner_ctor[idx] = Some(free);
                        continue;
                    }
                }
            }
            // A local each call fills with a container of its own, of the
            // one kind, owns every one of them: the per-site reclaim below
            // gives back the one a call replaces.
            if let Some(free) = inferred_free {
                if owner_ctor[idx].is_none_or(|held| held == free) {
                    owner_ctor[idx] = Some(free);
                    continue;
                }
            }
            // when a Call returns an aggregate
            // (Adt / Tuple / Array) into a local, queue a
            // drop-before-overwrite of the prior value at the end
            // of this block (just before the Call terminator
            // runs). On the first execution the local holds 0/null
            // and `gos_rt_aggr_free` no-ops via its null check; on
            // every subsequent execution (loop reuse, repeated
            // call) the prior allocation is reclaimed instead of
            // leaked. The end-of-scope drop continues to handle
            // the final allocation at function return.
            let dest_is_aggregate = matches!(
                tcx.kind_of(dest_ty),
                TyKind::Adt { .. } | TyKind::Tuple(_) | TyKind::Array { .. }
            );
            // note: Call destinations of aggregate
            // type are not tracked here. See the matching comment in
            // the stmt-loop above - LLVM uses stack slots, Cranelift
            // JIT uses tracked heap allocs reclaimable via
            // `gos_rt_gc_reset` at safepoints.
            let _ = dest_is_aggregate;
            // Any other Call destination invalidates ownership
            // (the local now holds something else).
            owner_ctor[idx] = None;
        }
    }
    // A rebound owner gives back every value it holds itself, through
    // `insert_rc_releases`, whichever of its definitions the walk above met
    // first.
    for (idx, rebound) in super::rebound_vec_owners(body, tcx).into_iter().enumerate() {
        if rebound {
            owner_ctor[idx] = None;
        }
    }

    // A response the frame hands to anything but a reader may be the value
    // that call answers, so the frame can no longer see where the box ends up
    // and leaves the reclaim to whoever does.
    for block in &body.blocks {
        let Terminator::Call { callee, args, .. } = &block.terminator else {
            continue;
        };
        let reader = matches!(
            callee,
            Operand::Const(ConstValue::Str(name))
                if reads_response_only(name.as_str())
        );
        if reader {
            continue;
        }
        for arg in args {
            let Operand::Copy(place) = arg else {
                continue;
            };
            let idx = place.local.0 as usize;
            if place.projection.is_empty()
                && idx < owner_ctor.len()
                && matches!(owner_ctor[idx], Some("gos_rt_http_response_free"))
            {
                owner_ctor[idx] = None;
            }
        }
    }

    // Heap slots that own what is written into them: an `gos_rc_alloc`
    // result carries a child descriptor, so its release reclaims the
    // children and a store into it needs no aliasing suppression.
    let owning_rc_slots: std::collections::HashSet<Local> = {
        let mut slots = std::collections::HashSet::new();
        for block in &body.blocks {
            for stmt in &block.stmts {
                if let StatementKind::Assign {
                    place,
                    rvalue: Rvalue::CallIntrinsic { name, .. },
                } = &stmt.kind
                    && matches!(*name, "gos_rc_alloc" | "gos_rc_alloc_tagged")
                    && place.projection.is_empty()
                {
                    slots.insert(place.local);
                }
            }
        }
        slots
    };

    // Aliasing summary: a local that is the source of a bare `Copy`, or
    // the value element (arg1..) of a consuming container/channel/closure
    // call, may outlive this frame, so the per-iteration reuse free must
    // not reclaim it. Computed once here and shared by the move-transfer
    // below and the reuse filter further down.
    let mut aliased = {
        let mut aliased = vec![false; body.locals.len()];
        // A write into an aggregate's own field is balanced the way a store
        // into an owning heap slot is: the by-value-aggregate pass mints the
        // field's share at the write and gives it back at the field's death,
        // so the source local stays reclaimable by its own frame. Without
        // this, a container written into a field reaches only the at-return
        // drop, so a frame that fills such a field in a loop keeps every
        // buffer but the last.
        // A field nested in a by-value field is written the same way, and
        // given back with the aggregate the same way.
        let writes_owned_field = |place: &Place| -> bool {
            let Some(decl) = body.locals.get(place.local.0 as usize) else {
                return false;
            };
            if place.projection.as_slice() == [crate::ir::Projection::Deref]
                && let TyKind::Ref { inner, .. } = tcx.kind_of(decl.ty)
                && matches!(tcx.kind_of(*inner), TyKind::Vec(_) | TyKind::Slice(_))
            {
                return true;
            }
            // `own_array_element_stores` counts these.
            if let Some(elem) = slots::replaced_array_element(tcx, &body.locals, place) {
                return value_field_kind(tcx, elem).is_some_and(|kind| {
                    matches!(kind, FieldRcKind::Vec) || kind.is_value_container()
                });
            }
            let Some((crate::ir::Projection::Field(last), prefix)) = place.projection.split_last()
            else {
                return false;
            };
            let mut ty = pointee_of(tcx, decl.ty);
            for step in prefix {
                ty = match step {
                    crate::ir::Projection::Field(index) => {
                        let Some(field) = holder_copies::field_ty_at(tcx, ty, &[*index]) else {
                            return false;
                        };
                        field
                    }
                    crate::ir::Projection::Index(_) => match tcx.kind_of(ty) {
                        TyKind::Vec(elem) | TyKind::Slice(elem) | TyKind::Array { elem, .. } => {
                            *elem
                        }
                        _ => return false,
                    },
                    crate::ir::Projection::Deref => pointee_of(tcx, ty),
                    crate::ir::Projection::Downcast(_) | crate::ir::Projection::Discriminant => {
                        return false;
                    }
                };
                ty = pointee_of(tcx, ty);
            }
            aggregate_rc_field_paths(tcx, ty)
                .iter()
                .any(|(path, kind)| {
                    (matches!(kind, FieldRcKind::Vec) || kind.is_value_container())
                        && path.as_slice() == [*last]
                })
        };
        // A rebound owner takes a share of its own of every value copied
        // into it, so the copy leaves the source's share with its frame.
        let rebound = crate::lower::helpers::drops::rebound_vec_owners(body, tcx);
        let copies_into_rebound = |dest: &Place| {
            dest.projection.is_empty() && rebound.get(dest.local.0 as usize).copied() == Some(true)
        };
        for block in &body.blocks {
            for stmt in &block.stmts {
                if let StatementKind::Assign {
                    place: dest,
                    rvalue: Rvalue::Use(Operand::Copy(p)),
                } = &stmt.kind
                    && p.projection.is_empty()
                    && (p.local.0 as usize) < aliased.len()
                    && !writes_owned_field(dest)
                    && !copies_into_rebound(dest)
                    && !(*dest == Place::local(Local::RETURN) && returned_shared.contains(&p.local))
                {
                    aliased[p.local.0 as usize] = true;
                }
                // `gos_store(slot, offset, value)` writes `value` into a heap
                // slot the frame cannot see through, so the per-iteration
                // reuse free must not reclaim what it points at - unless the
                // slot belongs to an object that owns its children. An RC
                // allocation carries a descriptor whose release walks those
                // slots, so its store is balanced and the source local goes
                // back to being reclaimed by its own frame.
                if let StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name, args },
                    ..
                } = &stmt.kind
                    && *name == "gos_store"
                    && let Some(Operand::Copy(p)) = args.get(2)
                    && p.projection.is_empty()
                    && (p.local.0 as usize) < aliased.len()
                    && !args
                        .first()
                        .and_then(|slot| match slot {
                            Operand::Copy(place) if place.projection.is_empty() => {
                                Some(place.local)
                            }
                            _ => None,
                        })
                        .is_some_and(|slot| owning_rc_slots.contains(&slot))
                {
                    aliased[p.local.0 as usize] = true;
                }
            }
            if let Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                args,
                ..
            } = &block.terminator
                && is_consuming_call(name)
            {
                for arg in args.iter().skip(first_consumed_arg(name)) {
                    if let Operand::Copy(p) = arg
                        && p.projection.is_empty()
                        && (p.local.0 as usize) < aliased.len()
                    {
                        // A `Vec` stored into a container is BALANCED (a
                        // retain minted by the container hands it its own
                        // share, freed by the container's element or value
                        // teardown), so the frame's per-site reuse of the
                        // stored local stays sound and load-bearing.
                        if stores_owned_vec_value(name)
                            && (matches!(
                                tcx.kind_of(body.locals[p.local.0 as usize].ty),
                                TyKind::Vec(_) | TyKind::Slice(_)
                            ) || handle_container(tcx, body.locals[p.local.0 as usize].ty)
                                == Some(HandleContainer::Heap))
                        {
                            continue;
                        }
                        // A map that owns `Map` / `Set` values stores a copy of
                        // the one it is handed, so the frame keeps its own.
                        if stores_table_value_copy(tcx, body, name, args, p.local) {
                            continue;
                        }
                        aliased[p.local.0 as usize] = true;
                    }
                }
            }
        }
        aliased
    };

    // Move-transfer: a bare `dst = Copy(src)` that consumes a
    // constructor-owned container (`Vec` / `HashMap`) for the last time
    // hands its allocation to `dst`. Pass 1's reassignment rule
    // disqualified `dst` (it is written by a plain copy, not a
    // constructor) and marked `src` aliased, dropping both onto the
    // conservative return-only free - so `let mut v = ...; while ... { v =
    // make() }` leaks every prior buffer. Transferring `src`'s free to
    // `dst` (and clearing `src`) lets the null-safe per-site reuse
    // machinery below free `dst`'s previous value before each overwrite
    // and its final value at return; `src` is never freed (its allocation
    // now lives in `dst`).
    //
    // The transfer fires only when `src` is a live `Vec`/`Map` owner
    // consumed exactly once (this copy, so it is dead afterwards -
    // counting every operand appearance keeps that conservative) and
    // `dst` is not itself aliased into a surviving holder (which would let
    // the per-iteration free dangle the alias). `dst` then lands in
    // `reuse`, and each transferred copy is recorded as a stmt-position
    // drop-before-overwrite site.
    fn bump_place_read(reads: &mut [u32], p: &Place) {
        let i = p.local.0 as usize;
        if i < reads.len() {
            reads[i] = reads[i].saturating_add(1);
        }
    }
    fn bump_op_read(reads: &mut [u32], op: &Operand) {
        if let Operand::Copy(p) = op {
            bump_place_read(reads, p);
        }
    }
    // A freshly-owned container handed back by a call: a `Vec<T>` /
    // `[T]` (`Slice`) / `HashMap` Call-destination whose callee is not a
    // borrowed-pointer returner. These are the same heap allocation at
    // runtime (`rc_helper` routes `Vec`/`Slice` to `gos_rt_vec_free`), so
    // when one is CONSUMED EXACTLY ONCE by a bare copy the move-transfer
    // may hand its ownership to the copy target. Unlike `inferred_free`
    // this is NOT folded into `owner_ctor` globally: a `Slice` result read
    // more than once stays a non-owner (the pre-existing conservative
    // leak), because the move-based drop pass cannot safely give an
    // aliased, non-refcounted container two owners (double-free).
    let fresh_container_free: Vec<Option<&'static str>> = {
        let mut fresh = vec![None; body.locals.len()];
        for block in &body.blocks {
            if let Terminator::Call {
                callee,
                args,
                destination,
                ..
            } = &block.terminator
                && destination.projection.is_empty()
                && (destination.local.0 as usize) < fresh.len()
            {
                // The payload unwrapped out of a carrier that views a
                // container's element stays the container's, as the
                // `inferred_free` rule above reads it.
                let unwraps_viewed_element = matches!(
                    callee,
                    Operand::Const(ConstValue::Str(s))
                        if matches!(
                            s.as_str(),
                            "gos_rt_option_unwrap" | "gos_rt_result_unwrap" | "gos_rt_option_expect"
                                | "gos_rt_result_expect"
                        )
                ) && matches!(
                    args.first(),
                    Some(Operand::Copy(c))
                        if c.projection.is_empty()
                            && borrowed_carrier.get(c.local.0 as usize).copied().unwrap_or(false)
                );
                let borrowed = unwraps_viewed_element
                    || matches!(
                        callee,
                        Operand::Const(ConstValue::Str(s)) if returns_borrowed_pointer(s.as_str())
                    );
                if !borrowed {
                    // A constructor the reclaim table names answers its own
                    // free whatever the destination's type says: an opaque
                    // runtime handle carries no container type to read it from.
                    let named = match callee {
                        Operand::Const(ConstValue::Str(s)) => ctor_to_free(s.as_str()),
                        _ => None,
                    };
                    fresh[destination.local.0 as usize] = named.or_else(|| {
                        match tcx.kind_of(body.locals[destination.local.0 as usize].ty) {
                            TyKind::HashMap { .. } => Some("gos_rt_map_free"),
                            TyKind::Vec(_) | TyKind::Slice(_) => Some("gos_rt_vec_free"),
                            _ => {
                                let ty = body.locals[destination.local.0 as usize].ty;
                                answered_table_free(tcx, ty, callee)
                                    .or_else(|| iterator_free(ty, callee))
                            }
                        }
                    });
                }
            }
        }
        fresh
    };

    let mut move_copy_sites: Vec<(usize, usize, Local)> = Vec::new();
    // `(block, dst, src, origin)` for each move: the origin is emptied right
    // after the copy, so it keeps a reclaim for every path that skips the move.
    let mut moved_sources: Vec<(usize, Local, Local, Local)> = Vec::new();
    {
        // The reads that can hand a local's allocation to another holder: a
        // whole copy of it, an operand of an aggregate, a store into a heap
        // slot, or a value a consuming call keeps. Any other read (`len`, a
        // `clone`, a Gossamer callee, which borrows its parameters) leaves the
        // allocation where it is, so a move after it still hands over the one
        // owner the allocation has.
        let mut handoff_reads = vec![0u32; body.locals.len()];
        for block in &body.blocks {
            for stmt in &block.stmts {
                match &stmt.kind {
                    StatementKind::Assign {
                        rvalue: Rvalue::Use(op),
                        ..
                    } => bump_op_read(&mut handoff_reads, op),
                    StatementKind::Assign {
                        rvalue: Rvalue::Aggregate { operands, .. },
                        ..
                    } => {
                        for op in operands {
                            bump_op_read(&mut handoff_reads, op);
                        }
                    }
                    StatementKind::Assign {
                        rvalue: Rvalue::CallIntrinsic { name, args },
                        ..
                    } if *name == "gos_store" => {
                        if let Some(op) = args.get(2) {
                            bump_op_read(&mut handoff_reads, op);
                        }
                    }
                    _ => {}
                }
            }
            if let Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                args,
                ..
            } = &block.terminator
                && is_consuming_call(name)
            {
                for op in args.iter().skip(first_consumed_arg(name)) {
                    bump_op_read(&mut handoff_reads, op);
                }
            }
        }
        // A copy of a `!` value follows a call that never returns (`panic` in
        // an `unwrap` arm), so it never runs and defines nothing.
        let copies_never = |rvalue: &Rvalue| {
            matches!(rvalue, Rvalue::Use(Operand::Copy(from))
            if (from.local.0 as usize) < body.locals.len()
                && matches!(
                    tcx.kind_of(body.locals[from.local.0 as usize].ty),
                    TyKind::Never
                ))
        };
        // The sole whole-local definition of each local, when it is a bare
        // copy of another local. `let t = make(); x = t` names one allocation
        // through `t`, and the transfer has to see past that hop: otherwise
        // the first copy is refused because `t` is copied onward and the
        // second because `t` never became an owner, so neither end frees and
        // every prior buffer is lost.
        let sole_copy_source: Vec<Option<usize>> = {
            let mut source: Vec<Option<usize>> = vec![None; body.locals.len()];
            let mut definitions = vec![0u32; body.locals.len()];
            for block in &body.blocks {
                for stmt in &block.stmts {
                    if let StatementKind::Assign { place, rvalue } = &stmt.kind
                        && place.projection.is_empty()
                        && (place.local.0 as usize) < source.len()
                        // A null store holds no allocation: it is the placeholder
                        // that keeps a release on an untaken path a no-op.
                        && !matches!(rvalue, Rvalue::Use(Operand::Const(ConstValue::Int(0))))
                        && !copies_never(rvalue)
                    {
                        let i = place.local.0 as usize;
                        definitions[i] = definitions[i].saturating_add(1);
                        if let Rvalue::Use(Operand::Copy(from)) = rvalue
                            && from.projection.is_empty()
                        {
                            source[i] = Some(from.local.0 as usize);
                        }
                    }
                }
                if let Terminator::Call { destination, .. } = &block.terminator
                    && destination.projection.is_empty()
                    && (destination.local.0 as usize) < source.len()
                {
                    let i = destination.local.0 as usize;
                    definitions[i] = definitions[i].saturating_add(1);
                }
            }
            for i in 0..source.len() {
                if definitions[i] != 1 {
                    source[i] = None;
                }
            }
            source
        };
        // Walks back through pass-through hops to the local that owns the
        // allocation, answering it with the hops crossed. A hop qualifies
        // only when its one definition is the copy that brought the
        // allocation in and its one read is the copy that hands it on, so it
        // holds that allocation and nothing else, and clearing its ownership
        // record can strand nothing.
        fn resolve_origin(
            mut current: usize,
            owner_ctor: &[Option<&'static str>],
            fresh_container_free: &[Option<&'static str>],
            sole_copy_source: &[Option<usize>],
            handoff_reads: &[u32],
            arity: usize,
        ) -> Option<(usize, Vec<usize>)> {
            let mut hops = Vec::new();
            for _ in 0..8 {
                if owner_ctor[current]
                    .or(fresh_container_free[current])
                    .is_some()
                {
                    return Some((current, hops));
                }
                let previous = sole_copy_source[current]?;
                if previous <= arity || previous >= owner_ctor.len() || handoff_reads[current] != 1
                {
                    return None;
                }
                hops.push(current);
                current = previous;
            }
            None
        }
        // A move-transfer target must ALWAYS hold a value it owns, so its
        // drop-before-overwrite never frees a pointer another local owns.
        // `dst` qualifies only when every whole-local assignment to it
        // establishes ownership: a fresh container call-result, or a bare
        // copy of a fresh container consumed exactly once (itself
        // move-transferable). A plain alias-copy (`cur = h` where `h` is
        // read elsewhere too) disqualifies `dst` - freeing `cur`'s aliased
        // initial value would double-free `h`'s owner.
        let owning_copy = |src: &Place, site: (usize, usize)| -> bool {
            if !src.projection.is_empty() {
                return false;
            }
            let s = src.local.0 as usize;
            if s >= owner_ctor.len() {
                return false;
            }
            let Some((origin, hops)) = resolve_origin(
                s,
                &owner_ctor,
                &fresh_container_free,
                &sole_copy_source,
                &handoff_reads,
                arity,
            ) else {
                return false;
            };
            owner_ctor[origin]
                .or(fresh_container_free[origin])
                .is_some_and(transferable_by_move)
                && handoff_reads[origin] == 1
                && move_chain_is_last_use(body, site, s, origin, &hops)
        };
        // A rebound owner takes a share of what is copied into it, so a copy
        // into it never moves its source's.
        let mut dst_all_owning: Vec<bool> = rebound_vec_owners(body, tcx)
            .into_iter()
            .map(|r| !r)
            .collect();
        for (bi, block) in body.blocks.iter().enumerate() {
            for (si, stmt) in block.stmts.iter().enumerate() {
                if let StatementKind::Assign { place, rvalue } = &stmt.kind
                    && place.projection.is_empty()
                    && (place.local.0 as usize) < dst_all_owning.len()
                    && !copies_never(rvalue)
                {
                    let owning = matches!(
                        rvalue,
                        Rvalue::Use(Operand::Copy(src)) if owning_copy(src, (bi, si))
                    );
                    if !owning {
                        dst_all_owning[place.local.0 as usize] = false;
                    }
                }
            }
            if let Terminator::Call { destination, .. } = &block.terminator
                && destination.projection.is_empty()
                && (destination.local.0 as usize) < dst_all_owning.len()
                && fresh_container_free[destination.local.0 as usize].is_none()
            {
                dst_all_owning[destination.local.0 as usize] = false;
            }
        }

        for (bi, block) in body.blocks.iter().enumerate() {
            for (si, stmt) in block.stmts.iter().enumerate() {
                let StatementKind::Assign {
                    place,
                    rvalue: Rvalue::Use(Operand::Copy(src)),
                } = &stmt.kind
                else {
                    continue;
                };
                if !place.projection.is_empty() || !src.projection.is_empty() {
                    continue;
                }
                let d = place.local.0 as usize;
                let s = src.local.0 as usize;
                if d == s
                    || d <= arity
                    || s <= arity
                    || d >= owner_ctor.len()
                    || s >= owner_ctor.len()
                {
                    continue;
                }
                if !dst_all_owning[d] {
                    continue;
                }
                // `src` is a live owner either recorded in `owner_ctor`
                // (a constructor / `Vec`-returning call) or a fresh
                // `Vec`/`Slice`/`Map` call-result (`fresh_container_free`,
                // which unlike `owner_ctor` also covers `Slice`), reached
                // through any number of pass-through copies.
                let Some((origin, hops)) = resolve_origin(
                    s,
                    &owner_ctor,
                    &fresh_container_free,
                    &sole_copy_source,
                    &handoff_reads,
                    arity,
                ) else {
                    continue;
                };
                let Some(free) = owner_ctor[origin].or(fresh_container_free[origin]) else {
                    continue;
                };
                if !transferable_by_move(free) {
                    continue;
                }
                // `src` must be consumed exactly once (this copy) and `dst`
                // must not be aliased into another holder. `dst` may only
                // already own the same free (a prior constructor of the
                // same kind, disqualified by pass 1's reassignment rule).
                if handoff_reads[origin] != 1 || aliased[d] {
                    continue;
                }
                if !move_chain_is_last_use(body, (bi, si), s, origin, &hops) {
                    continue;
                }
                if let Some(existing) = owner_ctor[d]
                    && existing != free
                {
                    continue;
                }
                owner_ctor[d] = Some(free);
                // The origin keeps its own reclaim. The copy is its only read,
                // so it is emptied right after it: the reclaim is a no-op on
                // the path that moved the value, and still frees the value on a
                // path that never reached the copy.
                aliased[origin] = false;
                for hop in hops {
                    owner_ctor[hop] = None;
                }
                move_copy_sites.push((bi, si, place.local));
                moved_sources.push((bi, place.local, src.local, Local(origin as u32)));
            }
        }
    }

    // Iterator values are unique lazy-runtime handles. Passing one by value to
    // another function transfers ownership to that callee, and the runtime
    // lazy helpers either embed it in a returned adapter or consume and drop
    // it. Clear this frame's owner record so return cleanup cannot free it
    // after the callee already consumed it.
    // An advance reads the state in place and leaves it with this frame.
    let copies: Vec<(usize, usize)> = body
        .blocks
        .iter()
        .flat_map(|block| &block.stmts)
        .filter_map(|stmt| match &stmt.kind {
            StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(src)),
            } if place.projection.is_empty() && src.projection.is_empty() => {
                Some((src.local.0 as usize, place.local.0 as usize))
            }
            _ => None,
        })
        .collect();
    for block in &body.blocks {
        let Terminator::Call { callee, args, .. } = &block.terminator else {
            continue;
        };
        if let Operand::Const(ConstValue::Str(name)) = callee
            && matches!(
                name.as_str(),
                "gos_rt_lazy_iter_next_i64"
                    | "gos_rt_lazy_iter_next_f64"
                    | "gos_rt_lazy_iter_next_pair_i64"
            )
        {
            continue;
        }
        for arg in args {
            let Operand::Copy(place) = arg else {
                continue;
            };
            let idx = place.local.0 as usize;
            if place.projection.is_empty()
                && idx < owner_ctor.len()
                && matches!(tcx.kind_of(body.locals[idx].ty), TyKind::Iterator(_))
            {
                // `let mut it = it` is the same iterator, so passing it to a call uses up
                // both variables.
                let mut named = vec![idx];
                let mut seen = 0;
                while let Some(&local) = named.get(seen) {
                    seen += 1;
                    owner_ctor[local] = None;
                    for &(from, to) in &copies {
                        if to == local && !named.contains(&from) {
                            named.push(from);
                        }
                    }
                }
            }
        }
    }

    // A container handle stored into an aggregate's field belongs to that
    // aggregate from then on - it outlives the frame whenever the aggregate
    // does. Handles the field walk does not track (a `Map`, a `Set`, an
    // ordered container: no RC header, no field-death free) would otherwise
    // be freed at return while the field still names them. A `Vec` or an
    // RC field is tracked, retained at its store, and stays out of this.
    for block in &body.blocks {
        for stmt in &block.stmts {
            let StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(src)),
            } = &stmt.kind
            else {
                continue;
            };
            if place.projection.is_empty()
                || !place
                    .projection
                    .iter()
                    .all(|p| matches!(p, crate::ir::Projection::Field(_)))
                || !src.projection.is_empty()
            {
                continue;
            }
            let idx = src.local.0 as usize;
            if idx >= owner_ctor.len() {
                continue;
            }
            let ty = body.locals[idx].ty;
            let tracked = matches!(tcx.kind_of(ty), TyKind::Vec(_) | TyKind::Slice(_))
                || tcx.is_rc_managed(ty);
            if !tracked {
                owner_ctor[idx] = None;
            }
        }
    }

    // Pass 2: detect locals that *transitively* flow into the
    // return slot. The constructor result may be copied through a
    // chain of intermediate locals before landing in `Local::RETURN`
    // (e.g. `Local(0) = Local(4); Local(4) = Local(5);
    // Local(5) = HashMap::new()`). Any local in that chain
    // shares the same heap pointer and must not be dropped, since
    // `Local::RETURN` will be moved out to the caller.
    //
    // Build a "Copy edge" graph (`from` → `to` whenever
    // `Assign(to, Use(Copy(from)))` appears with bare projections),
    // then walk it backwards from `Local::RETURN` to its closure.
    let call_dest = call_destinations(body);
    let mut copy_edges_to: Vec<Vec<Local>> = vec![Vec::new(); body.locals.len()];
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign { place, rvalue } = &stmt.kind {
                if !place.projection.is_empty() {
                    continue;
                }
                let to_idx = place.local.0 as usize;
                if to_idx >= copy_edges_to.len() {
                    continue;
                }
                match rvalue {
                    Rvalue::Use(Operand::Copy(p)) if p.projection.is_empty() => {
                        copy_edges_to[to_idx].push(p.local);
                    }
                    // An aggregate moves each `Copy` operand into
                    // the constructed value's storage. If the
                    // aggregate later flows to RETURN, every
                    // moved-in source local must skip its drop -
                    // its allocation is now owned by the caller via
                    // the returned aggregate. Without this edge,
                    // a `let v = Vec::new(); push(v, ...); Foo {
                    // ids: v }` body emits a `gos_rt_vec_free(v)`
                    // before Return, freeing storage that the
                    // returned struct's `ids` field still aliases -
                    // the caller's `f.ids.len()` then reads garbage.
                    // A slot that takes a container of its own leaves the
                    // source holding the one it built, so that source is not
                    // part of the returned value.
                    Rvalue::Aggregate { operands, .. } => {
                        for (idx, op) in operands.iter().enumerate() {
                            if let Operand::Copy(p) = op
                                && p.projection.is_empty()
                                && !aggregate_slot_takes_own_container(
                                    tcx, body, place, idx, p, &call_dest,
                                )
                            {
                                copy_edges_to[to_idx].push(p.local);
                            }
                        }
                    }
                    // `Ok(v)` / `Some(v)` puts the payload's word in the
                    // carrier, so a carrier that reaches the return slot takes
                    // the payload with it and the frame's own reclaim would
                    // free storage the caller is about to read.
                    Rvalue::CallIntrinsic { name, args } if *name == "gos_rt_result_new" => {
                        if let Some(Operand::Copy(p)) = args.get(1)
                            && p.projection.is_empty()
                        {
                            copy_edges_to[to_idx].push(p.local);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    // A rebound owner took a share of its own of each value copied into it,
    // so returning it moves that share and its sources keep theirs.
    let rebound = super::rebound_vec_owners(body, tcx);
    let mut stack = vec![Local::RETURN];
    moved_into_return[Local::RETURN.0 as usize] = true;
    while let Some(cur) = stack.pop() {
        let cur_idx = cur.0 as usize;
        if cur_idx >= copy_edges_to.len() || rebound.get(cur_idx).copied() == Some(true) {
            continue;
        }
        for src in copy_edges_to[cur_idx].clone() {
            let src_idx = src.0 as usize;
            if src_idx >= moved_into_return.len()
                || (cur == Local::RETURN && returned_shared.contains(&src))
            {
                continue;
            }
            if !moved_into_return[src_idx] {
                moved_into_return[src_idx] = true;
                stack.push(src);
            }
        }
    }
    // Enum-box locals (`gos_rc_alloc` / `gos_rc_alloc_tagged` results).
    // A Vec stored into one is BALANCED at the constructor - the store
    // retains the box's share and the box's kind-tagged meta entry frees
    // it on teardown - so the frame's own free stays load-bearing and the
    // `gos_store` moved-into-return rule below must not suppress it.
    let enum_box_locals: Vec<bool> = {
        let mut boxes = vec![false; body.locals.len()];
        for block in &body.blocks {
            for stmt in &block.stmts {
                if let StatementKind::Assign {
                    place,
                    rvalue: Rvalue::CallIntrinsic { name, .. },
                } = &stmt.kind
                    && matches!(*name, "gos_rc_alloc" | "gos_rc_alloc_tagged")
                    && place.projection.is_empty()
                    && (place.local.0 as usize) < boxes.len()
                {
                    boxes[place.local.0 as usize] = true;
                }
            }
        }
        boxes
    };
    // A closure environment holds its own share of a captured map, set,
    // deque, or heap, which its descriptor gives back.
    let closure_env_locals: Vec<bool> = {
        let mut envs = vec![false; body.locals.len()];
        for stmt in body.blocks.iter().flat_map(|b| &b.stmts) {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::CallIntrinsic { name, args },
            } = &stmt.kind
                && *name == "gos_rc_alloc"
                && place.projection.is_empty()
                && (place.local.0 as usize) < envs.len()
                && matches!(args.get(1), Some(Operand::Const(ConstValue::Str(meta)))
                    if meta.starts_with("gos_rc_meta_closure_"))
            {
                envs[place.local.0 as usize] = true;
            }
        }
        envs
    };
    // A set or deque local is a bare handle word, so its constructor's free
    // names it where its type does not.
    let is_shared_handle_local = |op: &Operand| -> bool {
        matches!(op, Operand::Copy(p) if p.projection.is_empty()
        && (p.local.0 as usize) < body.locals.len()
        && {
            let ty = body.locals[p.local.0 as usize].ty;
            matches!(tcx.kind_of(ty), gossamer_types::TyKind::HashMap { .. })
                || super::handle_container(tcx, ty).is_some()
                || matches!(
                    owner_ctor[p.local.0 as usize],
                    Some("gos_rt_map_free" | "gos_rt_set_free" | "gos_rt_deque_free")
                )
        })
    };
    let is_container_local = |op: &Operand| -> bool {
        matches!(op, Operand::Copy(p) if p.projection.is_empty()
        && (p.local.0 as usize) < body.locals.len()
        && matches!(
            tcx.kind_of(body.locals[p.local.0 as usize].ty),
            gossamer_types::TyKind::Vec(_) | gossamer_types::TyKind::Slice(_)
        ))
    };

    // Calls whose destination flows into `Local::RETURN` move every
    // pointer-shaped Copy argument into the return value too. Tuple
    // construction in particular lowers as a synthesised
    // `__tuple(...)` Call - the Vec/aggregate operands are moved
    // into the constructed value, so they must skip their drop.
    // Iterate to a fixed point because a moved-in Call destination
    // can propagate the same closure backwards through more Copy
    // edges (the dest of an inner construct may feed an outer one).
    let mut changed = true;
    while changed {
        changed = false;
        // Helper: propagate "moved into return" through one Call's
        // arg list when its destination already flows there.
        // Used for both Terminator::Call and Rvalue::CallIntrinsic
        // (the result-ctor / aggregate-helper paths route through
        // the Rvalue form), so the same chain - Vec → struct
        // operand → gos_rt_result_new → Local::RETURN - is walked
        // back to the Vec and skips its drop.
        let propagate_call_args = |args: &[Operand], moved: &mut Vec<bool>, changed: &mut bool| {
            for arg in args {
                if let Operand::Copy(p) = arg
                    && p.projection.is_empty()
                {
                    let idx = p.local.0 as usize;
                    if idx < moved.len() && !moved[idx] {
                        moved[idx] = true;
                        *changed = true;
                        let mut stack = vec![Local(u32::try_from(idx).unwrap_or(0))];
                        while let Some(cur) = stack.pop() {
                            let cur_idx = cur.0 as usize;
                            if cur_idx >= copy_edges_to.len() {
                                continue;
                            }
                            for src in copy_edges_to[cur_idx].clone() {
                                let src_idx = src.0 as usize;
                                if src_idx < moved.len() && !moved[src_idx] {
                                    moved[src_idx] = true;
                                    *changed = true;
                                    stack.push(src);
                                }
                            }
                        }
                    }
                }
            }
        };
        for block in &body.blocks {
            // Rvalue-position calls (the `Ok(...)` /
            // result-ctor path uses `Rvalue::CallIntrinsic
            // { name: "gos_rt_result_new", args: [disc, payload] }`).
            // Without this arm, a `Vec` inside a struct that's
            // wrapped in `Result::Ok(R { xs: v })` was not
            // recognised as moved-into-return and the drop pass
            // freed it before the caller unwrapped, producing a
            // dangling Vec in the returned `Result`.
            for stmt in &block.stmts {
                let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                    continue;
                };
                if let Rvalue::CallIntrinsic { name, args } = rvalue {
                    // `gos_store(obj, off, val)`: storing `val` into heap
                    // object `obj`. When `obj` escapes into the return
                    // value (a recursive-enum payload, e.g.
                    // `J::Arr(v)` stored as `gos_store(arr, 8, v)` then
                    // `return arr`), `val` escapes with it. Freeing `val`
                    // here would dangle the returned object's child
                    // pointer - exactly the `Vec`-in-enum crash.
                    if *name == "gos_store"
                        && let Some(Operand::Copy(obj_p)) = args.first()
                        && obj_p.projection.is_empty()
                    {
                        let obj_idx = obj_p.local.0 as usize;
                        if obj_idx < moved_into_return.len() && moved_into_return[obj_idx] {
                            if let Some(val) = args.get(2) {
                                // A Vec payload stored into an enum box is
                                // balanced (constructor retain + box-owned
                                // free through the kind-tagged meta), so
                                // the frame's own free stays; only
                                // non-container children escape with the
                                // returned box.
                                let balanced =
                                    enum_box_locals.get(obj_idx).copied().unwrap_or(false)
                                        && (is_container_local(val)
                                            || (closure_env_locals[obj_idx]
                                                && is_shared_handle_local(val)));
                                if !balanced {
                                    propagate_call_args(
                                        std::slice::from_ref(val),
                                        &mut moved_into_return,
                                        &mut changed,
                                    );
                                }
                            }
                        }
                        continue;
                    }
                }
                if place.projection.is_empty()
                    && let Rvalue::CallIntrinsic { args, .. } = rvalue
                {
                    let dest_idx = place.local.0 as usize;
                    if dest_idx >= moved_into_return.len() || !moved_into_return[dest_idx] {
                        continue;
                    }
                    propagate_call_args(args, &mut moved_into_return, &mut changed);
                }
            }
            // `gos_rt_vec_push(container, elem)`: the element's heap
            // ownership moves into the container, which deep-frees its direct
            // elements on drop or carries them to the caller when returned -
            // either way an independent drop of the element here would
            // double-free / dangle. Mark the direct element unconditionally.
            // Done inside the fixpoint (not a separate pass) so a pushed enum's
            // own escaped children - `inner` in `outer.push(J::Arr(inner))`,
            // reached via the `gos_store` rule above - propagate through
            // arbitrarily deep nesting.
            //
            // The element's TRANSITIVE children only escape when the container
            // itself does. When the pushed element is a tuple aggregate
            // `(k, J::Map(inner))`, the nested enum box and the `inner` Vec it
            // owns reach the caller only if the container is returned; then
            // walking the copy-edge graph back from the element suppresses
            // their drops so they survive the escape. When the container is
            // freed locally its deep-free reclaims the direct tuple element but
            // does not recurse into the nested Vec's own elements, so those keep
            // their independent drops - suppressing them unconditionally would
            // leak. Gate the copy-edge walk on the container being
            // moved-into-return.
            // An element store (`xs[i] = x`) hands its value over the same
            // way: the slot releases what it held and keeps the new word.
            if let Terminator::Call { callee, args, .. } = &block.terminator
                && let Operand::Const(ConstValue::Str(name)) = callee
                && let Some(elem_op @ Operand::Copy(p)) = if is_element_push(name) {
                    args.get(1)
                } else if name.starts_with("gos_rt_vec_set") && args.len() == 3
                    || name.starts_with("gos_rt_vec_insert")
                        && matches!(args.last(), Some(Operand::Copy(p))
                            if p.projection.is_empty()
                                && matches!(
                                    tcx.kind_of(body.locals[p.local.0 as usize].ty),
                                    TyKind::HashMap { .. }
                                ))
                {
                    args.last()
                } else {
                    None
                }
                && p.projection.is_empty()
                && !is_container_local(elem_op)
                // A store that copies the element leaves the frame its own.
                && !stores_table_value_copy(tcx, body, name, args, p.local)
            {
                let idx = p.local.0 as usize;
                if idx < moved_into_return.len() && !moved_into_return[idx] {
                    moved_into_return[idx] = true;
                    changed = true;
                }
                if let Some(Operand::Copy(container)) = args.first()
                    && container.projection.is_empty()
                    && (container.local.0 as usize) < moved_into_return.len()
                    && moved_into_return[container.local.0 as usize]
                {
                    // Walk the copy-edge graph back from the element's children
                    // (a tuple aggregate's `Copy(enum_box)` operand), marking
                    // each transitively. Starting from `p.local` rather than
                    // calling `propagate_call_args` avoids its short-circuit on
                    // the already-marked element, which would stop before the
                    // enum box. Marking the enum box lets the fixpoint's
                    // `gos_enum_tag` / `gos_store` rules carry moved-ness on to
                    // the nested `inner` Vec.
                    let mut stack = vec![p.local];
                    while let Some(cur) = stack.pop() {
                        let cur_idx = cur.0 as usize;
                        if cur_idx >= copy_edges_to.len() {
                            continue;
                        }
                        for src in copy_edges_to[cur_idx].clone() {
                            let src_idx = src.0 as usize;
                            if src_idx < moved_into_return.len() && !moved_into_return[src_idx] {
                                moved_into_return[src_idx] = true;
                                changed = true;
                                stack.push(src);
                            }
                        }
                    }
                }
            }
            if let Terminator::Call {
                callee,
                destination,
                args,
                ..
            } = &block.terminator
            {
                if !destination.projection.is_empty() {
                    continue;
                }
                let dest_idx = destination.local.0 as usize;
                if dest_idx >= moved_into_return.len() || !moved_into_return[dest_idx] {
                    continue;
                }
                // Only aggregate-constructor callees actually move
                // their args into the destination value. Generic
                // Calls (println, str_concat, map_get_or, every
                // user fn) consume their args without retaining
                // them, so propagating "moved" through their args
                // would mark unrelated heap-owning locals as
                // moved-into-return and silently skip their drops.
                if !is_aggregate_ctor_callee(callee) {
                    continue;
                }
                propagate_call_args(args, &mut moved_into_return, &mut changed);
            }
        }
    }

    // A table the frame owns, wrapped for the last time into an `Ok` / `Some`
    // the frame answers, leaves with the answer on that path only. It keeps its
    // own reclaim and is emptied right after the wrap, so the reclaim frees it
    // on a path that answers something else and is a no-op on the one that
    // hands it over.
    let mut wrapped_tables: Vec<(usize, Local, Local)> = Vec::new();
    {
        let mut edge_count = vec![0usize; body.locals.len()];
        // Mentions as an operand of an intrinsic or an aggregate, any of which
        // could carry the table somewhere this walk does not follow.
        let mut held_in = vec![0usize; body.locals.len()];
        for stmt in body.blocks.iter().flat_map(|b| &b.stmts) {
            if let StatementKind::Assign {
                rvalue:
                    Rvalue::CallIntrinsic { args: operands, .. } | Rvalue::Aggregate { operands, .. },
                ..
            } = &stmt.kind
            {
                for op in operands {
                    if let Operand::Copy(p) = op
                        && let Some(count) = held_in.get_mut(p.local.0 as usize)
                    {
                        *count += 1;
                    }
                }
            }
        }
        for edges in &copy_edges_to {
            for src in edges {
                if let Some(count) = edge_count.get_mut(src.0 as usize) {
                    *count += 1;
                }
            }
        }
        // Each return may wrap the same owner (`if done { return Ok(out) }` and
        // a final `Ok(out)`). The rule holds when those wraps are every place
        // the owner goes, so a path that wraps nothing (a `?` exit) still
        // reclaims it.
        let mut wraps: Vec<Vec<(usize, Local)>> = vec![Vec::new(); body.locals.len()];
        for (bi, block) in body.blocks.iter().enumerate() {
            for (si, stmt) in block.stmts.iter().enumerate() {
                let StatementKind::Assign {
                    place,
                    rvalue:
                        Rvalue::CallIntrinsic {
                            name: "gos_rt_result_new",
                            args,
                        },
                } = &stmt.kind
                else {
                    continue;
                };
                let Some(Operand::Copy(p)) = args.get(1) else {
                    continue;
                };
                let payload = p.local.0 as usize;
                if !place.projection.is_empty()
                    || !p.projection.is_empty()
                    || payload <= arity
                    || payload >= owner_ctor.len()
                    || !moved_into_return[place.local.0 as usize]
                    || aliased[payload]
                    || !owner_ctor[payload].is_some_and(|free| {
                        matches!(
                            free,
                            "gos_rt_map_free"
                                | "gos_rt_set_free"
                                | "gos_rt_deque_free"
                                | "gos_rt_vec_free"
                        )
                    })
                    || !copy_is_last_use(body, (bi, si), p.local)
                {
                    continue;
                }
                wraps[payload].push((bi, place.local));
            }
        }
        for (payload, sites) in wraps.iter().enumerate() {
            if sites.is_empty()
                || edge_count[payload] != sites.len()
                || held_in[payload] != sites.len()
            {
                continue;
            }
            moved_into_return[payload] = false;
            // A sequence is counted, and the wrap mints the answer's share
            // of it, so the frame's reclaim stays on every path. A table
            // has no count, so the one the answer takes is emptied here.
            if owner_ctor[payload] != Some("gos_rt_vec_free") {
                let local = Local(u32::try_from(payload).expect("local overflow"));
                wrapped_tables.extend(sites.iter().map(|&(bi, answer)| (bi, answer, local)));
            }
        }
    }
    // (`gos_rt_vec_push` element-ownership transfer is handled inside
    // the fixpoint above so it composes with the `gos_store` rule for
    // arbitrarily deep enum/container nesting.)

    // A `HashMap` consumed as an operand of a struct/tuple `Rvalue::Aggregate`
    // is MOVED into that aggregate's field WHEN nothing mints a share for the
    // slot: ownership transfers and the aggregate's field-death release is the
    // only one, so freeing it here too would double-free. A slot the retain
    // pass gives a table of its own is the other side of that condition - the
    // frame still owns what it built and releases it here.
    //
    // A `Vec` / `[T]` operand is the other case and is deliberately absent:
    // the construction mints the field's share, so the frame keeps the release
    // of the sequence it built. Suppressing that release left the
    // construction's own share with nothing to return it, and a frame building
    // such a value in a loop held every buffer it ever built.
    let moved_into_aggregate = {
        let mut moved = vec![false; body.locals.len()];
        // A slot that takes a table of its own (the retain pass's aggregate
        // arm) leaves the frame the release of the one it built - the same
        // schedule a `Set`, a `Deque`, and a heap operand already run.
        for block in &body.blocks {
            for stmt in &block.stmts {
                if let StatementKind::Assign {
                    place,
                    rvalue: Rvalue::Aggregate { operands, .. },
                } = &stmt.kind
                {
                    for (idx, op) in operands.iter().enumerate() {
                        if let Operand::Copy(p) = op
                            && p.projection.is_empty()
                            && (p.local.0 as usize) < moved.len()
                            && matches!(
                                tcx.kind_of(body.locals[p.local.0 as usize].ty),
                                TyKind::HashMap { .. }
                            )
                            && !aggregate_slot_takes_own_container(
                                tcx, body, place, idx, p, &call_dest,
                            )
                        {
                            moved[p.local.0 as usize] = true;
                        }
                    }
                }
            }
        }
        moved
    };

    let mints_own_share = aggregates_minting_their_own_share(body, tcx, user_fn_names);

    // Pass 3: collect drop targets in stable local-index order.
    // The constructor-name → free-name table already restricts
    // candidates to runtime container shapes; we trust the MIR's
    // type assignment and skip a redundant TyKind check here.
    let _ = TyKind::Bool; // silence unused-import lint outside the closure
    // A store into a module global hands the container to a cell that outlives
    // every frame, so the frame that built it keeps no claim on it.
    let stored_in_static = {
        let mut stored = vec![false; body.locals.len()];
        for block in &body.blocks {
            for stmt in &block.stmts {
                if let StatementKind::StaticStore {
                    value: Operand::Copy(p),
                    ..
                } = &stmt.kind
                    && p.projection.is_empty()
                    && (p.local.0 as usize) < stored.len()
                {
                    stored[p.local.0 as usize] = true;
                }
            }
        }
        stored
    };
    // A value container sent through a channel is the receiver's from then
    // on: its handle carries no count, so the send hands the table itself over
    // and the sender keeps no claim on it.
    let mut sent_away = vec![false; owner_ctor.len()];
    for block in &body.blocks {
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            ..
        } = &block.terminator
            && matches!(
                name.as_str(),
                "gos_rt_chan_send" | "gos_rt_chan_try_send" | "gos_rt_chan_send_select_arm"
            )
            && let Some(Operand::Copy(value)) = args.get(1)
            && value.projection.is_empty()
            && (value.local.0 as usize) < sent_away.len()
        {
            sent_away[value.local.0 as usize] = true;
        }
    }
    let drop_targets_all: Vec<(Local, &'static str)> = (0..owner_ctor.len())
        .filter_map(|i| {
            let free = owner_ctor[i]?;
            if stored_in_static[i] {
                return None;
            }
            if sent_away[i]
                && matches!(
                    free,
                    "gos_rt_map_free" | "gos_rt_set_free" | "gos_rt_deque_free"
                )
            {
                return None;
            }
            if (moved_into_return[i] || moved_into_aggregate[i]) && !mints_own_share[i] {
                return None;
            }
            Some((Local(i as u32), free))
        })
        .collect();
    // A table this frame does not free hands the caller the share it has.
    if let Some((share, _)) = table_share_helpers(tcx, body.locals[0].ty) {
        for &table in &returned_shared {
            if drop_targets_all.iter().any(|(local, _)| *local == table) {
                continue;
            }
            for block in &mut body.blocks {
                for at in 1..block.stmts.len() {
                    let returned = matches!(&block.stmts[at - 1].kind, StatementKind::Assign {
                        place,
                        rvalue: Rvalue::Use(Operand::Copy(src)),
                    } if *place == Place::local(Local::RETURN) && *src == Place::local(table));
                    let shared = matches!(&block.stmts[at].kind, StatementKind::Assign {
                        rvalue: Rvalue::CallIntrinsic { name, .. },
                        ..
                    } if *name == share);
                    if returned && shared {
                        block.stmts[at].kind = StatementKind::Nop;
                    }
                }
            }
        }
    }

    // A vector that escapes through one return still belongs to this frame
    // at a different return. Comparing allocation identity handles joined
    // copy chains without treating every possible escape as a global move.
    let conditional_vectors: Vec<Local> = if matches!(
        tcx.kind_of(body.locals[0].ty),
        TyKind::Vec(_) | TyKind::Slice(_)
    ) {
        (1..owner_ctor.len())
            .filter(|&i| {
                owner_ctor[i] == Some("gos_rt_vec_free")
                    && moved_into_return[i]
                    && !mints_own_share[i]
                    && !stored_in_static[i]
            })
            .map(|i| Local(u32::try_from(i).expect("local overflow")))
            .collect()
    } else {
        Vec::new()
    };
    for local in &conditional_vectors {
        body.blocks[0].stmts.insert(
            0,
            Statement {
                kind: StatementKind::Assign {
                    place: Place::local(*local),
                    rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                },
                span: body.span,
                inlined: None,
            },
        );
    }

    // Non-aliased container ctor locals get full per-site management below
    // (zero-init + drop-before-overwrite + at-return, all null-safe) so a
    // container rebuilt each loop iteration frees every prior allocation
    // instead of leaking all but the last. Aliased locals (the source of a
    // bare `Copy`) are left to the conservative return-only path - freeing one
    // before its reassignment could dangle the alias. Locals captured by a
    // call were already disqualified from `owner_ctor` in pass 1. `aliased`
    // was computed once after pass 1 and shared with the move-transfer.
    let reuse: Vec<(Local, &'static str)> = drop_targets_all
        .iter()
        .filter(|(l, free)| {
            // Every counted container reclaims per site, not only the two
            // that were named here: a `Set`, a `Deque`, a `Queue`, and a
            // `Stack` rebuilt each iteration reached the return-only path and
            // so freed all but the last. A `http::Response` box is the same
            // per-site shape: one built per turn of a loop is reclaimed on
            // each turn rather than growing the process by one response, and
            // so is the lazy state a loop over an adapter chain builds.
            // A parameter arrives holding the caller's value, so it is never
            // zero-initialised for per-site reclaim.
            !aliased[l.0 as usize]
                && l.0 as usize > body.arity as usize
                && matches!(
                    *free,
                    "gos_rt_vec_free"
                        | "gos_rt_map_free"
                        | "gos_rt_set_free"
                        | "gos_rt_deque_free"
                        | "gos_rt_http_response_free"
                        | "gos_rt_lazy_iter_drop_i64"
                        | "gos_rt_lazy_iter_drop_pair_i64"
                )
        })
        .copied()
        .collect();
    let reuse_set: std::collections::BTreeSet<u32> = reuse.iter().map(|(l, _)| l.0).collect();
    let drop_targets: Vec<(Local, &'static str)> = drop_targets_all
        .into_iter()
        .filter(|(l, _)| !reuse_set.contains(&l.0))
        .collect();

    // A conditional call result can feed a phi through several bare copies.
    // Aliasing excludes it from per-site reuse, but it still owns the call's
    // reference. Initialize these vector owners to null so every return can
    // release them, including returns reached without executing the call.
    // Otherwise must-init rejects the cleanup at the branch join and strands
    // the original vector even when the final binding clones its storage.
    for (local, free) in &drop_targets {
        if *free == "gos_rt_vec_free" && local.0 as usize > arity {
            body.blocks[0].stmts.insert(
                0,
                Statement {
                    kind: StatementKind::Assign {
                        place: Place::local(*local),
                        rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                    },
                    span: body.span,
                    inlined: None,
                },
            );
        }
    }

    if drop_targets.is_empty() && reuse.is_empty() && conditional_vectors.is_empty() {
        return merged_tables;
    }

    // Per-target must-init dataflow. For each drop target `L`,
    // compute `init_at_return[L][R]` - `true` when every path from
    // entry to Return block `R` passes through at least one
    // definition of `L`. A definition is a Call terminator whose
    // destination is `L` or a stmt-position assignment to `L`.
    //
    // The earlier (type-only) pass scheduled a free at every
    // Return for every recognised owner local, including shapes
    // like `let m: HashMap<...>; if cond { m = HashMap::new() };
    // return m;` where the `else` branch reaches Return without
    // ever initialising `m`. Calling `gos_rt_map_free` on the
    // uninit slot aborts in the allocator metadata probe.
    //
    // Approach: minimal forward dataflow with intersection at
    // joins (the "must-init" lattice). Drops are emitted only at
    // Return blocks where the target is must-init at the point of
    // return; cases where the proof is undecidable (irreducible
    // CFG, complex loops) conservatively skip the drop - a leak
    // is preferable to a free of uninit memory.
    let init_at_return = compute_init_at_returns(body, &drop_targets);

    for block_idx in 0..last_block {
        if !matches!(body.blocks[block_idx].terminator, Terminator::Return) {
            continue;
        }
        let span = body.blocks[block_idx].span;
        for local in &conditional_vectors {
            let dest = Local(u32::try_from(body.locals.len()).expect("local overflow"));
            body.locals.push(LocalDecl {
                ty: tcx.unit_interned().unwrap_or(body.locals[0].ty),
                debug_name: None,
                mutable: false,
                region: false,
            });
            body.blocks[block_idx].stmts.push(Statement {
                kind: StatementKind::Assign {
                    place: Place::local(dest),
                    rvalue: Rvalue::CallIntrinsic {
                        name: "gos_rt_vec_free_unless_returned",
                        args: vec![
                            Operand::Copy(Place::local(*local)),
                            Operand::Copy(Place::local(Local::RETURN)),
                        ],
                    },
                },
                span,
                inlined: None,
            });
        }
        let init_row = &init_at_return[block_idx];
        for (target_idx, (local, free_name)) in drop_targets.iter().enumerate() {
            if !init_row[target_idx] {
                continue;
            }
            let dest = Local(u32::try_from(body.locals.len()).expect("local overflow"));
            let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
            body.locals.push(LocalDecl {
                ty: unit_ty,
                debug_name: None,
                mutable: false,
                region: false,
            });
            // Emit the free as a CallIntrinsic stmt - the cranelift
            // lowerer's statement path handles it without any block
            // rewiring. `gos_rt_aggr_free` needs a second `size`
            // arg the codegen derives from the local's type; all
            // other helpers (Vec/Map/Set/...) are single-arg.
            // `gos_rt_aggr_free` takes 2 args (ptr + size); the
            // other heap-container free helpers take only the
            // receiver pointer.
            let args = if *free_name == "gos_rt_aggr_free" {
                let size = aggr_size_bytes(tcx, body.locals[local.0 as usize].ty);
                vec![
                    Operand::Copy(Place::local(*local)),
                    Operand::Const(ConstValue::Int(i128::from(size))),
                ]
            } else {
                vec![Operand::Copy(Place::local(*local))]
            };
            body.blocks[block_idx].stmts.push(Statement {
                kind: StatementKind::Assign {
                    place: Place::local(dest),
                    rvalue: Rvalue::CallIntrinsic {
                        name: free_name,
                        args,
                    },
                },
                span,
                inlined: None,
            });
        }
    }

    // drop-before-overwrite for aggregate
    // reassignments. Skip sites where the local is not provably
    // initialised on every path leading to this statement -
    // freeing an uninitialised aggregate local reads garbage from
    // the Cranelift Variable slot and aborts in `__libc_free`.
    //
    // For each candidate site, compute "is local must-init at
    // block entry?" via the same dataflow used by
    // `compute_init_at_returns`. Then walk the block statements
    // up to `stmt_idx`, updating must-init on each Assign to
    // this local. Drop is emitted only if must-init is true at
    // the point of the candidate stmt.
    let candidate_locals: Vec<Local> = drop_before_sites
        .iter()
        .map(|(_, _, l, _)| *l)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let init_at_each_return = if candidate_locals.is_empty() {
        Vec::new()
    } else {
        let targets: Vec<(Local, &'static str)> = candidate_locals
            .iter()
            .map(|l| (*l, "gos_rt_aggr_free"))
            .collect();
        compute_init_at_block_entries(body, &targets)
    };
    let local_to_target_idx: std::collections::BTreeMap<Local, usize> = candidate_locals
        .iter()
        .enumerate()
        .map(|(i, l)| (*l, i))
        .collect();
    let must_init_at = |block_idx: usize, stmt_idx: usize, local: Local| -> bool {
        let Some(target_idx) = local_to_target_idx.get(&local) else {
            return false;
        };
        if block_idx >= init_at_each_return.len() {
            return false;
        }
        let mut init = init_at_each_return[block_idx][*target_idx];
        // Walk stmts up to stmt_idx and update must-init based on
        // Assign destinations.
        for (i, stmt) in body.blocks[block_idx].stmts.iter().enumerate() {
            if i >= stmt_idx {
                break;
            }
            if let StatementKind::Assign { place, .. } = &stmt.kind
                && place.projection.is_empty()
                && place.local == local
            {
                init = true;
            }
        }
        init
    };
    drop_before_sites.sort_by_key(|a| (a.0, a.1));
    let drop_before_sites: Vec<_> = drop_before_sites
        .into_iter()
        .filter(|(b, s, l, _)| must_init_at(*b, *s, *l))
        .collect();
    for (block_idx, stmt_idx, local, size) in drop_before_sites.into_iter().rev() {
        if block_idx >= body.blocks.len() {
            continue;
        }
        let span = body.blocks[block_idx]
            .stmts
            .get(stmt_idx)
            .map_or(body.blocks[block_idx].span, |s| s.span);
        let dest = Local(u32::try_from(body.locals.len()).expect("local overflow"));
        let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
        body.locals.push(LocalDecl {
            ty: unit_ty,
            debug_name: None,
            mutable: false,
            region: false,
        });
        let drop_stmt = Statement {
            kind: StatementKind::Assign {
                place: Place::local(dest),
                rvalue: Rvalue::CallIntrinsic {
                    name: "gos_rt_aggr_free",
                    args: vec![
                        Operand::Copy(Place::local(local)),
                        Operand::Const(ConstValue::Int(i128::from(size))),
                    ],
                },
            },
            span,
            inlined: None,
        };
        body.blocks[block_idx].stmts.insert(stmt_idx, drop_stmt);
    }

    // Drop-before-overwrite at each move-transfer copy `dst = Copy(src)`:
    // free `dst`'s previous value before it is rebound, so a container
    // moved into an outer binding every loop iteration reclaims each prior
    // buffer. Null-safe on the first pass via the reuse zero-init below.
    // Restricted to `dst` locals that reached `reuse` (a non-aliased
    // Vec/Map owner not moved into the return slot); a `dst` moved into the
    // return is freed by the caller instead. Inserted in reverse
    // (block, stmt) order so earlier statement indices stay valid, and
    // before the reuse zero-init prepends at block 0.
    if !move_copy_sites.is_empty() {
        let mut sites: Vec<(usize, usize, Local, &'static str)> = move_copy_sites
            .iter()
            .filter_map(|&(bi, si, dst)| {
                reuse
                    .iter()
                    .find(|(l, _)| *l == dst)
                    .map(|(_, free)| (bi, si, dst, *free))
            })
            .collect();
        sites.sort_by_key(|&(bi, si, _, _)| (bi, si));
        let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
        for (block_idx, stmt_idx, local, free_name) in sites.into_iter().rev() {
            if block_idx >= body.blocks.len() || stmt_idx > body.blocks[block_idx].stmts.len() {
                continue;
            }
            let dest = Local(u32::try_from(body.locals.len()).expect("local overflow"));
            body.locals.push(LocalDecl {
                ty: unit_ty,
                debug_name: None,
                mutable: false,
                region: false,
            });
            let span = body.blocks[block_idx]
                .stmts
                .get(stmt_idx)
                .map_or(body.blocks[block_idx].span, |s| s.span);
            body.blocks[block_idx].stmts.insert(
                stmt_idx,
                Statement {
                    kind: StatementKind::Assign {
                        place: Place::local(dest),
                        rvalue: Rvalue::CallIntrinsic {
                            name: free_name,
                            args: vec![Operand::Copy(Place::local(local))],
                        },
                    },
                    span,
                    inlined: None,
                },
            );
        }
    }

    // Empty each table right after the wrap that hands it to the answer, found
    // by its content for the same reason as the moved origins below.
    for &(block_idx, carrier, table) in &wrapped_tables {
        let Some(block) = body.blocks.get_mut(block_idx) else {
            continue;
        };
        let Some(wrap_idx) = block.stmts.iter().position(|stmt| {
            matches!(
                &stmt.kind,
                StatementKind::Assign {
                    place,
                    rvalue: Rvalue::CallIntrinsic { name: "gos_rt_result_new", args },
                } if place.projection.is_empty()
                    && place.local == carrier
                    && matches!(args.get(1), Some(Operand::Copy(p))
                        if p.projection.is_empty() && p.local == table)
            )
        }) else {
            continue;
        };
        let span = block.stmts[wrap_idx].span;
        block.stmts.insert(
            wrap_idx + 1,
            Statement {
                kind: StatementKind::Assign {
                    place: Place::local(table),
                    rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                },
                span,
                inlined: None,
            },
        );
    }

    // Empty each moved origin right after the copy that moved it. The copy is
    // found by its content, since the insertions above shift statement indices.
    for &(block_idx, dst, src, origin) in &moved_sources {
        let Some(block) = body.blocks.get_mut(block_idx) else {
            continue;
        };
        let Some(copy_idx) = block.stmts.iter().position(|stmt| {
            matches!(
                &stmt.kind,
                StatementKind::Assign { place, rvalue: Rvalue::Use(Operand::Copy(from)) }
                    if place.projection.is_empty()
                        && place.local == dst
                        && from.projection.is_empty()
                        && from.local == src
            )
        }) else {
            continue;
        };
        let span = block.stmts[copy_idx].span;
        block.stmts.insert(
            copy_idx + 1,
            Statement {
                kind: StatementKind::Assign {
                    place: Place::local(origin),
                    rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                },
                span,
                inlined: None,
            },
        );
    }

    // Dedicated lifetime for non-aliased Vec/Map ctor locals: zero-init at
    // entry (null), free the previous value before each ctor-Call that
    // reassigns the local (loop reuse), and free the final value at every
    // Return. Every free is null-safe (`gos_rt_vec_free` / `gos_rt_map_free`
    // no-op on null), so this needs no path-sensitive must-init proof and never
    // double-frees: the drop-before frees prior allocations, the at-Return
    // frees the last one, and a never-constructed local stays null.
    if !reuse.is_empty() {
        let span0 = body.blocks[0].span;
        for (local, _) in reuse.iter().rev() {
            body.blocks[0].stmts.insert(
                0,
                Statement {
                    kind: StatementKind::Assign {
                        place: Place::local(*local),
                        rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                    },
                    span: span0,
                    inlined: None,
                },
            );
        }
        let free_of: std::collections::BTreeMap<u32, &'static str> =
            reuse.iter().map(|(l, f)| (l.0, *f)).collect();
        // (block_idx, free_name, local) - each appended to the block's stmts,
        // i.e. just before its terminator.
        let mut sites: Vec<(usize, &'static str, Local)> = Vec::new();
        for (block_idx, block) in body.blocks.iter().enumerate() {
            match &block.terminator {
                Terminator::Call {
                    destination, args, ..
                } if destination.projection.is_empty() => {
                    // A call that READS its own destination (`xs = f(xs)`)
                    // still needs the old value live when it runs, so the
                    // drop-before-overwrite is skipped there; the prior
                    // binding is reclaimed by the at-return free instead.
                    let self_read = args.iter().any(|a| {
                        matches!(a, Operand::Copy(p)
                            if p.projection.is_empty() && p.local == destination.local)
                    });
                    if !self_read && let Some(&free_name) = free_of.get(&destination.local.0) {
                        sites.push((block_idx, free_name, destination.local));
                    }
                }
                Terminator::Return => {
                    for (local, free_name) in &reuse {
                        sites.push((block_idx, *free_name, *local));
                    }
                }
                _ => {}
            }
        }
        // A map taken out of an owned carrier is defined by a statement, so
        // its previous value is freed just before that statement runs.
        let mut stmt_sites: Vec<(usize, usize, &'static str, Local)> = Vec::new();
        for (block_idx, block) in body.blocks.iter().enumerate() {
            for (stmt_idx, stmt) in block.stmts.iter().enumerate() {
                if let StatementKind::Assign {
                    place,
                    rvalue:
                        Rvalue::CallIntrinsic {
                            name: "gos_rt_result_payload",
                            ..
                        },
                } = &stmt.kind
                    && place.projection.is_empty()
                    && let Some(&free_name) = free_of.get(&place.local.0)
                {
                    stmt_sites.push((block_idx, stmt_idx, free_name, place.local));
                }
            }
        }
        let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
        for (block_idx, stmt_idx, free_name, local) in stmt_sites.into_iter().rev() {
            let dest = Local(u32::try_from(body.locals.len()).expect("local overflow"));
            body.locals.push(LocalDecl {
                ty: unit_ty,
                debug_name: None,
                mutable: false,
                region: false,
            });
            let span = body.blocks[block_idx].span;
            body.blocks[block_idx].stmts.insert(
                stmt_idx,
                Statement {
                    kind: StatementKind::Assign {
                        place: Place::local(dest),
                        rvalue: Rvalue::CallIntrinsic {
                            name: free_name,
                            args: vec![Operand::Copy(Place::local(local))],
                        },
                    },
                    span,
                    inlined: None,
                },
            );
        }
        for (block_idx, free_name, local) in sites {
            let dest = Local(u32::try_from(body.locals.len()).expect("local overflow"));
            body.locals.push(LocalDecl {
                ty: unit_ty,
                debug_name: None,
                mutable: false,
                region: false,
            });
            let span = body.blocks[block_idx].span;
            body.blocks[block_idx].stmts.push(Statement {
                kind: StatementKind::Assign {
                    place: Place::local(dest),
                    rvalue: Rvalue::CallIntrinsic {
                        name: free_name,
                        args: vec![Operand::Copy(Place::local(local))],
                    },
                },
                span,
                inlined: None,
            });
        }
    }
    merged_tables
}
