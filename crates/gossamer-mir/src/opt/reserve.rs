/// Capacity planning only applies to a statically known `HashMap` local.
fn is_hashmap_local(body: &Body, tcx: &TyCtxt, local: Local) -> bool {
    let Some(decl) = body.locals.get(local.0 as usize) else {
        return false;
    };
    matches!(tcx.kind_of(decl.ty), TyKind::HashMap { .. })
}

fn reserve_bound_available_at_entry(body: &Body, bound: &Operand, allocation: BlockId) -> bool {
    match bound {
        Operand::Const(_) => true,
        Operand::Copy(place) if place.projection.is_empty() => {
            if place.local.0 == 0 {
                return false;
            }
            // Parameters exist at function entry. A local must instead have
            // one whole-local definition that dominates the constructor; a
            // second write anywhere in the body means a loop back-edge or a
            // branch can change the reserve bound, so remain conservative.
            place.local.0 <= body.arity
                || single_local_definition(body, place.local)
                    .is_some_and(|definition| block_dominates(body, definition, allocation))
        }
        _ => false,
    }
}

/// Returns the sole block that defines `local`, counting both statement and
/// call-result writes. Projection writes count too: a reserve bound must be
/// immutable for the whole loop, not merely free of direct scalar writes.
fn single_local_definition(body: &Body, local: Local) -> Option<BlockId> {
    let mut definition = None;
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign { place, .. } = &stmt.kind
                && place.local == local
            {
                if definition.replace(block.id).is_some() {
                    return None;
                }
            }
        }
        if let Terminator::Call { destination, .. } = &block.terminator
            && destination.local == local
        {
            if definition.replace(block.id).is_some() {
                return None;
            }
        }
    }
    definition
}

/// True when every entry-to-`target` path passes through `gate`.
fn block_dominates(body: &Body, gate: BlockId, target: BlockId) -> bool {
    let Some(entry) = body.blocks.first().map(|block| block.id) else {
        return false;
    };
    if gate == target || gate == entry {
        return true;
    }
    let mut seen = HashSet::from([entry]);
    let mut work = VecDeque::from([entry]);
    while let Some(block_id) = work.pop_front() {
        if block_id == gate {
            continue;
        }
        if block_id == target {
            return false;
        }
        let Some(block) = body.blocks.get(block_id.0 as usize) else {
            return false;
        };
        for successor in terminator_successors(&block.terminator) {
            if successor != gate && seen.insert(successor) {
                work.push_back(successor);
            }
        }
    }
    true
}

fn counted_push_loop_bound(
    body: &Body,
    allocation: BlockId,
    start: BlockId,
    vec_local: Local,
) -> Option<Operand> {
    let mut seen = HashSet::new();
    let mut work = VecDeque::from([(start, 0usize)]);
    while let Some((bid, depth)) = work.pop_front() {
        if depth > 64 || !seen.insert(bid) {
            continue;
        }
        let block = body.blocks.get(bid.0 as usize)?;
        if let Some((body_entry, bound)) = counted_loop_body_and_bound(block)
            && allocation_precedes_loop(body, allocation, bid)
            && loop_body_has_exactly_one_vec_push(body, body_entry, bid, vec_local)
        {
            return Some(bound);
        }
        for succ in terminator_successors(&block.terminator) {
            work.push_back((succ, depth + 1));
        }
    }
    None
}

fn counted_insert_loop_bound(
    body: &Body,
    allocation: BlockId,
    start: BlockId,
    map_local: Local,
) -> Option<Operand> {
    let mut seen = HashSet::new();
    let mut work = VecDeque::from([(start, 0usize)]);
    while let Some((bid, depth)) = work.pop_front() {
        if depth > 64 || !seen.insert(bid) {
            continue;
        }
        let block = body.blocks.get(bid.0 as usize)?;
        if let Some((body_entry, bound)) = counted_loop_body_and_bound(block)
            && allocation_precedes_loop(body, allocation, bid)
            && loop_body_has_exactly_one_map_insert(body, body_entry, bid, map_local)
        {
            return Some(bound);
        }
        for succ in terminator_successors(&block.terminator) {
            work.push_back((succ, depth + 1));
        }
    }
    None
}

/// Whether the container is built once, ahead of the loop that fills it.
/// The reserve reasons about the whole loop, so it is only a capacity when
/// the allocation runs before the loop head - an allocation the loop body
/// itself performs runs once per iteration, and reserving the trip count
/// there sizes every one of those containers for the entire loop.
fn allocation_precedes_loop(body: &Body, allocation: BlockId, loop_head: BlockId) -> bool {
    block_dominates(body, allocation, loop_head)
}

fn counted_loop_body_and_bound(block: &BasicBlock) -> Option<(BlockId, Operand)> {
    let Terminator::SwitchInt {
        discriminant,
        arms,
        default,
    } = &block.terminator
    else {
        return None;
    };
    let cond_local = whole_copy_local(discriminant)?;
    let body_entry = *default;
    if !arms
        .iter()
        .any(|(value, target)| *value == 0 && *target != body_entry)
    {
        return None;
    }
    for stmt in &block.stmts {
        let StatementKind::Assign { place, rvalue } = &stmt.kind else {
            continue;
        };
        if place.local != cond_local || !place.projection.is_empty() {
            continue;
        }
        let Rvalue::BinaryOp {
            op: BinOp::Lt,
            lhs,
            rhs,
        } = rvalue
        else {
            continue;
        };
        if whole_copy_local(lhs).is_some() {
            return Some((body_entry, rhs.clone()));
        }
    }
    None
}

/// Proves that every loop-body path reaches the loop head after exactly one
/// push into `vec_local`. A reserve is only exact under that condition: seeing
/// one push somewhere is insufficient when another branch skips it or pushes
/// twice. Loops inside the candidate body and paths which leave the body are
/// deliberately rejected rather than guessed about.
fn loop_body_has_exactly_one_vec_push(
    body: &Body,
    entry: BlockId,
    loop_head: BlockId,
    vec_local: Local,
) -> bool {
    let mut seen = HashSet::new();
    let mut work = VecDeque::from([(entry, 0u8)]);
    let mut reached_head = false;
    while let Some((bid, pushes)) = work.pop_front() {
        if bid == loop_head {
            if pushes != 1 {
                return false;
            }
            reached_head = true;
            continue;
        }
        if !seen.insert((bid, pushes)) {
            // A cycle in the candidate body makes the number of pushes
            // unbounded or path-dependent, so it is not an exact reserve.
            return false;
        }
        let Some(block) = body.blocks.get(bid.0 as usize) else {
            return false;
        };
        let pushes = pushes.saturating_add(u8::from(terminator_pushes_vec(
            &block.terminator,
            vec_local,
        )));
        if pushes > 1 {
            return false;
        }
        let successors = terminator_successors(&block.terminator);
        if successors.is_empty() {
            return false;
        }
        for successor in successors {
            work.push_back((successor, pushes));
        }
    }
    reached_head
}

fn terminator_pushes_vec(term: &Terminator, vec_local: Local) -> bool {
    let Terminator::Call { callee, args, .. } = term else {
        return false;
    };
    if !matches!(callee, Operand::Const(ConstValue::Str(name)) if name == "gos_rt_vec_push" || name == "gos_rt_vec_push_i64")
    {
        return false;
    }
    args.first().and_then(whole_copy_local) == Some(vec_local)
}

fn loop_body_has_exactly_one_map_insert(
    body: &Body,
    entry: BlockId,
    loop_head: BlockId,
    map_local: Local,
) -> bool {
    let mut seen = HashSet::new();
    let mut work = VecDeque::from([(entry, 0u8)]);
    let mut reached_head = false;
    while let Some((bid, inserts)) = work.pop_front() {
        if bid == loop_head {
            if inserts != 1 {
                return false;
            }
            reached_head = true;
            continue;
        }
        if !seen.insert((bid, inserts)) {
            return false;
        }
        let Some(block) = body.blocks.get(bid.0 as usize) else {
            return false;
        };
        let inserts = inserts.saturating_add(u8::from(terminator_inserts_map(
            &block.terminator,
            map_local,
        )));
        if inserts > 1 {
            return false;
        }
        let successors = terminator_successors(&block.terminator);
        if successors.is_empty() {
            return false;
        }
        for successor in successors {
            work.push_back((successor, inserts));
        }
    }
    reached_head
}

fn terminator_inserts_map(term: &Terminator, map_local: Local) -> bool {
    let Terminator::Call { callee, args, .. } = term else {
        return false;
    };
    if !matches!(callee, Operand::Const(ConstValue::Str(name)) if matches!(name.as_str(),
        "gos_rt_map_insert"
            | "gos_rt_map_insert_i64_i64"
            | "gos_rt_map_insert_i64_i64_opt"
            | "gos_rt_map_insert_str_i64"
            | "gos_rt_map_insert_str_i64_opt"
            | "gos_rt_map_insert_typed_str_i64"
            | "gos_rt_map_insert_typed_str_i64_opt"
            | "gos_rt_map_insert_i64_str"
            | "gos_rt_map_insert_i64_str_opt"
            | "gos_rt_map_insert_str_str"
            | "gos_rt_map_insert_str_str_opt"
            | "gos_rt_map_insert_skey"
            | "gos_rt_map_insert_skey_opt"))
    {
        return false;
    }
    args.first().and_then(whole_copy_local) == Some(map_local)
}

fn terminator_successors(term: &Terminator) -> Vec<BlockId> {
    match term {
        Terminator::Goto { target } => vec![*target],
        Terminator::SwitchInt { arms, default, .. } => {
            let mut out = Vec::with_capacity(arms.len() + 1);
            out.push(*default);
            out.extend(arms.iter().map(|(_, target)| *target));
            out
        }
        Terminator::Assert { target, .. } => vec![*target],
        Terminator::Call {
            target: Some(target),
            ..
        } => vec![*target],
        Terminator::Return
        | Terminator::Unreachable | Terminator::Resume
        | Terminator::Panic { .. }
        | Terminator::Drop { .. }
        | Terminator::Call { target: None, .. } => Vec::new(),
    }
}

/// Fuses `strings::slice(input,start,end)?` immediately consumed by
/// `strconv::parse_i64` / `parse_f64` into a range parse helper. The helper
/// performs the same range and UTF-8 validation as `strings::slice`, then
/// parses the borrowed bytes without allocating a temporary runtime `String`.
///
/// This runs after drop insertion, when `?` has been lowered to result-disc /
/// payload blocks. It only fires when the unwrapped string local is otherwise
/// used for parse/release/zeroing, so user-visible `String` values still
/// materialise normally.
pub(crate) fn fuse_slice_parse_ranges(body: &mut Body) {
    let slice_by_result = slice_calls_by_result(body);
    if slice_by_result.is_empty() {
        return;
    }

    let mut payload_defs: HashMap<Local, Local> = HashMap::new();
    let mut copy_defs: HashMap<Local, Option<Local>> = HashMap::new();
    let mut bindings: Vec<(Local, usize, Local)> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        for stmt in &block.stmts {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            if !place.projection.is_empty() {
                continue;
            }
            match rvalue {
                Rvalue::CallIntrinsic { name, args }
                    if *name == "gos_rt_result_payload" && args.len() == 1 =>
                {
                    if let Some(src) = whole_copy_local(&args[0]) {
                        payload_defs.insert(place.local, src);
                    }
                }
                Rvalue::Use(op) => {
                    if let Some(src) = whole_copy_local(op) {
                        let prior = copy_defs.insert(place.local, Some(src));
                        if prior.is_some() {
                            copy_defs.insert(place.local, None);
                        }
                        bindings.push((place.local, bi, src));
                    }
                }
                _ => {}
            }
        }
    }

    let mut candidates: HashMap<Local, (usize, Vec<Operand>, usize)> = HashMap::new();
    for (str_local, bind_block, src) in bindings {
        let Some(result_local) = trace_payload_result(src, &copy_defs, &payload_defs) else {
            continue;
        };
        let Some((slice_block, range_args)) = slice_by_result.get(&result_local) else {
            continue;
        };
        if slice_parse_local_is_private(body, str_local) {
            candidates.insert(str_local, (*slice_block, range_args.clone(), bind_block));
        }
    }
    if candidates.is_empty() {
        return;
    }

    let mut changed: HashMap<Local, bool> = HashMap::new();
    for block in &mut body.blocks {
        let Terminator::Call { callee, args, .. } = &mut block.terminator else {
            continue;
        };
        let Some(str_local) = args.first().and_then(whole_copy_local) else {
            continue;
        };
        let Some((_, range_args, _)) = candidates.get(&str_local) else {
            continue;
        };
        let Operand::Const(ConstValue::Str(name)) = callee else {
            continue;
        };
        let helper = match name.as_str() {
            "gos_rt_strconv_parse_i64" => "gos_rt_strconv_parse_i64_range",
            "gos_rt_strconv_parse_f64" => "gos_rt_strconv_parse_f64_range",
            _ => continue,
        };
        *name = helper.to_string();
        args.clone_from(range_args);
        changed.insert(str_local, true);
    }

    for (str_local, (slice_block, _, bind_block)) in candidates {
        if !changed.get(&str_local).copied().unwrap_or(false) {
            continue;
        }
        let target = body.blocks[bind_block].id;
        body.blocks[slice_block].terminator = Terminator::Goto { target };
        for stmt in &mut body.blocks[bind_block].stmts {
            if assigns_whole_local(stmt, str_local) {
                stmt.kind = StatementKind::Nop;
            }
        }
    }
}

fn slice_calls_by_result(body: &Body) -> HashMap<Local, (usize, Vec<Operand>)> {
    let mut slice_by_result = HashMap::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        let Terminator::Call {
            callee,
            args,
            destination,
            target,
        } = &block.terminator
        else {
            continue;
        };
        if *target == Some(block.id) || args.len() != 3 {
            continue;
        }
        if !matches!(callee, Operand::Const(ConstValue::Str(name)) if name == "gos_rt_str_slice") {
            continue;
        }
        if destination.projection.is_empty() {
            slice_by_result.insert(destination.local, (bi, args.clone()));
        }
    }
    slice_by_result
}

fn whole_copy_local(op: &Operand) -> Option<Local> {
    match op {
        Operand::Copy(p) if p.projection.is_empty() => Some(p.local),
        _ => None,
    }
}

fn trace_payload_result(
    mut local: Local,
    copy_defs: &HashMap<Local, Option<Local>>,
    payload_defs: &HashMap<Local, Local>,
) -> Option<Local> {
    for _ in 0..16 {
        if let Some(result) = payload_defs.get(&local) {
            return Some(*result);
        }
        match copy_defs.get(&local).copied().flatten() {
            Some(next) if next != local => local = next,
            _ => return None,
        }
    }
    None
}

fn assigns_whole_local(stmt: &Statement, local: Local) -> bool {
    matches!(
        &stmt.kind,
        StatementKind::Assign { place, .. } if place.local == local && place.projection.is_empty()
    )
}

fn slice_parse_local_is_private(body: &Body, local: Local) -> bool {
    for block in &body.blocks {
        for stmt in &block.stmts {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            if place.local == local && place.projection.is_empty() {
                match rvalue {
                    Rvalue::Use(Operand::Const(ConstValue::Int(0))) => {}
                    Rvalue::Use(Operand::Copy(_)) => {}
                    _ => return false,
                }
            } else if rvalue_mentions_local(rvalue, local) {
                if !matches!(
                    rvalue,
                    Rvalue::CallIntrinsic { name, args }
                        if *name == "gos_rt_rc_release"
                            && args.len() == 1
                            && whole_copy_local(&args[0]) == Some(local)
                ) {
                    return false;
                }
            }
        }
        if terminator_mentions_local_forbidden(&block.terminator, local) {
            return false;
        }
    }
    true
}

fn terminator_mentions_local_forbidden(term: &Terminator, local: Local) -> bool {
    match term {
        Terminator::Call { callee, args, .. } => {
            let is_parse = matches!(
                callee,
                Operand::Const(ConstValue::Str(name))
                    if name == "gos_rt_strconv_parse_i64" || name == "gos_rt_strconv_parse_f64"
            );
            for (idx, arg) in args.iter().enumerate() {
                if operand_mentions_local(arg, local) && !(is_parse && idx == 0) {
                    return true;
                }
            }
            operand_mentions_local(callee, local)
        }
        Terminator::SwitchInt { discriminant, .. } => operand_mentions_local(discriminant, local),
        Terminator::Assert { cond, msg, .. } => {
            operand_mentions_local(cond, local)
                || msg.operands().any(|op| operand_mentions_local(op, local))
        }
        Terminator::Drop { place, .. } => place_mentions_local(place, local),
        Terminator::Goto { .. }
        | Terminator::Return
        | Terminator::Unreachable | Terminator::Resume
        | Terminator::Panic { .. } => false,
    }
}
/// Turns the deep clone introduced for a source-level three-way Vec swap
/// back into an ownership-preserving pointer move:
///
/// ```text
/// tmp = clone(left); left = right; right = tmp
/// ```
///
/// A normal `let tmp = left` must retain value semantics because either
/// binding may subsequently mutate independently. In this exact permutation,
/// however, `left` is overwritten before `tmp` is observed, so cloning the
/// full buffer is unnecessary. Radix-sort's per-pass ping-pong swap otherwise
/// copied the entire input on every pass and retained those copies until
/// function exit.
pub(crate) fn elide_vec_clone_in_three_way_swaps(body: &mut Body) {
    let mut rewrites = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            destination,
            target: Some(target),
        } = &block.terminator
        else {
            continue;
        };
        if name != "gos_rt_vec_clone"
            || args.len() != 1
            || !destination.projection.is_empty()
        {
            continue;
        }
        let Operand::Copy(source) = &args[0] else {
            continue;
        };
        if !source.projection.is_empty() {
            continue;
        }
        let Some(next) = body.blocks.get(target.0 as usize) else {
            continue;
        };
        let mut copies = next.stmts.iter().filter_map(|stmt| match &stmt.kind {
            StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(source)),
            } if place.projection.is_empty() && source.projection.is_empty() => {
                Some((place, source))
            }
            _ => None,
        });
        let (Some((first_dst, first_src)), Some((second_dst, second_src))) =
            (copies.next(), copies.next())
        else {
            continue;
        };
        if first_dst.local == source.local
            && second_dst.local == first_src.local
            && second_src.local == destination.local
            && source.local != first_src.local
        {
            rewrites.push((bi, source.clone(), destination.clone(), *target, block.span));
        }
    }
    for (bi, source, destination, target, span) in rewrites {
        body.blocks[bi].stmts.push(Statement {
            kind: StatementKind::Assign {
                place: destination,
                rvalue: Rvalue::Use(Operand::Copy(source)),
            },
            span, inlined: None,
        });
        body.blocks[bi].terminator = Terminator::Goto { target };
    }
}

/// The kinds of definition [`fresh_vec_temporary_sources`] accepts.
#[derive(Clone, Copy)]
enum VecDefinition {
    /// A newly built vector.
    Minted,
    /// A copy of another local.
    Copied(Local),
}

/// Locals holding a vector nothing else can reach. Every definition must build
/// a new vector, or copy another such local that is not read anywhere else.
/// Checking one definition is not enough, because each arm of an `if` has its
/// own.
fn fresh_vec_temporary_sources(body: &Body, reads: &[u32]) -> HashSet<Local> {
    let mut answers_slice = HashSet::new();
    for block in &body.blocks {
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            destination,
            ..
        } = &block.terminator
            && destination.projection.is_empty()
            && matches!(
                name.as_str(),
                "gos_rt_vec_slice_result"
                    | "gos_rt_intarr_slice_result"
                    | "gos_rt_floatarr_slice_result"
                    | "gos_rt_bytearr_slice_result"
            )
        {
            answers_slice.insert(destination.local);
        }
    }
    // `None` if any definition is of another kind.
    let mut definitions: HashMap<Local, Option<Vec<VecDefinition>>> = HashMap::new();
    let mut define = |local: Local, definition: Option<VecDefinition>| {
        let known = definitions.entry(local).or_insert_with(|| Some(Vec::new()));
        match (known.as_mut(), definition) {
            (Some(all), Some(one)) => all.push(one),
            _ => *known = None,
        }
    };
    for param in 1..=body.arity {
        define(Local(param), None);
    }
    for block in &body.blocks {
        for stmt in &block.stmts {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            if !place.projection.is_empty() {
                continue;
            }
            let definition = match rvalue {
                // The initial zero.
                Rvalue::Use(Operand::Const(ConstValue::Int(0))) => continue,
                Rvalue::Use(Operand::Copy(source)) if source.projection.is_empty() => {
                    Some(VecDefinition::Copied(source.local))
                }
                Rvalue::CallIntrinsic {
                    name: "gos_rt_result_payload",
                    args,
                } if matches!(args.as_slice(), [Operand::Copy(source)]
                    if source.projection.is_empty() && answers_slice.contains(&source.local)) =>
                {
                    Some(VecDefinition::Minted)
                }
                _ => None,
            };
            define(place.local, definition);
        }
        if let Terminator::Call {
            callee,
            destination,
            ..
        } = &block.terminator
            && destination.projection.is_empty()
        {
            let unnamed = body
                .locals
                .get(destination.local.0 as usize)
                .is_some_and(|decl| decl.debug_name.is_none());
            let minted = unnamed
                && matches!(callee, Operand::Const(ConstValue::Str(name))
                    if gossamer_abi::mints_owned_vec(name));
            define(destination.local, minted.then_some(VecDefinition::Minted));
        }
    }
    let definitions: HashMap<Local, Vec<VecDefinition>> = definitions
        .into_iter()
        .filter_map(|(local, all)| all.map(|all| (local, all)))
        .collect();
    let mut fresh: HashSet<Local> = definitions.keys().copied().collect();
    loop {
        let stale: Vec<Local> = fresh
            .iter()
            .copied()
            .filter(|local| {
                definitions[local].iter().any(|definition| match definition {
                    VecDefinition::Minted => false,
                    VecDefinition::Copied(source) => {
                        !fresh.contains(source)
                            || reads.get(source.0 as usize).copied().unwrap_or(0) != 1
                    }
                })
            })
            .collect();
        if stale.is_empty() {
            return fresh;
        }
        for local in stale {
            fresh.remove(&local);
        }
    }
}

fn is_vec_accounting_call(name: &str) -> bool {
    matches!(name, "gos_rt_vec_free" | "gos_rt_vec_retain")
}

fn bump_clone_elision_reads(op: &Operand, reads: &mut [u32], clone_source: Option<Local>) {
    let Operand::Copy(place) = op else {
        return;
    };
    if place.projection.is_empty() && Some(place.local) == clone_source {
        return;
    }
    if let Some(read) = reads.get_mut(place.local.0 as usize) {
        *read = read.saturating_add(1);
    }
}

struct VecCloneRewrite {
    block: usize,
    source: Local,
    destination: Place,
    target: BlockId,
    span: Span,
}

fn count_vec_clone_elision_reads(body: &Body) -> Vec<u32> {
    let mut reads = vec![0u32; body.locals.len()];
    for block in &body.blocks {
        count_vec_clone_elision_stmt_reads(block, &mut reads);
        count_vec_clone_elision_terminator_reads(block, &mut reads);
    }
    reads
}

fn count_vec_clone_elision_stmt_reads(block: &BasicBlock, reads: &mut [u32]) {
    for stmt in &block.stmts {
        let StatementKind::Assign { rvalue, .. } = &stmt.kind else {
            continue;
        };
        match rvalue {
            Rvalue::Use(op)
            | Rvalue::UnaryOp { operand: op, .. }
            | Rvalue::Cast { operand: op, .. }
            | Rvalue::Repeat { value: op, .. } => {
                bump_clone_elision_reads(op, reads, None);
            }
            Rvalue::BinaryOp { lhs, rhs, .. } => {
                bump_clone_elision_reads(lhs, reads, None);
                bump_clone_elision_reads(rhs, reads, None);
            }
            Rvalue::Aggregate { operands, .. } => {
                for op in operands {
                    bump_clone_elision_reads(op, reads, None);
                }
            }
            Rvalue::CallIntrinsic { name, args } => {
                if is_vec_accounting_call(name) {
                    continue;
                }
                for op in args {
                    bump_clone_elision_reads(op, reads, None);
                }
            }
            Rvalue::Len(place) | Rvalue::Ref { place, .. } => {
                if place.projection.is_empty()
                    && let Some(read) = reads.get_mut(place.local.0 as usize)
                {
                    *read = read.saturating_add(1);
                }
            }
            Rvalue::StaticLoad(_) => {}
        }
    }
}

fn count_vec_clone_elision_terminator_reads(block: &BasicBlock, reads: &mut [u32]) {
    let Terminator::Call {
        callee,
        args,
        destination,
        ..
    } = &block.terminator
    else {
        return;
    };
    let clone_source = match (callee, args.as_slice()) {
        (Operand::Const(ConstValue::Str(name)), [Operand::Copy(place)])
            if name == "gos_rt_vec_clone" && place.projection.is_empty() =>
        {
            Some(place.local)
        }
        _ => None,
    };
    bump_clone_elision_reads(callee, reads, clone_source);
    for arg in args {
        bump_clone_elision_reads(arg, reads, clone_source);
    }
    if !destination.projection.is_empty()
        && let Some(read) = reads.get_mut(destination.local.0 as usize)
    {
        *read = read.saturating_add(1);
    }
}

/// Blocks that lie on a cycle, i.e. that can reach themselves.
///
/// A clone written once in the source runs once per iteration inside a loop,
/// so the static read count that licenses eliding it does not apply there:
/// the second iteration would hand out the same buffer again.
///
/// Computed as the strongly-connected components of the CFG (Kosaraju, two
/// iterative passes) so the cost stays linear in blocks plus edges. A block is
/// on a cycle when its component holds more than one block, or when it branches
/// to itself.
fn blocks_on_a_cycle(body: &Body) -> Vec<bool> {
    let n = body.blocks.len();
    let index: HashMap<u32, usize> = body
        .blocks
        .iter()
        .enumerate()
        .map(|(i, b)| (b.id.0, i))
        .collect();
    let mut succ: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut pred: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut self_edge = vec![false; n];
    for (i, block) in body.blocks.iter().enumerate() {
        for target in terminator_targets(&block.terminator) {
            let Some(&j) = index.get(&target.0) else {
                continue;
            };
            if i == j {
                self_edge[i] = true;
            }
            succ[i].push(j);
            pred[j].push(i);
        }
    }

    let mut visited = vec![false; n];
    let mut order = Vec::with_capacity(n);
    for root in 0..n {
        if visited[root] {
            continue;
        }
        // (node, next successor to visit); post-order push on exhaustion.
        let mut stack = vec![(root, 0usize)];
        visited[root] = true;
        while let Some((node, cursor)) = stack.pop() {
            match succ[node].get(cursor) {
                Some(&next) => {
                    stack.push((node, cursor + 1));
                    if !visited[next] {
                        visited[next] = true;
                        stack.push((next, 0));
                    }
                }
                None => order.push(node),
            }
        }
    }

    let mut component = vec![usize::MAX; n];
    let mut sizes: Vec<usize> = Vec::new();
    for &root in order.iter().rev() {
        if component[root] != usize::MAX {
            continue;
        }
        let id = sizes.len();
        let mut size = 0;
        let mut stack = vec![root];
        component[root] = id;
        while let Some(node) = stack.pop() {
            size += 1;
            for &back in &pred[node] {
                if component[back] == usize::MAX {
                    component[back] = id;
                    stack.push(back);
                }
            }
        }
        sizes.push(size);
    }

    (0..n)
        .map(|i| self_edge[i] || sizes.get(component[i]).copied().unwrap_or(1) > 1)
        .collect()
}

/// Every block a terminator may transfer control to.
fn terminator_targets(t: &Terminator) -> Vec<crate::ir::BlockId> {
    match t {
        Terminator::Goto { target }
        | Terminator::Assert { target, .. }
        | Terminator::Drop { target, .. } => vec![*target],
        Terminator::SwitchInt { arms, default, .. } => {
            let mut out: Vec<crate::ir::BlockId> = arms.iter().map(|(_, b)| *b).collect();
            out.push(*default);
            out
        }
        Terminator::Call { target, .. } => target.iter().copied().collect(),
        Terminator::Return | Terminator::Unreachable | Terminator::Resume | Terminator::Panic { .. } => Vec::new(),
    }
}

fn collect_fresh_vec_clone_rewrites(
    body: &Body,
    fresh: &HashSet<Local>,
    reads: &[u32],
) -> Vec<VecCloneRewrite> {
    let cyclic = blocks_on_a_cycle(body);
    let mut rewrites = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        if cyclic.get(bi).copied().unwrap_or(false) {
            continue;
        }
        let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            destination,
            target: Some(target),
        } = &block.terminator
        else {
            continue;
        };
        if name != "gos_rt_vec_clone" || !destination.projection.is_empty() {
            continue;
        }
        let [Operand::Copy(source)] = args.as_slice() else {
            continue;
        };
        if !source.projection.is_empty() || !fresh.contains(&source.local) {
            continue;
        }
        if reads.get(source.local.0 as usize).copied().unwrap_or(0) != 0 {
            continue;
        }
        rewrites.push(VecCloneRewrite {
            block: bi,
            source: source.local,
            destination: destination.clone(),
            target: *target,
            span: block.span,
        });
    }
    rewrites
}

fn apply_fresh_vec_clone_rewrites(
    body: &mut Body,
    unit_ty: Ty,
    rewrites: Vec<VecCloneRewrite>,
) {
    for rewrite in rewrites {
        let retain_dest = Local(u32::try_from(body.locals.len()).expect("local overflow"));
        body.locals.push(LocalDecl {
            ty: unit_ty,
            debug_name: None,
            mutable: false,
            region: false,
        });
        body.blocks[rewrite.block].stmts.push(Statement {
            kind: StatementKind::Assign {
                place: Place::local(retain_dest),
                rvalue: Rvalue::CallIntrinsic {
                    name: "gos_rt_vec_retain",
                    args: vec![Operand::Copy(Place::local(rewrite.source))],
                },
            },
            span: rewrite.span, inlined: None,
        });
        body.blocks[rewrite.block].stmts.push(Statement {
            kind: StatementKind::Assign {
                place: rewrite.destination,
                rvalue: Rvalue::Use(Operand::Copy(Place::local(rewrite.source))),
            },
            span: rewrite.span, inlined: None,
        });
        body.blocks[rewrite.block].terminator = Terminator::Goto {
            target: rewrite.target,
        };
    }
}

/// Rewrites a deep clone of an unnameable fresh Vec temporary into a retained
/// pointer alias:
///
/// ```text
/// tmp = gos_rt_vec_from_arr(...)
/// cloned = gos_rt_vec_clone(tmp)
/// ```
///
/// becomes:
///
/// ```text
/// gos_rt_vec_retain(tmp)
/// cloned = tmp
/// ```
///
/// This preserves ownership accounting because the clone destination still owns
/// a share and existing drop sites release both `tmp` and `cloned`. It is only
/// applied when `tmp` is compiler-generated and the clone is its only
/// non-accounting read, so user-observable `v.clone()` remains a deep copy.
pub(crate) fn elide_vec_clone_of_fresh_temporary(body: &mut Body, tcx: &TyCtxt) {
    let reads = count_vec_clone_elision_reads(body);
    let fresh = fresh_vec_temporary_sources(body, &reads);
    if fresh.is_empty() {
        return;
    }

    let unit_ty = tcx
        .unit_interned()
        .unwrap_or_else(|| body.locals.first().expect("body has return local").ty);
    let rewrites = collect_fresh_vec_clone_rewrites(body, &fresh, &reads);
    apply_fresh_vec_clone_rewrites(body, unit_ty, rewrites);
}

/// Blocks reachable from `start`, following every successor edge.
/// The block of the statement or call that writes a value.
fn write_block(write: &SingleWrite<'_>) -> usize {
    match write {
        SingleWrite::Copy { site, .. } | SingleWrite::CopyField { site, .. } => site.0,
        SingleWrite::Built { block, .. } | SingleWrite::Answered { block, .. } => *block,
    }
}

/// Whether control leaving `block` can come back to it without passing
/// through `written_at`.
fn runs_again_before(body: &Body, block: usize, written_at: usize) -> bool {
    let mut seen = vec![false; body.blocks.len()];
    let mut queue = vec![block];
    while let Some(bi) = queue.pop() {
        for succ in block_successors(&body.blocks[bi].terminator) {
            let idx = succ.as_u32() as usize;
            if idx == block {
                return true;
            }
            if idx < seen.len() && !seen[idx] && idx != written_at {
                seen[idx] = true;
                queue.push(idx);
            }
        }
    }
    false
}

fn blocks_reachable_from(body: &Body, start: usize) -> Vec<bool> {
    let mut seen = vec![false; body.blocks.len()];
    let mut queue = vec![start];
    while let Some(bi) = queue.pop() {
        for succ in block_successors(&body.blocks[bi].terminator) {
            let idx = succ.as_u32() as usize;
            if idx < seen.len() && !seen[idx] {
                seen[idx] = true;
                queue.push(idx);
            }
        }
    }
    seen
}

/// Whether any statement or terminator in `block` reads `local` other than
/// through the reference-count helpers that bracket an ownership transfer.
fn block_reads_vec_local(
    block: &BasicBlock,
    block_index: usize,
    local: Local,
    from_stmt: usize,
    skip: &[(usize, usize)],
) -> bool {
    block
        .stmts
        .iter()
        .enumerate()
        .skip(from_stmt)
        .any(|(stmt_index, stmt)| {
            !skip.contains(&(block_index, stmt_index)) && stmt_reads_vec_local(stmt, local)
        })
        || terminator_reads_vec_local(&block.terminator, local)
}

/// Whether `stmt` reads `local` other than through the reference-count
/// helpers that bracket an ownership transfer.
fn stmt_reads_vec_local(stmt: &Statement, local: Local) -> bool {
    let mentions = |op: &Operand| matches!(op, Operand::Copy(p) if p.local == local);
    let StatementKind::Assign { place, rvalue } = &stmt.kind else {
        return false;
    };
    if place.local == local && !place.projection.is_empty() {
        return true;
    }
    match rvalue {
        Rvalue::CallIntrinsic { name, args } => {
            !matches!(
                name,
                &"gos_rt_vec_retain" | &"gos_rt_vec_free" | &"gos_rt_vec_mark_shared"
            ) && args.iter().any(mentions)
        }
        Rvalue::Use(op) | Rvalue::UnaryOp { operand: op, .. } | Rvalue::Cast { operand: op, .. } => {
            mentions(op)
        }
        Rvalue::BinaryOp { lhs, rhs, .. } => mentions(lhs) || mentions(rhs),
        Rvalue::Aggregate { operands, .. } => operands.iter().any(mentions),
        Rvalue::Repeat { value, .. } => mentions(value),
        Rvalue::Ref { place: p, .. } | Rvalue::Len(p) => p.local == local,
        Rvalue::StaticLoad(_) => false,
    }
}

fn terminator_reads_vec_local(terminator: &Terminator, local: Local) -> bool {
    let mentions = |op: &Operand| matches!(op, Operand::Copy(p) if p.local == local);
    match terminator {
        Terminator::Call { args, .. } => args.iter().any(mentions),
        Terminator::SwitchInt { discriminant, .. } => mentions(discriminant),
        _ => false,
    }
}

/// Whether some path from the start of block `start` reads `local` before
/// assigning it a whole new value: the value `local` holds on entry to
/// `start` is still wanted. A loop that rebinds the local at the top of each
/// iteration does not keep the previous iteration's value alive.
fn vec_local_live_into(body: &Body, start: usize, local: Local) -> bool {
    let n = body.blocks.len();
    let mut seen = vec![false; n];
    let mut queue = vec![start];
    if start < n {
        seen[start] = true;
    }
    while let Some(bi) = queue.pop() {
        let Some(block) = body.blocks.get(bi) else {
            continue;
        };
        let mut redefined = false;
        for stmt in &block.stmts {
            if stmt_reads_vec_local(stmt, local) {
                return true;
            }
            if let StatementKind::Assign { place, .. } = &stmt.kind
                && place.local == local
                && place.projection.is_empty()
            {
                redefined = true;
                break;
            }
        }
        if redefined {
            continue;
        }
        if terminator_reads_vec_local(&block.terminator, local) {
            return true;
        }
        if let Terminator::Call { destination, .. } = &block.terminator
            && destination.local == local
            && destination.projection.is_empty()
        {
            continue;
        }
        for succ in block_successors(&block.terminator) {
            let idx = succ.as_u32() as usize;
            if idx < n && !seen[idx] {
                seen[idx] = true;
                queue.push(idx);
            }
        }
    }
    false
}

/// Shares a vector bound out of a container instead of copying it, when neither
/// the binding nor the container it came from is written.
///
/// `let row = rows[i]` gives `row` a value of its own, so a write through either
/// cannot reach the other. When nothing writes through `row`, through `rows`,
/// or through any vector read out of `rows`, and none of them is referenced,
/// stored, captured, returned, or handed to a call that could keep or change
/// it, the copy and the vector it was taken from hold the same elements for as
/// long as the binding lives. The copy is then a retained alias:
///
/// ```text
/// row = gos_rt_vec_clone(elem)      gos_rt_vec_retain(elem)
///                               ->  row = elem
/// ```
///
/// The binding keeps its share, so the releases the drop schedule placed for it
/// stay balanced.
pub(crate) fn share_read_only_vec_bindings(body: &mut Body, tcx: &TyCtxt) {
    if body.locals.is_empty() || body.blocks.is_empty() {
        return;
    }
    let defs = ElementDefs::compute(body);
    let reads = ReadOnlyUses::compute(body);
    let rewrites = collect_read_only_vec_shares(body, tcx, &defs, &reads);
    let unit_ty = tcx
        .unit_interned()
        .unwrap_or_else(|| body.locals.first().expect("body has return local").ty);
    apply_fresh_vec_clone_rewrites(body, unit_ty, rewrites);
}

/// How each local is defined: the element read that answered it, and whether
/// anything other than that read, a clone, a constant zero, or its own
/// accounting also writes it.
struct ElementDefs {
    element_of: Vec<Option<Local>>,
    other_def: Vec<bool>,
}

impl ElementDefs {
    fn compute(body: &Body) -> Self {
        let n = body.locals.len();
        let mut element_of: Vec<Option<Local>> = vec![None; n];
        let mut other_def = vec![false; n];
        for block in &body.blocks {
            for stmt in &block.stmts {
                let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                    continue;
                };
                let settles = match rvalue {
                    Rvalue::CallIntrinsic { name, .. } => is_vec_accounting_call(name),
                    Rvalue::Use(Operand::Const(_)) => place.projection.is_empty(),
                    _ => false,
                };
                if !settles && let Some(flag) = other_def.get_mut(place.local.0 as usize) {
                    *flag = true;
                }
            }
            let Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                args,
                destination,
                ..
            } = &block.terminator
            else {
                continue;
            };
            let i = destination.local.0 as usize;
            if i >= n {
                continue;
            }
            match (name.as_str(), args.first()) {
                ("gos_rt_vec_get_i64" | "gos_rt_vec_get_i64_unchecked", Some(Operand::Copy(base)))
                    if base.projection.is_empty() && destination.projection.is_empty() =>
                {
                    if element_of[i].is_some_and(|b| b != base.local) {
                        other_def[i] = true;
                    }
                    element_of[i] = Some(base.local);
                }
                ("gos_rt_vec_clone", _) if destination.projection.is_empty() => {}
                _ => other_def[i] = true,
            }
        }
        Self {
            element_of,
            other_def,
        }
    }

    /// The container `local` was read out of, followed back through element
    /// reads to the first local that is not one.
    fn root_of(&self, mut local: Local) -> Local {
        for _ in 0..self.element_of.len() {
            let i = local.0 as usize;
            match self.element_of[i] {
                Some(base) if !self.other_def[i] => local = base,
                _ => break,
            }
        }
        local
    }
}

/// Which locals are only ever read - the receiver of a helper that reads it, a
/// clone's source, or their own accounting - and how many clones define each.
struct ReadOnlyUses {
    only_read: Vec<bool>,
    clone_defs: Vec<u32>,
}

impl ReadOnlyUses {
    fn compute(body: &Body) -> Self {
        let n = body.locals.len();
        let mut uses = Self {
            only_read: vec![true; n],
            clone_defs: vec![0; n],
        };
        for block in &body.blocks {
            for stmt in &block.stmts {
                if let StatementKind::Assign { place, rvalue } = &stmt.kind {
                    if !place.projection.is_empty() {
                        uses.disqualify_local(place.local);
                    }
                    uses.judge_rvalue(rvalue);
                }
            }
            uses.judge_terminator(&block.terminator);
        }
        uses
    }

    fn disqualify_local(&mut self, local: Local) {
        if let Some(flag) = self.only_read.get_mut(local.0 as usize) {
            *flag = false;
        }
    }

    fn disqualify(&mut self, op: &Operand) {
        if let Operand::Copy(place) = op {
            self.disqualify_local(place.local);
        }
    }

    fn judge_call_args(&mut self, name: &str, args: &[Operand]) {
        for (index, arg) in args.iter().enumerate() {
            let read = matches!(arg, Operand::Copy(place) if place.projection.is_empty())
                && (helper_reads_only(name, index) || (name == "gos_rt_vec_clone" && index == 0));
            if !read {
                self.disqualify(arg);
            }
        }
    }

    fn judge_rvalue(&mut self, rvalue: &Rvalue) {
        match rvalue {
            Rvalue::CallIntrinsic { name, args } if is_vec_accounting_call(name) => {
                for arg in args.iter().skip(1) {
                    self.disqualify(arg);
                }
            }
            Rvalue::CallIntrinsic { name, args } => self.judge_call_args(name, args),
            Rvalue::Use(op)
            | Rvalue::UnaryOp { operand: op, .. }
            | Rvalue::Cast { operand: op, .. }
            | Rvalue::Repeat { value: op, .. } => self.disqualify(op),
            Rvalue::BinaryOp { lhs, rhs, .. } => {
                self.disqualify(lhs);
                self.disqualify(rhs);
            }
            Rvalue::Aggregate { operands, .. } => {
                for op in operands {
                    self.disqualify(op);
                }
            }
            Rvalue::Len(place) | Rvalue::Ref { place, .. } => self.disqualify_local(place.local),
            Rvalue::StaticLoad(_) => {}
        }
    }

    fn judge_terminator(&mut self, terminator: &Terminator) {
        match terminator {
            Terminator::Call {
                callee,
                args,
                destination,
                ..
            } => {
                self.disqualify(callee);
                let name = match callee {
                    Operand::Const(ConstValue::Str(name)) => name.as_str(),
                    _ => "",
                };
                if name == "gos_rt_vec_clone"
                    && destination.projection.is_empty()
                    && let Some(count) = self.clone_defs.get_mut(destination.local.0 as usize)
                {
                    *count += 1;
                }
                self.judge_call_args(name, args);
                if !destination.projection.is_empty() {
                    self.disqualify_local(destination.local);
                }
            }
            Terminator::SwitchInt { discriminant, .. } => self.disqualify(discriminant),
            Terminator::Assert { cond, msg, .. } => {
                self.disqualify(cond);
                for op in msg.operands() {
                    self.disqualify(op);
                }
            }
            _ => {}
        }
    }
}

/// The clones [`share_read_only_vec_bindings`] turns into retained aliases.
fn collect_read_only_vec_shares(
    body: &Body,
    tcx: &TyCtxt,
    defs: &ElementDefs,
    reads: &ReadOnlyUses,
) -> Vec<VecCloneRewrite> {
    let n_locals = body.locals.len();
    let arity = body.arity as usize;
    let share = crate::ownership::ShareFacts::compute(body);
    let is_vec = |l: Local| {
        body.locals
            .get(l.0 as usize)
            .is_some_and(|decl| matches!(tcx.kind_of(decl.ty), gossamer_types::TyKind::Vec(_)))
    };
    let local_ok = |l: Local| {
        let i = l.0 as usize;
        i < n_locals && !body.locals[i].region && !share.is_goroutine_shared(l)
    };
    // A container is written through when any vector or table read out of
    // it is; a scalar element is a value of its own.
    // Judged by the vector's element type: a table read out of one is a
    // handle word whatever its local's type says.
    let holds_storage = |i: usize| {
        let Some(base) = defs.element_of[i] else {
            return false;
        };
        let (gossamer_types::TyKind::Vec(elem) | gossamer_types::TyKind::Slice(elem)) =
            tcx.kind_of(body.locals[base.0 as usize].ty)
        else {
            return true;
        };
        !matches!(
            tcx.kind_of(*elem),
            gossamer_types::TyKind::Int(_)
                | gossamer_types::TyKind::Float(_)
                | gossamer_types::TyKind::Bool
                | gossamer_types::TyKind::Char
                | gossamer_types::TyKind::Unit
        )
    };
    let mut family_written = vec![false; n_locals];
    for (i, element) in defs.element_of.iter().enumerate() {
        if element.is_some() && !reads.only_read[i] && holds_storage(i) {
            let root = defs.root_of(Local(u32::try_from(i).unwrap_or(0)));
            family_written[root.0 as usize] = true;
        }
    }
    let mut rewrites = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            destination,
            target: Some(target),
        } = &block.terminator
        else {
            continue;
        };
        let [Operand::Copy(source)] = args.as_slice() else {
            continue;
        };
        if name != "gos_rt_vec_clone" || !destination.projection.is_empty() || !source.projection.is_empty() {
            continue;
        }
        let (dst, src) = (destination.local, source.local);
        let root = defs.root_of(src);
        let (di, ri) = (dst.0 as usize, root.0 as usize);
        let binding_reads_only = di > arity
            && dst != src
            && is_vec(dst)
            && is_vec(src)
            && local_ok(dst)
            && !defs.other_def[di]
            && reads.clone_defs[di] > 0
            && reads.only_read[di]
            // A write through an element read out of the binding (a table
            // or vector it holds) changes the binding's own storage.
            && !family_written[di];
        let container_untouched = defs.element_of[src.0 as usize].is_some()
            && local_ok(src)
            && local_ok(root)
            && reads.only_read[ri]
            && !family_written[ri]
            && (ri <= arity || !defs.other_def[ri]);
        if binding_reads_only && container_untouched {
            rewrites.push(VecCloneRewrite {
                block: bi,
                source: src,
                destination: destination.clone(),
                target: *target,
                span: block.span,
            });
        }
    }
    rewrites
}

/// Moves a vector into the binding that copies it when the vector copied from
/// is its own storage and is never read again.
///
/// `let mut b = a` gives `b` a value of its own, which the lowering spells as a
/// deep copy. When `a` was built in this body, never lent to anything that
/// could keep it, and has no reader after the copy, no program can tell the
/// copy from `a` itself, and the copy is work over every element whose result
/// is indistinguishable from the storage it walked. The copy becomes a handoff:
///
/// ```text
/// b = gos_rt_vec_clone(a)      b = a
///                          ->  a = 0
/// ```
///
/// `b` owns the share `a` held, and every release of `a` that follows reads a
/// null handle.
pub(crate) fn move_vec_clone_of_dead_local(
    body: &mut Body,
    tcx: &TyCtxt,
    user_fns: &HashSet<String>,
) {
    let n_blocks = body.blocks.len();
    if n_blocks == 0 {
        return;
    }
    let share = crate::ownership::ShareFacts::compute(body);
    let walked = crate::ownership::WalkedVecs::of(body);
    let mut rewrites: Vec<(usize, Local, Local, BlockId)> = Vec::new();
    for bi in 0..n_blocks {
        let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            destination,
            target: Some(target),
        } = &body.blocks[bi].terminator
        else {
            continue;
        };
        if name != "gos_rt_vec_clone" || !destination.projection.is_empty() {
            continue;
        }
        let [Operand::Copy(src)] = args.as_slice() else {
            continue;
        };
        if !src.projection.is_empty() {
            continue;
        }
        let (src, dst) = (src.local, destination.local);
        let si = src.0 as usize;
        if src == dst
            || si <= body.arity as usize
            || si >= body.locals.len()
            || body.locals[si].region
            || !matches!(tcx.kind_of(body.locals[si].ty), TyKind::Vec(_))
            || share.is_goroutine_shared(src)
            || walked.contains(src)
            || !vec_local_owns_its_storage(body, src, bi, user_fns)
        {
            continue;
        }
        if vec_local_live_into(body, target.as_u32() as usize, src) {
            continue;
        }
        // An element address answered from the vector and used after the
        // copy reads and writes the storage the copy would hand over.
        if element_addresses_of(body, tcx, src)
            .any(|address| vec_local_live_into(body, target.as_u32() as usize, address))
        {
            continue;
        }
        rewrites.push((bi, src, dst, *target));
    }
    for (bi, src, dst, target) in rewrites {
        let span = body.blocks[bi].span;
        body.blocks[bi].terminator = Terminator::Goto { target };
        body.blocks[bi].stmts.push(Statement {
            kind: StatementKind::Assign {
                place: Place::local(dst),
                rvalue: Rvalue::Use(Operand::Copy(Place::local(src))),
            },
            span,
            inlined: None,
        });
        body.blocks[bi].stmts.push(Statement {
            kind: StatementKind::Assign {
                place: Place::local(src),
                rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
            },
            span,
            inlined: None,
        });
    }
}

/// The reference locals a call answers when handed `vec`: addresses that may
/// lie inside its storage.
fn element_addresses_of<'b>(
    body: &'b Body,
    tcx: &'b TyCtxt,
    vec: Local,
) -> impl Iterator<Item = Local> + 'b {
    body.blocks.iter().filter_map(move |block| {
        let Terminator::Call {
            args, destination, ..
        } = &block.terminator
        else {
            return None;
        };
        let answers_reference = destination.projection.is_empty()
            && body
                .locals
                .get(destination.local.0 as usize)
                .is_some_and(|decl| matches!(tcx.kind_of(decl.ty), TyKind::Ref { .. }));
        (answers_reference
            && args
                .iter()
                .any(|arg| matches!(arg, Operand::Copy(p) if p.local == vec)))
        .then_some(destination.local)
    })
}

/// Whether `local` holds a vector no other name can reach: every value it is
/// given is freshly built or answered by a user function, and every other
/// mention reads or changes its elements in place without keeping the handle.
/// The clone at `clone_block` is the one copy allowed.
fn vec_local_owns_its_storage(
    body: &Body,
    local: Local,
    clone_block: usize,
    user_fns: &HashSet<String>,
) -> bool {
    let names = |op: &Operand| matches!(op, Operand::Copy(p) if p.local == local);
    for (bi, block) in body.blocks.iter().enumerate() {
        for stmt in &block.stmts {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            if place.local == local {
                if !place.projection.is_empty()
                    || !matches!(rvalue, Rvalue::Use(Operand::Const(ConstValue::Int(0))))
                {
                    return false;
                }
                continue;
            }
            let reads = match rvalue {
                Rvalue::CallIntrinsic { name, args } => {
                    if *name == "gos_rt_vec_free" {
                        false
                    } else {
                        args.iter().enumerate().any(|(i, a)| {
                            names(a) && !(i == 0 && vec_call_keeps_no_handle(name))
                        })
                    }
                }
                Rvalue::Use(op) | Rvalue::UnaryOp { operand: op, .. } | Rvalue::Cast { operand: op, .. } => {
                    names(op)
                }
                Rvalue::BinaryOp { lhs, rhs, .. } => names(lhs) || names(rhs),
                Rvalue::Aggregate { operands, .. } => operands.iter().any(names),
                Rvalue::Repeat { value, .. } => names(value),
                Rvalue::Ref { place: p, .. } | Rvalue::Len(p) => p.local == local,
                Rvalue::StaticLoad(_) => false,
            };
            if reads {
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
                    let fresh = match callee {
                        Operand::Const(ConstValue::Str(name)) => {
                            crate::uniqueness::runtime_answers_fresh(name)
                                || user_fns.contains(name)
                        }
                        Operand::FnRef { .. } => true,
                        _ => false,
                    };
                    if !destination.projection.is_empty() || !fresh {
                        return false;
                    }
                }
                if bi == clone_block {
                    continue;
                }
                let name = match callee {
                    Operand::Const(ConstValue::Str(name)) => name.as_str(),
                    _ => "",
                };
                if args
                    .iter()
                    .enumerate()
                    .any(|(i, a)| names(a) && !(i == 0 && vec_call_keeps_no_handle(name)))
                {
                    return false;
                }
            }
            Terminator::SwitchInt { discriminant, .. } if names(discriminant) => return false,
            _ => {}
        }
    }
    true
}

/// The runtime vector calls that read or change the elements of their receiver
/// in place and keep no handle to it.
fn vec_call_keeps_no_handle(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_vec_len"
            | "gos_rt_len"
            | "gos_rt_vec_capacity"
            | "gos_rt_vec_is_empty"
            | "gos_rt_vec_push"
            | "gos_rt_vec_push_i64"
            | "gos_rt_vec_pop"
            | "gos_rt_vec_reserve"
            | "gos_rt_vec_get_i64"
            | "gos_rt_vec_get_i64_unchecked"
            | "gos_rt_vec_set_i64"
            | "gos_rt_vec_set_i64_unchecked"
            | "gos_rt_vec_get_ptr"
            | "gos_rt_vec_swap_safe"
            | "gos_rt_vec_swap_unchecked"
            // Record the element layout the vector's own frees walk.
            | "gos_rt_vec_set_slot_children"
            | "gos_rt_vec_set_elem_meta"
    )
}

/// Whether `stmts` open by re-publishing the copy `cloned` of `field`:
/// release the old field, store the copy, take a share of it.
fn republishes_copy(stmts: &[Statement], field: &Place, cloned: Local) -> bool {
    stmts.len() >= 3
        && matches!(&stmts[0].kind, StatementKind::Assign { rvalue: Rvalue::CallIntrinsic { name, args }, .. }
            if *name == "gos_rt_vec_free"
                && matches!(args.as_slice(), [Operand::Copy(p)] if *p == *field))
        && matches!(&stmts[1].kind, StatementKind::Assign { place, rvalue: Rvalue::Use(Operand::Copy(src)) }
            if *place == *field && src.projection.is_empty() && src.local == cloned)
        && matches!(&stmts[2].kind, StatementKind::Assign { rvalue: Rvalue::CallIntrinsic { name, args }, .. }
            if *name == "gos_rt_vec_retain"
                && matches!(args.as_slice(), [Operand::Copy(p)] if *p == *field))
}

/// Drops the deep copy a struct binding takes of a vector field when the
/// vector the field was built from is never named again.
///
/// A binding gives its aggregate storage of its own so a later push through a
/// field cannot reach the value the field was built from. When that value has
/// no reader left, the two cannot be told apart, and the copy - which walks
/// every nested vector - is work whose result nothing can observe.
pub(crate) fn elide_vec_clone_of_dead_aggregate_source(body: &mut Body, user_fns: &HashSet<String>) {
    let n_blocks = body.blocks.len();
    if n_blocks == 0 {
        return;
    }
    // (clone block, target block, clone destination, cloned field) to rewrite.
    let mut rewrites: Vec<(usize, usize, Local, Place)> = Vec::new();

    for bi in 0..n_blocks {
        let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            destination,
            target: Some(target),
        } = &body.blocks[bi].terminator
        else {
            continue;
        };
        // `vec_clone_field` is the same copy for a field that may hold no
        // vector yet.
        if !matches!(name.as_str(), "gos_rt_vec_clone" | "gos_rt_vec_clone_field")
            || !destination.projection.is_empty()
        {
            continue;
        }
        let [Operand::Copy(field)] = args.as_slice() else {
            continue;
        };
        // A field of a field is the same shape one level deeper: a struct
        // holding a struct that holds the vector, which is how a benchmark
        // harness keeps the world it built.
        let path: Option<Vec<u32>> = field
            .projection
            .iter()
            .map(|step| match step {
                Projection::Field(index) => Some(*index),
                _ => None,
            })
            .collect();
        let Some(path) = path.filter(|path| !path.is_empty()) else {
            continue;
        };
        let (base, cloned, ti) = (field.local, destination.local, target.as_u32() as usize);
        if ti >= n_blocks {
            continue;
        }
        if !republishes_copy(&body.blocks[ti].stmts, field, cloned) {
            continue;
        }

        match aggregate_field_origin(body, base, &path, user_fns) {
            // A value a function answered is the caller's own; the callee's
            // own binding rules gave it storage nothing else names.
            Some(AggregateOrigin::CallResult) => {}
            Some(AggregateOrigin::Field {
                block: origin_block,
                index: origin_stmt,
                source,
            }) => {
                // A vector nothing names after the aggregate cannot be told
                // apart from the field that now holds it.
                if !local_dead_after(body, source, origin_block, origin_stmt) {
                    continue;
                }
            }
            None => continue,
        }
        rewrites.push((bi, ti, cloned, field.clone()));
    }

    for (bi, ti, cloned, field) in rewrites {
        let span = body.blocks[bi].span;
        let Terminator::Call { target, .. } = body.blocks[bi].terminator.clone() else {
            continue;
        };
        let Some(target) = target else { continue };
        // The clone destination keeps a defined value so its own sweep release
        // reads a null handle rather than an uninitialised slot.
        body.blocks[bi].stmts.push(Statement {
            kind: StatementKind::Assign {
                place: Place::local(cloned),
                rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
            },
            span, inlined: None,
        });
        body.blocks[bi].terminator = Terminator::Goto { target };
        body.blocks[ti].stmts.drain(0..3);
        // The copy also handed the field's element storage back in index
        // order, which a walk of it reads as locality. Rebuilding the
        // elements where they stand keeps that without a second copy of the
        // whole structure. A sink local so the statement is an assignment
        // like every other intrinsic call.
        let sink = Local(u32::try_from(body.locals.len()).expect("local overflow"));
        body.locals.push(crate::ir::LocalDecl {
            ty: body.locals[cloned.0 as usize].ty,
            debug_name: None,
            mutable: false,
            region: false,
        });
        body.blocks[ti].stmts.insert(
            0,
            Statement {
                kind: StatementKind::Assign {
                    place: Place::local(sink),
                    rvalue: Rvalue::CallIntrinsic {
                        name: "gos_rt_vec_compact_elems",
                        args: vec![Operand::Copy(field)],
                    },
                },
                span, inlined: None,
            },
        );
    }
}

/// Where the aggregate a binding local holds came from.
enum AggregateOrigin {
    /// A function answered it, so its storage is this frame's own.
    CallResult,
    /// It was built here from a vector named by `source`.
    Field {
        block: usize,
        index: usize,
        source: Local,
    },
}

/// Whether nothing reads `local` on any path from just past the statement at
/// `stmt` in `block`, ignoring the reference-count helpers that bracket an
/// ownership transfer.
fn local_dead_after(body: &Body, local: Local, block: usize, stmt: usize) -> bool {
    local_dead_after_except(body, local, block, stmt, &[])
}

/// [`local_dead_after`], ignoring the statements at `skip` - the copies that
/// carry one value along a chain of bindings, which name it without being
/// another reader of it.
fn local_dead_after_except(
    body: &Body,
    local: Local,
    block: usize,
    stmt: usize,
    skip: &[(usize, usize)],
) -> bool {
    if crate::ownership::WalkedVecs::of(body).contains(local)
        || block_reads_vec_local(&body.blocks[block], block, local, stmt + 1, skip)
    {
        return false;
    }
    let reachable = blocks_reachable_from(body, block);
    !body.blocks.iter().enumerate().any(|(idx, b)| {
        idx != block && reachable[idx] && block_reads_vec_local(b, idx, local, 0, skip)
    })
}

/// Whether everything that names `local` after the statement at `site` only
/// counts it: a retain, a release, or the null a move leaves. Such a local
/// gives its values no reader after the copy at `site`.
fn only_counted_after(body: &Body, local: Local, site: (usize, usize)) -> bool {
    only_counted_after_except(body, local, site, &[])
}

/// [`only_counted_after`], ignoring the statements at `skip` - the copies
/// that hand one value along a chain of bindings.
fn only_counted_after_except(
    body: &Body,
    local: Local,
    site: (usize, usize),
    skip: &[(usize, usize)],
) -> bool {
    if crate::ownership::WalkedVecs::of(body).contains(local) {
        return false;
    }
    let counts_only = |stmt: &Statement| -> bool {
        let StatementKind::Assign { place, rvalue } = &stmt.kind else {
            return !statement_mentions(stmt, local);
        };
        match rvalue {
            Rvalue::CallIntrinsic { name, args }
                if crate::opt::is_rc_retain_name(name) || crate::opt::is_rc_release_name(name) =>
            {
                place.local != local
            }
            Rvalue::Use(Operand::Const(ConstValue::Int(0))) if place.local == local => true,
            _ => !statement_mentions(stmt, local),
        }
    };
    let (block, stmt) = site;
    let fine = |bi: usize, si: usize, s: &Statement| skip.contains(&(bi, si)) || counts_only(s);
    if !body.blocks[block]
        .stmts
        .iter()
        .enumerate()
        .skip(stmt + 1)
        .all(|(si, s)| fine(block, si, s))
        || crate::opt::term_mentions_local(&body.blocks[block].terminator, local)
    {
        return false;
    }
    let reachable = blocks_reachable_from(body, block);
    body.blocks.iter().enumerate().all(|(idx, b)| {
        idx == block
            || !reachable[idx]
            || (b.stmts.iter().enumerate().all(|(si, s)| fine(idx, si, s))
                && !crate::opt::term_mentions_local(&b.terminator, local))
    })
}

fn statement_mentions(stmt: &Statement, local: Local) -> bool {
    crate::opt::stmt_mentions_local(stmt, local)
}

/// The one value a local is ever given.
enum SingleWrite<'a> {
    /// Copied whole out of another local, at this statement.
    Copy {
        /// Where the copy is written, so the chain walk can tell its own
        /// hand-off from another reader of the same value.
        site: (usize, usize),
        /// The local the value was copied from.
        source: Local,
    },
    /// Copied out of a field of another local, at this statement.
    CopyField {
        site: (usize, usize),
        /// The field the value was copied from.
        source: &'a Place,
    },
    /// Built here: the statement's position and the operands it was built from.
    Built {
        block: usize,
        index: usize,
        operands: &'a [Operand],
    },
    /// Answered by a user function, so its storage is this frame's own.
    Answered {
        /// The block whose terminator made the call, so the walk can ask what
        /// still reads the bindings the answer passed through.
        block: usize,
    },
}

/// The single value `local` is given across the whole body, or `None` when it
/// is written more than once, written through a projection this walk cannot
/// follow, or answered by something other than a user function.
fn single_write_of<'a>(body: &'a Body, local: Local, user_fns: &HashSet<String>) -> Option<SingleWrite<'a>> {
    let mut found: Option<SingleWrite<'a>> = None;
    let mut writes = 0u32;
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            // A store into a field replaces what the field names; it cannot
            // make the dead source observable again.
            if place.local != local || !place.projection.is_empty() {
                continue;
            }
            // The pre-init sentinel every aggregate slot starts at is not a
            // value the local ever holds.
            if matches!(rvalue, Rvalue::Use(Operand::Const(ConstValue::Int(0)))) {
                continue;
            }
            writes += 1;
            found = match rvalue {
                Rvalue::Use(Operand::Copy(src)) if src.projection.is_empty() => {
                    Some(SingleWrite::Copy {
                        site: (bi, si),
                        source: src.local,
                    })
                }
                Rvalue::Use(Operand::Copy(src))
                    if src
                        .projection
                        .iter()
                        .all(|step| matches!(step, Projection::Field(_))) =>
                {
                    Some(SingleWrite::CopyField {
                        site: (bi, si),
                        source: src,
                    })
                }
                Rvalue::Aggregate { operands, .. } => Some(SingleWrite::Built {
                    block: bi,
                    index: si,
                    operands,
                }),
                _ => None,
            };
        }
        if let Terminator::Call {
            callee,
            destination,
            ..
        } = &block.terminator
            && destination.local == local
            && destination.projection.is_empty()
        {
            let user = match callee {
                Operand::FnRef { .. } => true,
                Operand::Const(ConstValue::Str(name)) => user_fns.contains(name),
                _ => false,
            };
            if !user {
                return None;
            }
            writes += 1;
            found = Some(SingleWrite::Answered { block: bi });
        }
    }
    if writes == 1 { found } else { None }
}

/// Whether `local` holds a value read out of a field, element, or referent
/// of another place, through any chain of whole-value copies. That place
/// still names the vector after the read, whatever becomes of `local`.
fn read_out_of_a_place(body: &Body, local: Local) -> bool {
    let mut seen = vec![false; body.locals.len()];
    let mut pending = vec![local];
    while let Some(current) = pending.pop() {
        let Some(slot) = seen.get_mut(current.0 as usize) else {
            continue;
        };
        if std::mem::replace(slot, true) {
            continue;
        }
        for stmt in body.blocks.iter().flat_map(|block| &block.stmts) {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(src)),
            } = &stmt.kind
                && place.local == current
                && place.projection.is_empty()
            {
                if !src.projection.is_empty() {
                    return true;
                }
                pending.push(src.local);
            }
        }
    }
    false
}

/// The origin of the aggregate whose field path a binding local names.
///
/// The path steps through nested aggregates, and each step follows the chain
/// of whole-value copies back to where the value was built. An intermediate
/// aggregate has to be dead itself: a name still reading it would tell the
/// copy from the original.
fn aggregate_field_origin(
    body: &Body,
    base: Local,
    path: &[u32],
    user_fns: &HashSet<String>,
) -> Option<AggregateOrigin> {
    let index = *path.first()?;
    let mut local = base;
    // The bindings the value passes through on its way to `base`, and the
    // copies that hand it along. A binding read anywhere else is another name
    // for the same storage, and the copy is what keeps the two apart.
    let mut chain: Vec<Local> = Vec::new();
    let mut hand_offs: Vec<(usize, usize)> = Vec::new();
    for _ in 0..=body.locals.len() {
        match single_write_of(body, local, user_fns)? {
            SingleWrite::Copy { site, source } => {
                // A copy that runs again before its source is written anew,
                // such as one per turn of a loop, reads the value more than
                // once, so it hands nothing over.
                let written_at = write_block(&single_write_of(body, source, user_fns)?);
                if runs_again_before(body, site.0, written_at) {
                    return None;
                }
                hand_offs.push(site);
                chain.push(source);
                local = source;
            }
            // A value a function answered is the caller's own, at every depth
            // of it: the callee's own binding rules gave the whole answer
            // storage nothing outside it names - as long as no binding the
            // answer passed through is still read, which would be a second
            // name for the storage the copy is keeping apart.
            SingleWrite::Answered { block } => {
                let stmts = body.blocks[block].stmts.len();
                if chain.iter().any(|l| {
                    !local_dead_after_except(body, *l, block, stmts, &hand_offs)
                }) {
                    return None;
                }
                return Some(AggregateOrigin::CallResult);
            }
            // Copied out of a field that is set to null right after: the
            // copy moved the vector, so only this binding names it, and a
            // field of a value a function answered named nothing else before.
            SingleWrite::CopyField { site, source } => {
                let mut moved_out = source.projection.clone();
                moved_out.extend(path.iter().map(|i| Projection::Field(*i)));
                let nulled = body.blocks[site.0].stmts[site.1 + 1..].iter().any(|stmt| {
                    matches!(&stmt.kind, StatementKind::Assign {
                        place,
                        rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                    } if place.local == source.local && place.projection == moved_out)
                });
                if !(nulled || only_counted_after(body, source.local, site))
                    || chain
                        .iter()
                        .any(|l| !only_counted_after_except(body, *l, site, &hand_offs))
                {
                    return None;
                }
                // The field's own local may hold the answer through copies,
                // each of whose sources is done with the value.
                let mut root = source.local;
                for _ in 0..=body.locals.len() {
                    match single_write_of(body, root, user_fns)? {
                        SingleWrite::Answered { .. } => return Some(AggregateOrigin::CallResult),
                        SingleWrite::Copy { site, source } if only_counted_after(body, source, site) => {
                            root = source;
                        }
                        _ => return None,
                    }
                }
                return None;
            }
            SingleWrite::Built {
                block,
                index: stmt,
                operands,
            } => {
                let Some(Operand::Copy(src)) = operands.get(index as usize) else {
                    return None;
                };
                if !src.projection.is_empty() || read_out_of_a_place(body, src.local) {
                    return None;
                }
                if chain
                    .iter()
                    .any(|l| !local_dead_after_except(body, *l, block, stmt, &hand_offs))
                {
                    return None;
                }
                if path.len() == 1 {
                    return Some(AggregateOrigin::Field {
                        block,
                        index: stmt,
                        source: src.local,
                    });
                }
                if !local_dead_after(body, src.local, block, stmt) {
                    return None;
                }
                return aggregate_field_origin(body, src.local, &path[1..], user_fns);
            }
        }
    }
    None
}

/// Rebuilds, in index order, the nested vectors of a value a function stores
/// into a field of something that outlives its frame (`self.graph = graph`).
///
/// A `Vec<Vec<T>>` filled push by push has each element's storage wherever
/// the allocator had room when that element last grew, so a later walk of it
/// pays a cache miss per element header and another per element buffer. The
/// store is where such a structure is handed to the code that reads it, and
/// the rebuild there gives each element one block in the order a reader
/// visits them. The runtime leaves elements already laid out that way alone.
/// A store on a loop is left out: rebuilding there would repeat the copy on
/// every pass.
pub(crate) fn compact_nested_vecs_on_outliving_store(body: &mut Body, tcx: &TyCtxt) {
    let on_cycle = blocks_on_a_cycle(body);
    let mut inserts: Vec<(usize, Vec<(Place, Ty)>)> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        if on_cycle.get(bi).copied().unwrap_or(true) {
            continue;
        }
        let mut places = Vec::new();
        for stmt in &block.stmts {
            let StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(src)),
            } = &stmt.kind
            else {
                continue;
            };
            // A field of a parameter's referent outlives this frame.
            if place.projection.is_empty()
                || !src.projection.is_empty()
                || place.local.0 == 0
                || place.local.0 > body.arity
            {
                continue;
            }
            let Some(decl) = body.locals.get(src.local.0 as usize) else {
                continue;
            };
            for (path, ty) in nested_vec_paths(tcx, decl.ty, 0) {
                let mut target = place.clone();
                target
                    .projection
                    .extend(path.into_iter().map(Projection::Field));
                places.push((target, ty));
            }
        }
        if !places.is_empty() {
            inserts.push((bi, places));
        }
    }
    for (bi, places) in inserts {
        let span = body.blocks[bi].span;
        for (place, ty) in places {
            // A sink local so the statement is an assignment like every other
            // intrinsic call.
            let sink = Local(u32::try_from(body.locals.len()).expect("local overflow"));
            body.locals.push(crate::ir::LocalDecl {
                ty,
                debug_name: None,
                mutable: false,
                region: false,
            });
            body.blocks[bi].stmts.push(Statement {
                kind: StatementKind::Assign {
                    place: Place::local(sink),
                    rvalue: Rvalue::CallIntrinsic {
                        name: "gos_rt_vec_compact_elems",
                        args: vec![Operand::Copy(place)],
                    },
                },
                span,
                inlined: None,
            });
        }
    }
}

/// The field paths inside a value of type `ty` that hold a vector of
/// vectors, the whole value included, each with the vector's type.
fn nested_vec_paths(tcx: &TyCtxt, ty: Ty, depth: u32) -> Vec<(Vec<u32>, Ty)> {
    if depth > 3 {
        return Vec::new();
    }
    match tcx.kind_of(ty) {
        TyKind::Vec(inner) if matches!(tcx.kind_of(*inner), TyKind::Vec(_)) => {
            vec![(Vec::new(), ty)]
        }
        TyKind::Adt { def, .. } => tcx
            .struct_field_tys(*def)
            .map(<[Ty]>::to_vec)
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .flat_map(|(index, field)| {
                nested_vec_paths(tcx, field, depth + 1)
                    .into_iter()
                    .map(move |(mut path, ty)| {
                        path.insert(0, u32::try_from(index).unwrap_or(u32::MAX));
                        (path, ty)
                    })
            })
            .collect(),
        _ => Vec::new(),
    }
}
