// ---------------------------------------------------------------------------
// RC retain/release last-use elision (item 3).
// ---------------------------------------------------------------------------

/// The release helper that balances a given retain helper. `None` for any
/// name that is not a plain strong retain - weak / field / aggregate
/// retains are never paired here (a wrong pairing would unbalance a
/// reference count and free reachable memory).
fn rc_paired_release(retain: &str) -> Option<&'static str> {
    match retain {
        "gos_rt_rc_retain" => Some("gos_rt_rc_release"),
        "gos_rt_vec_retain" => Some("gos_rt_vec_free"),
        _ => None,
    }
}

/// The single bare-local argument of an RC accounting call, or `None`
/// when the call takes anything other than exactly one projection-free
/// `Copy(local)` (a field/weak/aggregate op, or a constant).
fn rc_bare_local_arg(args: &[Operand]) -> Option<Local> {
    if let [Operand::Copy(p)] = args
        && p.projection.is_empty()
    {
        return Some(p.local);
    }
    None
}

/// `true` when an accounting call's one argument names `holder` itself or a
/// field beneath it.
///
/// A container-valued field carries its own share, so the ops that account
/// for a struct copy read `Copy(holder.[.k])` rather than the holder word.
fn rc_arg_names_holder(args: &[Operand], holder: Local) -> bool {
    matches!(args, [Operand::Copy(p)]
        if p.local == holder
            && p.projection.iter().all(|x| matches!(x, Projection::Field(_))))
}

/// `true` when `place` reads or writes through `local` (root or an
/// `Index` projection local).
pub(crate) fn place_mentions_local(place: &Place, local: Local) -> bool {
    place.local == local
        || place
            .projection
            .iter()
            .any(|p| matches!(p, Projection::Index(l) if *l == local))
}

fn operand_mentions_local(op: &Operand, local: Local) -> bool {
    matches!(op, Operand::Copy(p) if place_mentions_local(p, local))
}

pub(crate) fn rvalue_mentions_local(rv: &Rvalue, local: Local) -> bool {
    match rv {
        Rvalue::Use(op)
        | Rvalue::UnaryOp { operand: op, .. }
        | Rvalue::Cast { operand: op, .. } => operand_mentions_local(op, local),
        Rvalue::BinaryOp { lhs, rhs, .. } => {
            operand_mentions_local(lhs, local) || operand_mentions_local(rhs, local)
        }
        Rvalue::Aggregate { operands, .. } => {
            operands.iter().any(|o| operand_mentions_local(o, local))
        }
        Rvalue::Repeat { value, .. } => operand_mentions_local(value, local),
        Rvalue::Len(p) | Rvalue::Ref { place: p, .. } => place_mentions_local(p, local),
        Rvalue::CallIntrinsic { args, .. } => args.iter().any(|o| operand_mentions_local(o, local)),
        Rvalue::StaticLoad(_) => false,
    }
}

/// Every local `stmt` reads or writes, once each: the locals
/// [`stmt_mentions_local`] answers true for.
fn stmt_mentioned_locals(stmt: &Statement) -> Vec<Local> {
    let mut out = Vec::new();
    let mut place = |p: &Place, out: &mut Vec<Local>| {
        out.push(p.local);
        for projection in &p.projection {
            if let Projection::Index(index) = projection {
                out.push(*index);
            }
        }
    };
    let operand = |op: &Operand, out: &mut Vec<Local>, place: &mut dyn FnMut(&Place, &mut Vec<Local>)| {
        if let Operand::Copy(p) = op {
            place(p, out);
        }
    };
    match &stmt.kind {
        StatementKind::Assign { place: target, rvalue } => {
            place(target, &mut out);
            match rvalue {
                Rvalue::Use(op)
                | Rvalue::UnaryOp { operand: op, .. }
                | Rvalue::Cast { operand: op, .. }
                | Rvalue::Repeat { value: op, .. } => operand(op, &mut out, &mut place),
                Rvalue::BinaryOp { lhs, rhs, .. } => {
                    operand(lhs, &mut out, &mut place);
                    operand(rhs, &mut out, &mut place);
                }
                Rvalue::Aggregate { operands: ops, .. }
                | Rvalue::CallIntrinsic { args: ops, .. } => {
                    for op in ops {
                        operand(op, &mut out, &mut place);
                    }
                }
                Rvalue::Len(p) | Rvalue::Ref { place: p, .. } => place(p, &mut out),
                Rvalue::StaticLoad(_) => {}
            }
        }
        StatementKind::SetDiscriminant { place: target, .. } => place(target, &mut out),
        StatementKind::StaticStore { value, .. } => operand(value, &mut out, &mut place),
        StatementKind::IterSource { dst, source, .. } => {
            place(dst, &mut out);
            operand(source, &mut out, &mut place);
        }
        StatementKind::IterAdapter {
            dst,
            upstream,
            closure_or_arg,
            ..
        } => {
            place(dst, &mut out);
            place(upstream, &mut out);
            if let Some(arg) = closure_or_arg {
                operand(arg, &mut out, &mut place);
            }
        }
        StatementKind::IterNext {
            dst_option,
            iter_place,
            ..
        } => {
            place(dst_option, &mut out);
            place(iter_place, &mut out);
        }
        StatementKind::StorageLive(l) | StatementKind::StorageDead(l) => out.push(*l),
        StatementKind::Nop => {}
    }
    out.sort_unstable_by_key(|l| l.0);
    out.dedup();
    out
}

/// Every local `t` reads or writes, once each: the locals
/// [`term_mentions_local`] answers true for.
fn term_mentioned_locals(t: &Terminator) -> Vec<Local> {
    let mut out = Vec::new();
    let push_operand = |op: &Operand, out: &mut Vec<Local>| {
        if let Operand::Copy(p) = op {
            out.push(p.local);
            for projection in &p.projection {
                if let Projection::Index(index) = projection {
                    out.push(*index);
                }
            }
        }
    };
    match t {
        Terminator::SwitchInt { discriminant, .. } => push_operand(discriminant, &mut out),
        Terminator::Call {
            callee,
            args,
            destination,
            ..
        } => {
            push_operand(callee, &mut out);
            for arg in args {
                push_operand(arg, &mut out);
            }
            push_operand(&Operand::Copy(destination.clone()), &mut out);
        }
        Terminator::Assert { cond, msg, .. } => {
            push_operand(cond, &mut out);
            for op in msg.operands() {
                push_operand(op, &mut out);
            }
        }
        _ => {}
    }
    out.sort_unstable_by_key(|l| l.0);
    out.dedup();
    out
}

/// `true` when `stmt` reads or writes `local` in any position.
pub(crate) fn stmt_mentions_local(stmt: &Statement, local: Local) -> bool {
    match &stmt.kind {
        StatementKind::Assign { place, rvalue } => {
            place_mentions_local(place, local) || rvalue_mentions_local(rvalue, local)
        }
        StatementKind::SetDiscriminant { place, .. } => place_mentions_local(place, local),
        StatementKind::StaticStore { value, .. } => operand_mentions_local(value, local),
        StatementKind::IterSource { dst, source, .. } => {
            place_mentions_local(dst, local) || operand_mentions_local(source, local)
        }
        StatementKind::IterAdapter {
            dst,
            upstream,
            closure_or_arg,
            ..
        } => {
            place_mentions_local(dst, local)
                || place_mentions_local(upstream, local)
                || closure_or_arg
                    .as_ref()
                    .is_some_and(|arg| operand_mentions_local(arg, local))
        }
        StatementKind::IterNext {
            dst_option,
            iter_place,
            ..
        } => place_mentions_local(dst_option, local) || place_mentions_local(iter_place, local),
        StatementKind::StorageLive(l) | StatementKind::StorageDead(l) => *l == local,
        StatementKind::Nop => false,
    }
}

/// `true` when `stmt` assigns the bare local `local` (a full
/// reassignment, not a projected field/element write).
fn stmt_writes_bare(stmt: &Statement, local: Local) -> bool {
    matches!(&stmt.kind, StatementKind::Assign { place, .. }
        if place.projection.is_empty() && place.local == local)
}

pub(crate) fn term_mentions_local(t: &Terminator, local: Local) -> bool {
    let m = |op: &Operand| operand_mentions_local(op, local);
    match t {
        Terminator::SwitchInt { discriminant, .. } => m(discriminant),
        Terminator::Call {
            callee,
            args,
            destination,
            ..
        } => m(callee) || args.iter().any(m) || place_mentions_local(destination, local),
        Terminator::Assert { cond, msg, .. } => m(cond) || msg.operands().any(m),
        _ => false,
    }
}

/// Per parameter, whether `body` never reads it. A recursive call may pass the
/// parameter to itself unchanged, as `label` in `count(label, n - 1)`. Any
/// other mention counts as a read.
#[must_use]
pub fn params_only_passed_on(body: &Body) -> Vec<bool> {
    let calls_itself = |callee: &Operand| match callee {
        Operand::Const(ConstValue::Str(name)) => *name == body.name,
        Operand::FnRef { def, .. } => body.def == Some(*def),
        _ => false,
    };
    (0..body.arity)
        .map(|index| {
            let local = Local(index + 1);
            let kept_by_the_frame = [
                &body.lent_slots,
                &body.view_roots,
                &body.lent_copies,
                &body.address_params,
            ]
            .iter()
            .any(|locals| locals.contains(&local));
            !kept_by_the_frame
                && body.blocks.iter().all(|block| {
                    let passed_on = match &block.terminator {
                        Terminator::Call {
                            callee,
                            args,
                            destination,
                            ..
                        } if calls_itself(callee) => {
                            !place_mentions_local(destination, local)
                                && args.iter().enumerate().all(|(at, arg)| {
                                    if at == index as usize {
                                        matches!(arg, Operand::Copy(place)
                                            if place.local == local && place.projection.is_empty())
                                    } else {
                                        !operand_mentions_local(arg, local)
                                    }
                                })
                        }
                        Terminator::Drop { place, .. } => !place_mentions_local(place, local),
                        other => !term_mentions_local(other, local),
                    };
                    passed_on
                        && !block
                            .stmts
                            .iter()
                            .any(|stmt| stmt_mentions_local(stmt, local))
                })
        })
        .collect()
}

fn term_writes_bare(t: &Terminator, local: Local) -> bool {
    matches!(t, Terminator::Call { destination, .. }
        if destination.projection.is_empty() && destination.local == local)
}

/// Block successor indices.
fn successor_indices(t: &Terminator) -> Vec<usize> {
    match t {
        Terminator::Goto { target } => vec![target.0 as usize],
        Terminator::SwitchInt { arms, default, .. } => {
            let mut v: Vec<usize> = arms.iter().map(|(_, b)| b.0 as usize).collect();
            v.push(default.0 as usize);
            v
        }
        Terminator::Call { target, .. } => target.iter().map(|t| t.0 as usize).collect(),
        Terminator::Assert { target, .. } | Terminator::Drop { target, .. } => {
            vec![target.0 as usize]
        }
        Terminator::Return | Terminator::Unreachable | Terminator::Resume | Terminator::Panic { .. } => Vec::new(),
    }
}

/// Forward liveness probe: starting just after statement `after_stmt` in
/// `start_block`, returns `true` when `x` is read on some path before it
/// is overwritten. A bare reassignment (or a call destination) kills the
/// path; any other appearance of `x` - including an RC accounting call on
/// it - counts as a read and makes `x` live. Conservative: any uncertain
/// reach reports live so the caller keeps the retain/release pair.
fn local_live_after(
    body: &Body,
    succs: &[Vec<usize>],
    start_block: usize,
    after_stmt: usize,
    x: Local,
) -> bool {
    let n = body.blocks.len();
    let mut stack: Vec<(usize, usize)> = vec![(start_block, after_stmt + 1)];
    let mut visited = vec![false; n];
    while let Some((b, from)) = stack.pop() {
        let blk = &body.blocks[b];
        let mut killed = false;
        for sj in from..blk.stmts.len() {
            let st = &blk.stmts[sj];
            if stmt_writes_bare(st, x) {
                // `x = f(x)` reads the old value before overwriting.
                if let StatementKind::Assign { rvalue, .. } = &st.kind
                    && rvalue_mentions_local(rvalue, x)
                {
                    return true;
                }
                killed = true;
                break;
            }
            if stmt_mentions_local(st, x) {
                return true;
            }
        }
        if killed {
            continue;
        }
        let t = &blk.terminator;
        if term_writes_bare(t, x) {
            if let Terminator::Call { callee, args, .. } = t
                && (operand_mentions_local(callee, x)
                    || args.iter().any(|o| operand_mentions_local(o, x)))
            {
                return true;
            }
            continue;
        }
        if term_mentions_local(t, x) {
            return true;
        }
        for &s in &succs[b] {
            if !visited[s] {
                visited[s] = true;
                stack.push((s, 0));
            }
        }
    }
    false
}

/// RC retain/release last-use elision (item 3). Cancels a tightly
/// bracketed `retain(x)` / `release(x)` pair on a non-shared,
/// non-region, RC-managed local `x` whose reference is moved into a
/// surviving holder.
///
/// A pair is cancelled only when, conservatively, all hold:
/// - the retain is a plain strong retain (`gos_rt_rc_retain` /
///   `gos_rt_vec_retain`) on a bare local - never a field / weak /
///   aggregate accounting op;
/// - `x` is RC-managed, not a `region` local, and the goroutine-share
///   analysis ([`crate::ownership::ShareFacts`]) reports it not
///   goroutine-shared (a shared object carries the `SHARED_BIT` atomic
///   boundary, where another goroutine may concurrently adjust the count,
///   so the balanced pair is load-bearing for that protocol);
/// - the statement directly before the retain reads `x` (the forwarding
///   use whose new reference the retain accounts for) and does not
///   reassign it;
/// - the matching release (the type-paired opposite name) follows in the
///   same block with no other mention of `x` between the two - a tight
///   bracket on one object;
/// - `x` is dead on every path after the release.
///
/// Because the holder created by the forwarding use keeps its own
/// balanced release and `x` is dead, removing both members moves `x`'s
/// single share into that holder without changing the object's reference
/// count at any point outside the bracket. Both members are removed or
/// neither; a missed pair only keeps the original (correct) timing.
/// Drops the plain retains and releases of locals that only ever hold a
/// unit-variant singleton.
///
/// `gos_rt_enum_unit` answers a node pinned for the process (or null when
/// allocation fails), whose count retain and release never change, so the
/// calls only cost their dispatch. A local qualifies when every write to it
/// is such a call, the null constant, or a copy of another qualifying local;
/// a parameter, which the caller fills, and a local anything borrows never
/// do.
pub(crate) fn elide_unit_variant_rc(body: &mut Body) {
    let n = body.locals.len();
    let mut immortal = vec![true; n];
    for flag in immortal.iter_mut().take(body.arity as usize + 1) {
        *flag = false;
    }
    let mut copies: Vec<(usize, usize)> = Vec::new();
    let disqualify = |place: &Place, immortal: &mut Vec<bool>| {
        if let Some(flag) = immortal.get_mut(place.local.0 as usize) {
            *flag = false;
        }
    };
    for block in &body.blocks {
        for stmt in &block.stmts {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            if let Rvalue::Ref { place: borrowed, .. } = rvalue {
                disqualify(borrowed, &mut immortal);
            }
            if !place.projection.is_empty() {
                disqualify(place, &mut immortal);
                continue;
            }
            match rvalue {
                Rvalue::Use(Operand::Const(ConstValue::Int(0))) => {}
                Rvalue::Use(Operand::Copy(source)) if source.projection.is_empty() => {
                    copies.push((place.local.0 as usize, source.local.0 as usize));
                }
                _ => disqualify(place, &mut immortal),
            }
        }
        match &block.terminator {
            Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                destination,
                ..
            } if name == "gos_rt_enum_unit" && destination.projection.is_empty() => {}
            Terminator::Call { destination, .. } => disqualify(destination, &mut immortal),
            _ => {}
        }
    }
    loop {
        let mut changed = false;
        for &(dest, source) in &copies {
            if immortal.get(dest) == Some(&true) && immortal.get(source) != Some(&true) {
                immortal[dest] = false;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    for block in &mut body.blocks {
        for stmt in &mut block.stmts {
            if let StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { name, args },
                ..
            } = &stmt.kind
                && matches!(*name, "gos_rt_rc_retain" | "gos_rt_rc_release")
                && let [Operand::Copy(target)] = args.as_slice()
                && target.projection.is_empty()
                && immortal.get(target.local.0 as usize) == Some(&true)
            {
                stmt.kind = StatementKind::Nop;
            }
        }
    }
}

/// Drops RC accounting on a place already set to the null constant. Every
/// `gos_rt_*` release null-checks its argument, so such a call cannot do
/// anything; removing it is a pure win at the drop-elaboration entry a
/// constructor emits, and at a return reached only on paths that gave the
/// value back early and nulled its place. A write reaching the place, inside
/// it, or around it forgets the fact. Facts flow forward along every edge and
/// meet as the intersection of a block's predecessors; a call forgets the
/// places it is handed or writes. A local whose address is ever taken is
/// never known null, since a write through the address would not show here.
pub(crate) fn elide_null_rc_accounting(body: &mut Body) {
    if body.blocks.is_empty() {
        return;
    }
    let mut borrowed: HashSet<Local> = HashSet::new();
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign {
                rvalue: Rvalue::Ref { place, .. },
                ..
            } = &stmt.kind
            {
                borrowed.insert(place.local);
            }
        }
    }
    let entry = null_entry_facts(body, &borrowed);
    for (block, entry) in body.blocks.iter_mut().zip(entry) {
        let Some(mut null_places) = entry else {
            continue;
        };
        let mut drop_at: Vec<usize> = Vec::new();
        for (index, stmt) in block.stmts.iter().enumerate() {
            if null_place_step(stmt, &mut null_places, &borrowed) {
                drop_at.push(index);
            }
        }
        for index in drop_at.into_iter().rev() {
            block.stmts.remove(index);
        }
    }
}

/// The places known to hold null, grouped by their local: every question
/// asked of them is about the places of one local.
#[derive(Clone, Default, PartialEq)]
struct NullPlaces {
    /// No local maps to an empty list, so two equal sets compare equal.
    by_local: HashMap<Local, Vec<Place>>,
}

impl NullPlaces {
    fn of(&self, local: Local) -> &[Place] {
        self.by_local.get(&local).map_or(&[], Vec::as_slice)
    }

    fn holds(&self, place: &Place) -> bool {
        self.of(place.local).contains(place)
    }

    fn insert(&mut self, place: Place) {
        let known = self.by_local.entry(place.local).or_default();
        if !known.contains(&place) {
            known.push(place);
        }
    }

    /// Forgets every place a write to `place` may change.
    fn forget_overlapping(&mut self, place: &Place) {
        if let Some(known) = self.by_local.get_mut(&place.local) {
            known.retain(|known| !places_overlap(known, place));
            if known.is_empty() {
                self.by_local.remove(&place.local);
            }
        }
    }

    fn forget_local(&mut self, local: Local) {
        self.by_local.remove(&local);
    }

    fn clear(&mut self) {
        self.by_local.clear();
    }

    /// Keeps only the places `other` knows too.
    fn keep_common(&mut self, other: &Self) {
        self.by_local.retain(|local, known| {
            let theirs = other.of(*local);
            known.retain(|place| theirs.contains(place));
            !known.is_empty()
        });
    }
}

/// Moves the null places past `stmt`, answering whether `stmt` releases one
/// of them and so does nothing.
fn null_place_step(
    stmt: &Statement,
    null_places: &mut NullPlaces,
    borrowed: &HashSet<Local>,
) -> bool {
    match &stmt.kind {
        StatementKind::Assign { place, rvalue } => {
            if let Rvalue::CallIntrinsic { name, args } = rvalue
                && null_safe_accounting(name)
                && let Some((Operand::Copy(target), rest)) = args.split_first()
                && rest.iter().all(|a| matches!(a, Operand::Const(_)))
                && null_places.holds(target)
            {
                return true;
            }
            let is_borrowed = borrowed.contains(&place.local);
            // What a copy or an aggregate carries over from known-null words,
            // read before the write below forgets anything.
            let carried = if is_borrowed {
                Vec::new()
            } else {
                null_parts_written(place, rvalue, null_places)
            };
            null_places.forget_overlapping(place);
            if matches!(rvalue, Rvalue::Use(Operand::Const(ConstValue::Int(0)))) && !is_borrowed {
                null_places.insert(place.clone());
            }
            for known in carried {
                null_places.insert(known);
            }
        }
        StatementKind::StorageLive(_) | StatementKind::StorageDead(_) | StatementKind::Nop => {}
        _ => null_places.clear(),
    }
    false
}

/// The null places left after `terminator` runs.
fn null_exit(terminator: &Terminator, null_places: &mut NullPlaces) {
    match terminator {
        Terminator::Goto { .. } | Terminator::SwitchInt { .. } | Terminator::Assert { .. } => {}
        Terminator::Call {
            destination, args, ..
        } => {
            null_places.forget_overlapping(destination);
            // A callee may write a local it is handed by slot address.
            for arg in args {
                if let Operand::Copy(handed) = arg {
                    null_places.forget_local(handed.local);
                }
            }
        }
        Terminator::Drop { place, .. } => null_places.forget_overlapping(place),
        Terminator::Return | Terminator::Resume | Terminator::Unreachable | Terminator::Panic { .. } => {
            null_places.clear();
        }
    }
}

/// The places known null on entry to each block, the intersection over its
/// predecessors; `None` for a block never reached.
fn null_entry_facts(body: &Body, borrowed: &HashSet<Local>) -> Vec<Option<NullPlaces>> {
    let n_blocks = body.blocks.len();
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n_blocks];
    for (bi, block) in body.blocks.iter().enumerate() {
        for succ in successor_indices(&block.terminator) {
            if let Some(list) = preds.get_mut(succ) {
                list.push(bi);
            }
        }
    }
    let mut entry: Vec<Option<NullPlaces>> = vec![None; n_blocks];
    entry[0] = Some(NullPlaces::default());
    let mut exit: Vec<Option<NullPlaces>> = vec![None; n_blocks];
    let mut changed = true;
    while changed {
        changed = false;
        for bi in 0..n_blocks {
            let incoming = if bi == 0 {
                Some(NullPlaces::default())
            } else {
                let mut met: Option<NullPlaces> = None;
                for &pred in &preds[bi] {
                    let Some(facts) = &exit[pred] else {
                        continue;
                    };
                    met = Some(match met {
                        None => facts.clone(),
                        Some(mut so_far) => {
                            so_far.keep_common(facts);
                            so_far
                        }
                    });
                }
                met
            };
            let Some(incoming) = incoming else {
                continue;
            };
            if entry[bi].as_ref() == Some(&incoming) && exit[bi].is_some() {
                continue;
            }
            let mut after = incoming.clone();
            for stmt in &body.blocks[bi].stmts {
                null_place_step(stmt, &mut after, borrowed);
            }
            null_exit(&body.blocks[bi].terminator, &mut after);
            entry[bi] = Some(incoming);
            if exit[bi].as_ref() != Some(&after) {
                exit[bi] = Some(after);
                changed = true;
            }
        }
    }
    entry
}

/// The places below `place` that hold null once `place = rvalue` runs: the
/// zero operands of an aggregate, and the known-null parts of a copied or
/// aggregated value, at the same paths below the destination.
fn null_parts_written(place: &Place, rvalue: &Rvalue, null_places: &NullPlaces) -> Vec<Place> {
    let below = |src: &Place, prefix: Vec<Projection>| -> Vec<Place> {
        null_places
            .of(src.local)
            .iter()
            .filter(|known| {
                known.projection.len() > src.projection.len()
                    && known.projection.starts_with(&src.projection)
            })
            .map(|known| {
                let mut projection = prefix.clone();
                projection.extend(known.projection[src.projection.len()..].iter().cloned());
                Place {
                    local: place.local,
                    projection,
                }
            })
            .collect()
    };
    match rvalue {
        Rvalue::Use(Operand::Copy(src)) => below(src, place.projection.clone()),
        Rvalue::Aggregate { operands, .. } => {
            let mut out = Vec::new();
            for (i, operand) in operands.iter().enumerate() {
                let mut field = place.projection.clone();
                field.push(Projection::Field(u32::try_from(i).unwrap_or(u32::MAX)));
                match operand {
                    Operand::Const(ConstValue::Int(0)) => out.push(Place {
                        local: place.local,
                        projection: field,
                    }),
                    Operand::Copy(src) => out.extend(below(src, field)),
                    _ => {}
                }
            }
            out
        }
        _ => Vec::new(),
    }
}

/// Whether `name` is an accounting call that does nothing for a null value or
/// an all-zero carrier in its first argument, its other arguments constants.
fn null_safe_accounting(name: &str) -> bool {
    rc_release_only(name)
        || matches!(
            name,
            "gos_rt_rc_retain"
                | "gos_rt_vec_retain"
                | "gos_rt_str_retain"
                | "gos_rt_str_retain_typed"
                | "gos_rt_result_payload_release"
                | "gos_rt_result_payload_retain"
                | "gos_rt_result_ok_payload_release"
                | "gos_rt_option_slot_release_err"
                | "gos_rt_option_slot_retain_err"
        )
}

/// Whether `name` is an RC release whose argument the runtime null-checks.
fn rc_release_only(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_rc_release"
            | "gos_rt_vec_free"
            | "gos_rt_str_free"
            | "gos_rt_str_free_typed"
            | "gos_rt_map_free"
            | "gos_rt_set_free"
            | "gos_rt_deque_free"
            | "gos_rt_error_free"
    )
}

pub(crate) fn elide_redundant_rc_pairs(body: &mut Body, tcx: &TyCtxt) {
    let n_blocks = body.blocks.len();
    if n_blocks == 0 {
        return;
    }
    let n_locals = body.locals.len();
    let share = crate::ownership::ShareFacts::compute(body);
    let succs: Vec<Vec<usize>> = body
        .blocks
        .iter()
        .map(|b| successor_indices(&b.terminator))
        .collect();

    // A value whose release can run a cleanup keeps every count, so the
    // cleanup runs where the program placed it.
    let is_rc_local = |x: Local| -> bool {
        let i = x.0 as usize;
        i < n_locals
            && tcx.is_rc_managed(body.locals[i].ty)
            && !body.locals[i].region
            && !tcx.is_scope_bound(body.locals[i].ty)
    };

    let mut cancels: Vec<(usize, usize, usize)> = Vec::new();
    for bi in 0..n_blocks {
        let stmts = &body.blocks[bi].stmts;
        for ir in 0..stmts.len() {
            let StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { name, args },
                ..
            } = &stmts[ir].kind
            else {
                continue;
            };
            let Some(rel_name) = rc_paired_release(name) else {
                continue;
            };
            let Some(x) = rc_bare_local_arg(args) else {
                continue;
            };
            if !is_rc_local(x) || share.is_goroutine_shared(x) {
                continue;
            }
            // The forwarding use that the retain accounts for must sit
            // immediately before it and read (not reassign) `x`, or be a
            // whole copy of `x` into another local right after it: the
            // retain-copy-release spelling of a move.
            let search_from = if ir > 0
                && !stmt_writes_bare(&stmts[ir - 1], x)
                && stmt_mentions_local(&stmts[ir - 1], x)
            {
                ir + 1
            } else {
                match next_live_stmt(stmts, ir + 1) {
                    Some(use_at) if copies_whole_local(&stmts[use_at], x) => use_at + 1,
                    _ => continue,
                }
            };
            // Find the paired release: the first matching release of `x`
            // in this block, with no other mention of `x` in between.
            let mut paired: Option<usize> = None;
            for (j, stmt) in stmts.iter().enumerate().skip(search_from) {
                if let StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name: dn, args: da },
                    ..
                } = &stmt.kind
                    && *dn == rel_name
                    && rc_bare_local_arg(da) == Some(x)
                {
                    paired = Some(j);
                    break;
                }
                if stmt_mentions_local(stmt, x) {
                    break;
                }
            }
            let Some(id) = paired else {
                continue;
            };
            if local_live_after(body, &succs, bi, id, x) {
                continue;
            }
            // Collector-vs-stack-live contract (F13): a cycle-capable value
            // (a user struct/enum that can hold a back-reference) is a
            // potential trial-deletion candidate. Its retain accounts for the
            // stack reference; cancelling the retain/release pair leaves that
            // reference uncounted, so a trial deletion triggered by an
            // allocation safepoint inside the window would treat the value as
            // cycle-internal and reclaim a still-stack-live member. Keep the
            // pair when an allocation lies between the retain and its release.
            // Strings, vecs, and maps cannot form a collectable cycle, so
            // their pairs still cancel.
            let cycle_capable = matches!(
                body.locals.get(x.0 as usize).map(|d| tcx.kind_of(d.ty)),
                Some(gossamer_types::TyKind::Adt { .. })
            );
            if cycle_capable && block_allocates_between(&body.blocks[bi], ir, id) {
                continue;
            }
            cancels.push((bi, ir, id));
        }
    }
    if !cancels.is_empty() && std::env::var_os("GOS_RC_ELIDE_STATS").is_some() {
        eprintln!(
            "[rc-elide] {}: cancelled {} pair(s)",
            body.name,
            cancels.len()
        );
    }
    for (bi, ir, id) in cancels {
        body.blocks[bi].stmts[ir].kind = StatementKind::Nop;
        body.blocks[bi].stmts[id].kind = StatementKind::Nop;
    }
}

/// Whether `stmt` is `y = x` for another bare local `y`.
fn copies_whole_local(stmt: &Statement, x: Local) -> bool {
    matches!(&stmt.kind, StatementKind::Assign {
        place,
        rvalue: Rvalue::Use(Operand::Copy(source)),
    } if place.projection.is_empty()
        && place.local != x
        && source.local == x
        && source.projection.is_empty())
}

/// True when block `block` performs an RC allocation between statement
/// indices `from` and `to` (exclusive). A `gos_rc_alloc` can trip the
/// cycle collector's allocation-pressure trigger, so it is a collection
/// safepoint within the retain/release window.
fn block_allocates_between(block: &BasicBlock, from: usize, to: usize) -> bool {
    block
        .stmts
        .iter()
        .take(to)
        .skip(from + 1)
        .any(|s| match &s.kind {
            StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { name, .. },
                ..
            } => *name == "gos_rc_alloc" || *name == "gos_rc_alloc_tagged",
            _ => false,
        })
}

// ---------------------------------------------------------------------------
// Borrowed-holder RC elision.
// ---------------------------------------------------------------------------

/// The runtime helpers that only read the heap value at argument `index`,
/// leaving both what it reaches and its reference count alone.
fn helper_reads_only(name: &str, index: usize) -> bool {
    // Two strings or lists compared or searched in place, neither kept.
    if index <= 1
        && matches!(
            name,
            "gos_rt_str_eq"
                | "gos_rt_str_compare"
                | "gos_rt_str_contains"
                | "gos_rt_str_starts_with"
                | "gos_rt_str_ends_with"
                | "gos_rt_str_equal_fold"
                | "gos_rt_str_find"
                | "gos_rt_str_find_opt"
                | "gos_rt_vec_contains_str"
                | "gos_rt_vec_desc_cmp"
                | "gos_rt_vec_eq"
        )
    {
        return true;
    }
    // Two ranges compared in place: each list is followed by its bounds.
    if name == "gos_rt_vec_range_eq" && matches!(index, 0 | 3) {
        return true;
    }
    // The JSON writer only copies the text in argument 1, and a joined step
    // the String it writes after its literal in argument 3.
    if index == 1
        && (matches!(
            name,
            "gos_rt_serde_wr_str" | "gos_rt_serde_wr_text" | "gos_rt_serde_wr_raw"
        ) || name.starts_with("gos_rt_serde_wr_raw_")
            || name.starts_with("gos_rt_serde_wr_row"))
    {
        return true;
    }
    if index == 3 && name == "gos_rt_serde_wr_raw_str" {
        return true;
    }
    // A row step copies the text of the strings and lists its plan names.
    if index >= 3 && name.starts_with("gos_rt_serde_wr_row") {
        return true;
    }
    match index {
        0 => matches!(
            name,
            "gos_rt_vec_len"
                | "gos_rt_len"
                | "gos_rt_vec_get_i64"
                | "gos_rt_vec_get_i64_unchecked"
                | "gos_rt_vec_get_f64"
                | "gos_rt_vec_get_i128"
                | "gos_rt_vec_get_ptr"
                | "gos_rt_vec_get_opt"
                | "gos_rt_vec_is_empty"
                | "gos_rt_str_len"
                | "gos_rt_str_byte_len"
                | "gos_rt_str_char_at"
                | "gos_rt_str_byte_at"
                | "gos_rt_str_is_empty"
                | "gos_rt_hash_crc32_checksum"
                | "gos_rt_hash_crc32_checksum_string"
                | "gos_rt_hash_crc32c_checksum"
                | "gos_rt_hash_crc32c_checksum_string"
                // A two-word carrier reaches these by value, so reading a
                // word out of one cannot write anything the caller holds.
                | "gos_rt_result_disc"
                | "gos_rt_result_payload"
                | "gos_rt_option_unwrap"
                | "gos_rt_result_unwrap"
                | "gos_rt_option_unwrap_carrier"
                | "gos_rt_result_unwrap_carrier"
        ),
        // A string key is looked up, counted, or removed by its bytes; a
        // new entry copies them.
        1 => matches!(
            name,
            "gos_rt_map_get_or_str_i64"
                | "gos_rt_map_get_or_typed_str_i64"
                | "gos_rt_map_get_or_str_str"
                | "gos_rt_map_get_str_i64"
                | "gos_rt_map_get_typed_str_i64"
                | "gos_rt_map_get_str_opt"
                | "gos_rt_map_get_typed_str_opt"
                | "gos_rt_map_get_typed_str_view"
                | "gos_rt_map_get_str_str"
                | "gos_rt_map_contains_key_str"
                | "gos_rt_map_contains_key_typed_str"
                | "gos_rt_map_remove_str"
                | "gos_rt_map_remove_typed_str"
                | "gos_rt_map_pop_str"
                | "gos_rt_map_pop_typed_str"
                | "gos_rt_map_inc_str_i64"
                | "gos_rt_map_inc_typed_str_i64"
                | "gos_rt_hash_crc32_update"
                | "gos_rt_hash_crc32_update_window"
                | "gos_rt_hash_crc32c_update"
                | "gos_rt_hash_crc32c_update_window"
                | "gos_rt_str_push_utf8"
                | "gos_rt_str_push_json_quoted"
                | "gos_rt_str_push_substring"
                | "gos_rt_str_concat_drop_a"
                | "gos_rt_str_concat"
        ),
        _ => false,
    }
}

/// The runtime helpers that neither keep nor release a share of the value at
/// argument `index`, so a call through one leaves that value's accounting to
/// whoever owns it.
///
/// Writing through a value and keeping a share of it are separate questions.
/// An element store replaces what a slot holds and releases the outgoing
/// element; the receiver's own count is not what it touches. A carrier reader
/// answers a word out of two the caller already holds.
fn helper_keeps_no_share(name: &str, index: usize) -> bool {
    if helper_reads_only(name, index) {
        return true;
    }
    index == 0
        && matches!(
            name,
            "gos_rt_vec_set_i64" | "gos_rt_vec_set_i64_unchecked" | "gos_rt_vec_push"
        )
}

/// How a holder's share is spelled: the helper names that mint and give it
/// back, and, for a guarded aggregate, the copy-blob descriptor its walk
/// carries as a second argument.
#[derive(Clone)]
struct HolderRc {
    retains: &'static [&'static str],
    releases: &'static [&'static str],
    meta: Option<String>,
}

/// `true` when `ty` is an `Option`/`Result` carrying a guarded aggregate, so
/// a copy of one of its slots is accounted through the option-slot pair.
fn is_guarded_option(tcx: &TyCtxt, ty: Ty) -> bool {
    match tcx.kind_of(ty) {
        TyKind::Adt { def, substs } if def.local == u32::MAX || def.local == u32::MAX - 1 => substs
            .types()
            .iter()
            .take(2)
            .any(|p| tcx.aggr_copy_meta(*p).is_some()),
        _ => false,
    }
}

/// The accounting a local of `ty` carries as a borrowed holder, or `None` for
/// a type whose copy takes no share at all.
fn holder_rc_names(tcx: &TyCtxt, ty: Ty) -> Option<HolderRc> {
    let plain = |retains: &'static [&'static str], releases: &'static [&'static str]| {
        Some(HolderRc {
            retains,
            releases,
            meta: None,
        })
    };
    match tcx.kind_of(ty) {
        TyKind::String => plain(
            &["gos_rt_str_retain_typed", "gos_rt_str_retain"],
            &["gos_rt_str_free_typed", "gos_rt_str_free"],
        ),
        TyKind::Vec(_) | TyKind::Slice(_) | TyKind::Array { .. } => {
            plain(&["gos_rt_vec_retain"], &["gos_rt_vec_free"])
        }
        // A heap enum's value is the node pointer, counted as a whole. The
        // sentinel range holds runtime handles with accounting of their own.
        TyKind::Adt { def, .. }
            if def.local < u32::MAX - 16
                && tcx.is_rc_managed(ty)
                && !tcx.is_inline_enum_ty(ty) =>
        {
            plain(&["gos_rt_rc_retain"], &["gos_rt_rc_release"])
        }
        // A `Frozen` value is one counted node that is never written. A type with `impl
        // Drop` looks the same but stores its fields in a tuple and can be written, so
        // it is excluded.
        TyKind::Adt { .. }
            if tcx
                .frozen_payload(ty)
                .is_some_and(|payload| !matches!(tcx.kind_of(payload), TyKind::Tuple(_))) =>
        {
            plain(&["gos_rt_rc_retain"], &["gos_rt_rc_release"])
        }
        TyKind::Adt { .. } => {
            // A guarded aggregate's copy walks a copy-blob descriptor, which
            // names which of its words are counted. A struct whose fields the
            // lowering books one at a time carries the same share spelled per
            // field, and a type may be reached either way, so a holder of one
            // answers for both spellings.
            let meta = tcx.aggr_copy_meta(ty).map(str::to_string);
            if is_guarded_option(tcx, ty) {
                return Some(HolderRc {
                    retains: &["gos_rt_option_slot_retain"],
                    releases: &["gos_rt_option_slot_release"],
                    meta,
                });
            }
            // Only the field kinds whose share is a count on shared storage
            // qualify - a value container's share is a copy of the storage,
            // which the copy's own death is what returns.
            let fields = crate::lower::aggregate_rc_field_paths(tcx, ty);
            if fields.iter().any(|(_, kind)| {
                !matches!(
                    kind,
                    crate::lower::FieldRcKind::Vec | crate::lower::FieldRcKind::Rc
                )
            }) {
                return None;
            }
            if meta.is_none() && fields.is_empty() {
                return None;
            }
            Some(HolderRc {
                retains: &["gos_rt_vec_retain", "gos_rt_rc_retain"],
                releases: &["gos_rt_vec_free", "gos_rt_rc_release"],
                meta,
            })
        }
        _ => None,
    }
}

fn is_rc_retain_name(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_rc_retain"
            | "gos_rt_vec_retain"
            | "gos_rt_str_retain_typed"
            | "gos_rt_str_retain"
            | "gos_rt_map_retain"
            | "gos_rt_rc_weak_retain"
            | "gos_rt_aggr_retain_children"
            | "gos_rt_option_slot_retain"
    )
}

fn is_rc_release_name(name: &str) -> bool {
    rc_release_only(name)
        || matches!(
            name,
            "gos_rt_rc_weak_release"
                | "gos_rt_map_field_release"
                | "gos_rt_set_field_release"
                | "gos_rt_deque_field_release"
                | "gos_rt_bheap_field_release"
                | "gos_rt_json_field_release"
                | "gos_rt_aggr_release_children"
                | "gos_rt_option_slot_release"
        )
}

/// The bare local and copy-blob descriptor a guarded-walk accounting call
/// names, or `None` for any other argument shape.
fn rc_walk_local_arg(args: &[Operand]) -> Option<(Local, &str)> {
    if let [Operand::Copy(p), Operand::Const(ConstValue::Str(meta))] = args
        && p.projection.is_empty()
    {
        return Some((p.local, meta.as_str()));
    }
    None
}

/// How a local is written, for resolving which value it aliases.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AliasDef {
    /// Never written other than by a constant.
    None,
    /// One write, copying `Place` (bare or projected).
    Copy(Local),
    /// One write, the element address `gos_rt_vec_get_ptr` answers for the Vec in `Local`.
    ElementPtr(Local),
    /// One write, the payload word held in the carrier `Local`. The carrier's
    /// slot is what owns the value; the extraction mints nothing.
    Payload(Local),
    /// One write of some other shape, or several writes.
    Opaque,
}

/// `true` when the helper answers a view of the payload its carrier argument
/// holds, rather than a value of its own.
fn extracts_carrier_payload(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_result_payload"
            | "gos_rt_option_unwrap"
            | "gos_rt_result_unwrap"
            | "gos_rt_option_unwrap_carrier"
            | "gos_rt_result_unwrap_carrier"
    )
}

fn alias_defs(body: &Body) -> Vec<AliasDef> {
    let mut defs = vec![AliasDef::None; body.locals.len()];
    let mut note = |local: Local, def: AliasDef| {
        let slot = &mut defs[local.0 as usize];
        *slot = if *slot == AliasDef::None { def } else { AliasDef::Opaque };
    };
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign { place, rvalue } = &stmt.kind
                && place.projection.is_empty()
            {
                match rvalue {
                    Rvalue::Use(Operand::Const(_)) => {}
                    Rvalue::Use(Operand::Copy(src)) if src.local != place.local => {
                        note(place.local, AliasDef::Copy(src.local));
                    }
                    Rvalue::CallIntrinsic { name, args }
                        if extracts_carrier_payload(name)
                            && rc_bare_local_arg(args).is_some_and(|c| c != place.local) =>
                    {
                        let carrier = rc_bare_local_arg(args).unwrap_or(place.local);
                        note(place.local, AliasDef::Payload(carrier));
                    }
                    _ => note(place.local, AliasDef::Opaque),
                }
            }
        }
        if let Terminator::Call {
            callee,
            args,
            destination,
            ..
        } = &block.terminator
            && destination.projection.is_empty()
        {
            let def = match (callee, args.first()) {
                (Operand::Const(ConstValue::Str(name)), Some(Operand::Copy(vec)))
                    if views_vec_element(name) =>
                {
                    AliasDef::ElementPtr(vec.local)
                }
                (Operand::Const(ConstValue::Str(name)), Some(Operand::Copy(carrier)))
                    if extracts_carrier_payload(name)
                        && carrier.projection.is_empty()
                        && carrier.local != destination.local =>
                {
                    AliasDef::Payload(carrier.local)
                }
                _ => AliasDef::Opaque,
            };
            note(destination.local, def);
        }
    }
    defs
}

/// Whether a call of `name` answers a view of an element of the vector it is
/// handed, taking no share of it: the element's address, or an `Option` whose
/// payload is the element itself.
fn views_vec_element(name: &str) -> bool {
    matches!(name, "gos_rt_vec_get_ptr" | "gos_rt_vec_get_opt")
}

/// Every value a local may take on: the locals a write copies or extracts a
/// payload out of, and whether any write is of a shape this analysis cannot
/// follow. A constant write contributes neither.
struct DefEdges {
    sources: Vec<Local>,
    opaque: bool,
}

fn def_edges(body: &Body) -> Vec<DefEdges> {
    let mut out: Vec<DefEdges> = (0..body.locals.len())
        .map(|_| DefEdges {
            sources: Vec::new(),
            opaque: false,
        })
        .collect();
    let mut note = |local: Local, source: Option<Local>| {
        let slot = &mut out[local.0 as usize];
        match source {
            Some(src) if src != local => {
                if !slot.sources.contains(&src) {
                    slot.sources.push(src);
                }
            }
            _ => slot.opaque = true,
        }
    };
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign { place, rvalue } = &stmt.kind
                && place.projection.is_empty()
            {
                match rvalue {
                    Rvalue::Use(Operand::Const(_)) => {}
                    Rvalue::Use(Operand::Copy(src)) => note(place.local, Some(src.local)),
                    Rvalue::CallIntrinsic { name, args } if extracts_carrier_payload(name) => {
                        note(place.local, rc_bare_local_arg(args));
                    }
                    _ => note(place.local, None),
                }
            }
        }
        if let Terminator::Call {
            callee,
            args,
            destination,
            ..
        } = &block.terminator
            && destination.projection.is_empty()
        {
            let source = match (callee, args.first()) {
                (Operand::Const(ConstValue::Str(name)), Some(Operand::Copy(src)))
                    if (views_vec_element(name) || extracts_carrier_payload(name))
                        && src.projection.is_empty() =>
                {
                    Some(src.local)
                }
                _ => None,
            };
            note(destination.local, source);
        }
    }
    out
}

/// A field path step that names storage inside an element or a payload, where
/// no field index says which part of it is reached.
const INSIDE_FIELD: u32 = u32::MAX;

/// The field indices a place's projection walks, ending in [`INSIDE_FIELD`]
/// once a step is anything but a field. A dereference of the place's own local
/// comes first when the local is a reference and changes no field.
fn projection_field_path(projection: &[Projection]) -> Vec<u32> {
    let mut path = Vec::with_capacity(projection.len());
    for (i, step) in projection.iter().enumerate() {
        match step {
            Projection::Field(field) => path.push(*field),
            Projection::Deref if i == 0 => {}
            _ => {
                path.push(INSIDE_FIELD);
                break;
            }
        }
    }
    path
}

/// Each local's field path from its alias root: a copy through field
/// projections appends those fields, an element address or a payload read
/// appends [`INSIDE_FIELD`], and a local with any other or more than one
/// definition has none.
fn alias_field_paths(body: &Body, roots: &[Local]) -> Vec<Option<Vec<u32>>> {
    let n = body.locals.len();
    let mut step: Vec<Option<(Local, Vec<u32>)>> = vec![None; n];
    let mut defined = vec![false; n];
    let mut note = |local: Local, next: Option<(Local, Vec<u32>)>| {
        let i = local.0 as usize;
        step[i] = if std::mem::replace(&mut defined[i], true) { None } else { next };
    };
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign { place, rvalue } = &stmt.kind
                && place.projection.is_empty()
            {
                match rvalue {
                    Rvalue::Use(Operand::Const(_)) => {}
                    Rvalue::Use(Operand::Copy(src)) if src.local != place.local => {
                        note(place.local, Some((src.local, projection_field_path(&src.projection))));
                    }
                    Rvalue::CallIntrinsic { name, args } if extracts_carrier_payload(name) => {
                        note(place.local, rc_bare_local_arg(args).map(|c| (c, vec![INSIDE_FIELD])));
                    }
                    _ => note(place.local, None),
                }
            }
        }
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            destination,
            ..
        } = &block.terminator
            && destination.projection.is_empty()
        {
            let next = match args.first() {
                Some(Operand::Copy(src))
                    if src.projection.is_empty()
                        && (views_vec_element(name) || extracts_carrier_payload(name)) =>
                {
                    Some((src.local, vec![INSIDE_FIELD]))
                }
                _ => None,
            };
            note(destination.local, next);
        }
    }
    (0..n)
        .map(|i| {
            let mut path: Vec<u32> = Vec::new();
            let mut current = Local(u32::try_from(i).unwrap_or(0));
            for _ in 0..=n {
                if roots[current.0 as usize] == current {
                    path.reverse();
                    return Some(path);
                }
                let (src, fields) = step[current.0 as usize].as_ref()?;
                path.extend(fields.iter().rev());
                current = *src;
            }
            None
        })
        .collect()
}

/// `true` when `place` provably names storage apart from the holder's: both
/// field paths are known and they part at a field index before either enters
/// an element or a payload.
fn place_outside_holder(
    paths: &[Option<Vec<u32>>],
    holder: Option<&[u32]>,
    place: &Place,
) -> bool {
    let Some(holder) = holder else {
        return false;
    };
    let Some(Some(base)) = paths.get(place.local.0 as usize) else {
        return false;
    };
    let mut full = base.clone();
    full.extend(projection_field_path(&place.projection));
    for (a, b) in full.iter().zip(holder) {
        if *a == INSIDE_FIELD || *b == INSIDE_FIELD {
            return false;
        }
        if a != b {
            return true;
        }
    }
    false
}

/// The local whose value `local` is an alias of: the origin of its chain of
/// copies and element addresses, or `local` itself.
fn alias_root(defs: &[AliasDef], local: Local) -> Local {
    let mut current = local;
    let mut steps = 0;
    loop {
        let next = match defs[current.0 as usize] {
            AliasDef::Copy(src) | AliasDef::ElementPtr(src) | AliasDef::Payload(src) => src,
            AliasDef::None | AliasDef::Opaque => return current,
        };
        steps += 1;
        if next == current || steps > defs.len() {
            return current;
        }
        current = next;
    }
}

fn operand_in_chain(op: &Operand, chain: &[bool]) -> bool {
    matches!(op, Operand::Copy(p) if chain[p.local.0 as usize])
}

/// What a call's callee is, for deciding whether an argument it reads could
/// be written through.
enum CalleeKind<'a> {
    User,
    Runtime(&'a str),
    Unknown,
}

fn callee_kind(callee: &Operand) -> CalleeKind<'_> {
    match callee {
        Operand::Const(ConstValue::Str(name)) => {
            if name.starts_with("gos_rt_") || name.starts_with("gos_rc") {
                CalleeKind::Runtime(name)
            } else {
                CalleeKind::User
            }
        }
        Operand::FnRef { .. } => CalleeKind::User,
        _ => CalleeKind::Unknown,
    }
}

/// Which parameters of each user body are `&mut`, the one parameter shape a
/// callee can write the caller's value through: a by-value parameter receives
/// a value of its own and a shared `&` parameter only reads.
pub(crate) struct CalleeParams {
    mut_params: HashMap<String, Vec<bool>>,
    def_to_name: HashMap<u32, String>,
}

impl CalleeParams {
    /// Records the parameter shapes of every body in `bodies`.
    pub(crate) fn compute(bodies: &[Body], tcx: &TyCtxt) -> Self {
        let mut_params = bodies
            .iter()
            .map(|body| {
                let arity = body.arity as usize;
                let params = body
                    .locals
                    .iter()
                    .skip(1)
                    .take(arity)
                    .map(|decl| {
                        matches!(
                            tcx.kind_of(decl.ty),
                            TyKind::Ref {
                                mutability: gossamer_types::Mutbl::Mut,
                                ..
                            }
                        )
                    })
                    .collect();
                (body.name.clone(), params)
            })
            .collect();
        let def_to_name = bodies
            .iter()
            .filter_map(|b| b.def.map(|d| (d.local, b.name.clone())))
            .collect();
        Self {
            mut_params,
            def_to_name,
        }
    }

    /// A table that knows no callee, so every user call keeps the rule that
    /// holds without a signature.
    #[cfg(test)]
    pub(crate) fn unknown() -> Self {
        Self {
            mut_params: HashMap::new(),
            def_to_name: HashMap::new(),
        }
    }

    /// Whether `name` names one of the program's own lowered functions (an
    /// associated function is called by name rather than as a `FnRef`).
    pub(crate) fn is_program_fn(&self, name: &str) -> bool {
        self.mut_params.contains_key(name)
    }

    /// Whether `callee`'s parameter `index` is `&mut`, or `None` when the
    /// callee's body is not in the table.
    fn param_is_mut(&self, callee: &Operand, index: usize) -> Option<bool> {
        let name = match callee {
            Operand::Const(ConstValue::Str(name)) => name.as_str(),
            Operand::FnRef { def, substs } if substs.is_empty() => {
                self.def_to_name.get(&def.local)?.as_str()
            }
            _ => return None,
        };
        self.mut_params.get(name)?.get(index).copied()
    }
}

impl CalleeParams {
    /// Whether `callee`, a program function or a function value in `body`, may
    /// write the caller's value through argument `index`.
    pub(crate) fn may_write(
        &self,
        body: &Body,
        tcx: &TyCtxt,
        callee: &Operand,
        index: usize,
    ) -> bool {
        match callee {
            Operand::Const(_) => self.takes_mut(callee, index),
            _ => !borrows_argument(body, tcx, self, callee, index),
        }
    }

    /// Whether `callee` is a user function whose parameter `index` is `&mut`.
    /// A generic callee is looked up by its definition: the reference around
    /// a parameter does not depend on the substitution.
    pub(crate) fn takes_mut(&self, callee: &Operand, index: usize) -> bool {
        let name = match callee {
            Operand::Const(ConstValue::Str(name)) => Some(name.as_str()),
            Operand::FnRef { def, .. } => self.def_to_name.get(&def.local).map(String::as_str),
            _ => None,
        };
        name.and_then(|name| self.mut_params.get(name)?.get(index).copied())
            .unwrap_or(false)
    }
}

/// `true` when a call passing `place` at argument `index` to `callee` could
/// write the value the place reaches. A user function is handed by-value
/// arguments as borrows or as clones and can write only through a reference,
/// so a bare reference-typed local is the one by-value shape that reaches it
/// writable. A runtime helper is a borrow only where it is known to read.
fn call_arg_may_write(
    body: &Body,
    tcx: &TyCtxt,
    callees: &CalleeParams,
    callee_op: &Operand,
    callee: &CalleeKind<'_>,
    index: usize,
    place: &Place,
) -> bool {
    match callee {
        CalleeKind::User => {
            // A callee whose parameter is not `&mut` cannot write through it,
            // whatever reference the caller holds.
            if callees.param_is_mut(callee_op, index) == Some(false) {
                return false;
            }
            place.projection.is_empty()
                && matches!(
                    tcx.kind_of(body.locals[place.local.0 as usize].ty),
                    TyKind::Ref { .. }
                )
        }
        CalleeKind::Runtime(name) => !helper_reads_only(name, index),
        CalleeKind::Unknown => true,
    }
}

/// `true` when `stmt` could change or release the structure reached through
/// the chain rooted at `root`. Retains never do; a release of the root or of
/// an alias other than the holder itself may.
fn stmt_disturbs_chain(
    stmt: &Statement,
    chain: &[bool],
    root: Local,
    is_member: &[bool],
    outside: &dyn Fn(&Place) -> bool,
) -> bool {
    let in_chain = |l: Local| chain[l.0 as usize];
    let reaches = |p: &Place| in_chain(p.local) && !outside(p);
    match &stmt.kind {
        StatementKind::Assign { place, rvalue } => {
            if reaches(place) && (place.local == root || !place.projection.is_empty()) {
                return true;
            }
            match rvalue {
                Rvalue::Ref { place: p, .. } => reaches(p),
                Rvalue::CallIntrinsic { name, args } => {
                    if is_rc_retain_name(name) {
                        false
                    } else if is_rc_release_name(name) {
                        args.iter().any(|a| match a {
                            Operand::Copy(p) => reaches(p) && !is_member[p.local.0 as usize],
                            _ => false,
                        })
                    } else {
                        args.iter().enumerate().any(|(i, a)| {
                            matches!(a, Operand::Copy(p) if reaches(p)) && !helper_reads_only(name, i)
                        })
                    }
                }
                _ => false,
            }
        }
        StatementKind::SetDiscriminant { place, .. } => in_chain(place.local),
        StatementKind::StaticStore { value, .. } => operand_in_chain(value, chain),
        StatementKind::IterSource { dst, source, .. } => {
            in_chain(dst.local) || operand_in_chain(source, chain)
        }
        StatementKind::IterAdapter {
            dst,
            upstream,
            closure_or_arg,
            ..
        } => {
            in_chain(dst.local)
                || in_chain(upstream.local)
                || closure_or_arg
                    .as_ref()
                    .is_some_and(|a| operand_in_chain(a, chain))
        }
        StatementKind::IterNext {
            dst_option,
            iter_place,
            ..
        } => in_chain(dst_option.local) || in_chain(iter_place.local),
        StatementKind::StorageLive(_) | StatementKind::StorageDead(_) | StatementKind::Nop => false,
    }
}

fn term_disturbs_chain(
    body: &Body,
    tcx: &TyCtxt,
    callees: &CalleeParams,
    t: &Terminator,
    chain: &[bool],
    root: Local,
    outside: &dyn Fn(&Place) -> bool,
) -> bool {
    let in_chain = |l: Local| chain[l.0 as usize];
    let reaches = |p: &Place| in_chain(p.local) && !outside(p);
    match t {
        Terminator::Call {
            callee,
            args,
            destination,
            ..
        } => {
            if reaches(destination)
                && (destination.local == root || !destination.projection.is_empty())
            {
                return true;
            }
            let kind = callee_kind(callee);
            if matches!(kind, CalleeKind::Unknown) {
                return true;
            }
            args.iter().enumerate().any(|(i, a)| match a {
                Operand::Copy(p) if reaches(p) => {
                    call_arg_may_write(body, tcx, callees, callee, &kind, i, p)
                }
                _ => false,
            })
        }
        Terminator::Drop { place, .. } => in_chain(place.local),
        _ => false,
    }
}

/// `true` when `stmt` is one of `holder`'s own accounting calls.
///
/// A guarded aggregate's calls are keyed by the descriptor they carry: one
/// naming a different copy blob accounts for something else. `zero_guarded`
/// joins them because it clears the very words those releases read.
fn stmt_is_rc_op_on(stmt: &Statement, holder: Local, rc: &HolderRc) -> bool {
    let StatementKind::Assign {
        rvalue: Rvalue::CallIntrinsic { name, args },
        ..
    } = &stmt.kind
    else {
        return false;
    };
    if let Some(meta) = &rc.meta
        && matches!(
            *name,
            "gos_rt_aggr_retain_children"
                | "gos_rt_aggr_release_children"
                | "gos_rt_aggr_zero_guarded"
        )
    {
        return rc_walk_local_arg(args) == Some((holder, meta.as_str()));
    }
    (is_rc_retain_name(name) || is_rc_release_name(name)) && rc_arg_names_holder(args, holder)
}

/// `true` when `stmt` reads `holder` in a shape a borrow answers: a
/// projected read, a call argument through a borrowing helper or a user
/// function, or storage bookkeeping. A bare copy into another place, an
/// aggregate capture, or a reference to it needs the holder's own share.
fn stmt_use_is_borrow(stmt: &Statement, holder: Local, is_member: &[bool]) -> bool {
    let bare = |op: &Operand| matches!(op, Operand::Copy(p) if p.local == holder && p.projection.is_empty());
    match &stmt.kind {
        StatementKind::Assign { place, rvalue } => {
            // A bare copy into another member is accounted by that member's
            // own bracket, which this pass removes along with this one.
            if is_member[place.local.0 as usize]
                && place.projection.is_empty()
                && matches!(rvalue, Rvalue::Use(op) if bare(op))
            {
                return true;
            }
            if place.local == holder {
                // A constant written into the holder - the word itself, or a
                // guarded field's zero - is bookkeeping on the copy, never a
                // read of the value it borrows. Ordering is the window walk's
                // question, which counts such a write as a disturbance.
                return matches!(rvalue, Rvalue::Use(Operand::Const(_)));
            }
            match rvalue {
                Rvalue::Use(op) | Rvalue::UnaryOp { operand: op, .. } | Rvalue::Cast { operand: op, .. } => {
                    !bare(op)
                }
                // Comparing a value only reads it.
                Rvalue::BinaryOp {
                    op: BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge,
                    ..
                } => true,
                Rvalue::BinaryOp { lhs, rhs, .. } => !bare(lhs) && !bare(rhs),
                Rvalue::Len(_) => true,
                Rvalue::CallIntrinsic { name, args } => args
                    .iter()
                    .enumerate()
                    .all(|(i, a)| !bare(a) || helper_keeps_no_share(name, i)),
                Rvalue::Aggregate { .. } | Rvalue::Repeat { .. } | Rvalue::Ref { .. } => false,
                Rvalue::StaticLoad(_) => true,
            }
        }
        StatementKind::StorageLive(_) | StatementKind::StorageDead(_) | StatementKind::Nop => true,
        StatementKind::SetDiscriminant { .. }
        | StatementKind::StaticStore { .. }
        | StatementKind::IterSource { .. }
        | StatementKind::IterAdapter { .. }
        | StatementKind::IterNext { .. } => false,
    }
}

fn term_use_is_borrow(t: &Terminator, holder: Local, _is_member: &[bool]) -> bool {
    let bare = |op: &Operand| matches!(op, Operand::Copy(p) if p.local == holder && p.projection.is_empty());
    match t {
        Terminator::Call {
            callee,
            args,
            destination,
            ..
        } => {
            if destination.local == holder || bare(callee) {
                return false;
            }
            let kind = callee_kind(callee);
            args.iter().enumerate().all(|(i, a)| {
                !bare(a)
                    || match kind {
                        CalleeKind::User => true,
                        CalleeKind::Runtime(name) => helper_keeps_no_share(name, i),
                        CalleeKind::Unknown => false,
                    }
            })
        }
        Terminator::SwitchInt { discriminant, .. } => !bare(discriminant),
        Terminator::Assert { cond, msg, .. } => !bare(cond) || msg.operands().any(|op| !bare(op)),
        Terminator::Drop { place, .. } => place.local != holder,
        Terminator::Goto { .. }
        | Terminator::Return
        | Terminator::Unreachable | Terminator::Resume
        | Terminator::Panic { .. } => true,
    }
}

/// A set of locals that only ever name values one local outside the set owns,
/// together with that root and the accounting each member carries.
///
/// A lone holder is the one-member case. Where several locals copy from one
/// another - a walk that rebinds its cursor from a child and back to the root -
/// no single one of them has a definition the others do not feed, so the
/// redundancy argument is made for the set at once.
struct Class {
    members: Vec<Local>,
    is_member: Vec<bool>,
    rcs: Vec<Option<HolderRc>>,
    root: Local,
    chain: Vec<bool>,
    /// See [`same_origin`].
    same_origin: Vec<bool>,
    /// Each local's field path from its alias root, where one is known.
    paths: std::rc::Rc<Vec<Option<Vec<u32>>>>,
}

impl Class {
    fn rc_of(&self, member: Local) -> &HolderRc {
        self.rcs[member.0 as usize]
            .as_ref()
            .expect("a class member carries accounting")
    }

    /// `true` when `stmt` is one of the class's own accounting calls.
    fn owns_rc_op(&self, stmt: &Statement) -> bool {
        self.members
            .iter()
            .any(|&m| stmt_is_rc_op_on(stmt, m, self.rc_of(m)))
    }
}

/// The holder [`holder_window_is_clean`] checks, where it is defined, and the
/// values read through it.
struct HolderWindow<'a> {
    holder: Local,
    def: HolderDef,
    reached: &'a [Local],
}

/// Whether `stmt` gives back the share of a local the class's root was copied
/// from. The root may be a plain copy with no share of its own, so that can be
/// the last one.
fn releases_origin(stmt: &Statement, class: &Class, outside: &dyn Fn(&Place) -> bool) -> bool {
    matches!(&stmt.kind, StatementKind::Assign {
        rvalue: Rvalue::CallIntrinsic { name, args },
        ..
    } if is_rc_release_name(name)
        && args.iter().any(|arg| matches!(arg, Operand::Copy(place)
            if class.same_origin[place.local.0 as usize]
                && !class.is_member[place.local.0 as usize]
                && !outside(place))))
}

/// Whether a `&mut` of a value of type `ty` passes the value's handle rather
/// than the address of its slot: a vector, map, or container handle.
fn mut_ref_is_handle(tcx: &TyCtxt, ty: Ty) -> bool {
    matches!(
        tcx.kind_of(ty),
        TyKind::Vec(_) | TyKind::Slice(_) | TyKind::HashMap { .. }
    ) || tcx.is_container_handle(ty)
}

/// Walks forward from the holder's definition and answers `true` when every
/// read of the holder, or of a value it reached, happens before anything could
/// disturb the structure it borrows from. A bare write of the holder ends the window on that path.
fn holder_window_is_clean(
    body: &Body,
    tcx: &TyCtxt,
    callees: &CalleeParams,
    succs: &[Vec<usize>],
    class: &Class,
    window: &HolderWindow<'_>,
) -> bool {
    let &HolderWindow {
        holder,
        def,
        reached,
    } = window;
    let root = class.root;
    let chain = &class.chain[..];
    let holder_path = class.paths.get(holder.0 as usize).cloned().flatten();
    let outside = |p: &Place| place_outside_holder(&class.paths, holder_path.as_deref(), p);
    let n = body.blocks.len();
    let mut visited = vec![[false; 2]; n];
    // A terminator definition is the last thing in its block, so the window
    // opens in each successor rather than after a statement.
    let mut stack: Vec<(usize, usize, bool)> = match def {
        HolderDef::Stmt(block, index) => vec![(block, index + 1, false)],
        HolderDef::Term(block) => succs[block].iter().map(|&s| (s, 0, false)).collect(),
    };
    if let HolderDef::Term(block) = def {
        for &s in &succs[block] {
            visited[s][0] = true;
        }
    }
    while let Some((b, from, mut dirty)) = stack.pop() {
        let blk = &body.blocks[b];
        let mut ended = false;
        for stmt in &blk.stmts[from..] {
            if class.owns_rc_op(stmt) {
                continue;
            }
            if stmt_writes_bare(stmt, holder) {
                ended = true;
                break;
            }
            // Replacing an owned field can transfer its share beyond this holder's lifetime.
            if let StatementKind::Assign { place, .. } = &stmt.kind
                && place.local == holder
                && !place.projection.is_empty()
                && crate::uniqueness::place_ty(tcx, body, place)
                    .is_some_and(|ty| holder_rc_names(tcx, ty).is_some())
            {
                return false;
            }
            if dirty
                && (stmt_mentions_local(stmt, holder)
                    || reached.iter().any(|&l| stmt_mentions_local(stmt, l)))
            {
                return false;
            }
            if stmt_disturbs_chain(stmt, chain, root, &class.is_member, &outside)
                || matches!(&stmt.kind, StatementKind::Assign { place, .. }
                    if !place.projection.is_empty()
                        && class.same_origin[place.local.0 as usize]
                        && !outside(place))
                || releases_origin(stmt, class, &outside)
            {
                dirty = true;
            }
        }
        if ended {
            continue;
        }
        let t = &blk.terminator;
        if dirty
            && (term_mentions_local(t, holder)
                || reached.iter().any(|&l| term_mentions_local(t, l)))
        {
            return false;
        }
        if term_writes_bare(t, holder) {
            continue;
        }
        // A callee given the holder as `&mut` can replace its owned fields, as
        // the field store above does. A vector, map, or other container handle
        // crosses as the handle itself, which the callee changes in place, so
        // the holder keeps the value it read.
        if let Terminator::Call { callee, args, .. } = t
            && !mut_ref_is_handle(tcx, body.locals[holder.0 as usize].ty)
            && args.iter().enumerate().any(|(i, arg)| {
                matches!(arg, Operand::Copy(p)
                    if p.local == holder
                        && p.projection.is_empty()
                        && callees.takes_mut(callee, i))
            })
        {
            return false;
        }
        if term_disturbs_chain(body, tcx, callees, t, chain, root, &outside)
            || term_disturbs_chain(body, tcx, callees, t, &class.same_origin, root, &outside)
        {
            dirty = true;
        }
        for &s in &succs[b] {
            if !visited[s][usize::from(dirty)] {
                visited[s][usize::from(dirty)] = true;
                stack.push((s, 0, dirty));
            }
        }
    }
    true
}

/// Where a holder's one non-constant definition sits.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HolderDef {
    /// Statement `.1` of block `.0`.
    Stmt(usize, usize),
    /// The terminator of block `.0`, whose destination is the holder.
    Term(usize),
}

/// Where a holder is defined and how many accounting calls it carries.
struct HolderUses {
    defs: Vec<HolderDef>,
    retains: usize,
    releases: usize,
}

/// What one statement is, for a holder: an accounting call it carries, a
/// definition of it, or neither.
enum HolderStmt {
    Retain,
    Release,
    /// An accounting call of the holder's family that mints nothing.
    Bookkeeping,
    Define,
    Other,
    /// A shape that disqualifies the holder outright.
    Reject,
}

/// Classifies one statement against `holder`.
fn classify_holder_stmt(
    stmt: &Statement,
    holder: Local,
    rc: &HolderRc,
    feeds_holder: &impl Fn(Local) -> bool,
) -> HolderStmt {
    let StatementKind::Assign { place, rvalue } = &stmt.kind else {
        return HolderStmt::Other;
    };
    let names_holder = place.local == holder && place.projection.is_empty();
    match rvalue {
        Rvalue::CallIntrinsic { name, args } => {
            if matches!(
                *name,
                "gos_rt_aggr_retain_children"
                    | "gos_rt_aggr_release_children"
                    | "gos_rt_aggr_zero_guarded"
            ) {
                let Some((local, carried)) = rc_walk_local_arg(args) else {
                    return HolderStmt::Other;
                };
                if local != holder {
                    return HolderStmt::Other;
                }
                // A walk over this local under another descriptor is not this
                // holder's accounting, and pairing across two blobs would
                // unbalance both.
                if rc.meta.as_deref() != Some(carried) {
                    return HolderStmt::Reject;
                }
                return match *name {
                    "gos_rt_aggr_retain_children" => HolderStmt::Retain,
                    "gos_rt_aggr_release_children" => HolderStmt::Release,
                    _ => HolderStmt::Bookkeeping,
                };
            }
            // A payload read out of a carrier the class borrows from is a
            // definition: the words stay the carrier's.
            if names_holder && extracts_carrier_payload(name) {
                return if rc_bare_local_arg(args).is_some_and(feeds_holder) {
                    HolderStmt::Define
                } else {
                    HolderStmt::Reject
                };
            }
            if rc_arg_names_holder(args, holder) {
                if rc.retains.contains(name) {
                    return HolderStmt::Retain;
                }
                if rc.releases.contains(name) {
                    return HolderStmt::Release;
                }
            }
            HolderStmt::Other
        }
        Rvalue::Use(Operand::Copy(src)) if names_holder => {
            if feeds_holder(src.local) {
                HolderStmt::Define
            } else {
                HolderStmt::Reject
            }
        }
        _ => HolderStmt::Other,
    }
}

/// The uncounted references to a holder's node, and the values read through
/// them.
/// Reading a field of a `Frozen` value goes through a reference local, so that
/// local is another name for the holder.
#[derive(Default)]
struct HolderViews {
    /// The references themselves.
    refs: Vec<Local>,
    /// The references, and every value read out of the holder or through one of
    /// them that adds no reference.
    reached: Vec<Local>,
}

impl HolderViews {
    /// The views of `holder`, or `None` if one is copied, captured, stored, or
    /// reassigned.
    fn of(
        body: &Body,
        tcx: &TyCtxt,
        mentions: &Mentions,
        holder: Local,
        is_member: &[bool],
    ) -> Option<Self> {
        let mut views = Self::default();
        for &(bi, at) in mentions.of_local(holder) {
            let Some(stmt) = at.and_then(|si| body.blocks[bi].stmts.get(si)) else {
                continue;
            };
            if let Some(view) = Self::taken_by(body, tcx, stmt, holder) {
                views.refs.push(view);
            }
        }
        for &view in &views.refs {
            let mut taken = 0;
            for &(bi, at) in mentions.of_local(view) {
                let block = &body.blocks[bi];
                let borrows = match at {
                    Some(si) if Self::taken_by(body, tcx, &block.stmts[si], holder) == Some(view) => {
                        taken += 1;
                        true
                    }
                    Some(si) => stmt_use_is_borrow(&block.stmts[si], view, is_member),
                    None => term_use_is_borrow(&block.terminator, view, is_member),
                };
                if !borrows {
                    return None;
                }
            }
            if taken != 1 {
                return None;
            }
        }
        // What is read out of the holder without adding a reference lives as
        // long as the holder's value does, and so does what is read out of it.
        let mut pending = vec![holder];
        pending.extend(&views.refs);
        views.reached.clone_from(&views.refs);
        while let Some(from) = pending.pop() {
            for &(bi, at) in mentions.of_local(from) {
                let block = &body.blocks[bi];
                let read = match at {
                    Some(si) => Self::read_from(&block.stmts[si], from),
                    None => Self::unwrapped_from(&block.terminator, from),
                };
                if let Some(read) = read
                    && read != from
                    && !is_member[read.0 as usize]
                    && !views.reached.contains(&read)
                    && !tcx.is_plain_data(body.locals[read.0 as usize].ty)
                    && (views.refs.contains(&from) || !Self::is_counted(body, mentions, read))
                {
                    views.reached.push(read);
                    pending.push(read);
                }
            }
        }
        Some(views)
    }

    /// The local `stmt` fills with the value of `from`, or with a part or
    /// the payload of it.
    fn read_from(stmt: &Statement, from: Local) -> Option<Local> {
        let StatementKind::Assign { place, rvalue } = &stmt.kind else {
            return None;
        };
        let reads = match rvalue {
            Rvalue::Use(Operand::Copy(src)) => src.local == from,
            Rvalue::CallIntrinsic { name, args } => {
                extracts_carrier_payload(name) && rc_bare_local_arg(args) == Some(from)
            }
            _ => false,
        };
        (reads && place.projection.is_empty()).then_some(place.local)
    }

    /// The local the call `term` fills with the payload of `from`.
    fn unwrapped_from(term: &Terminator, from: Local) -> Option<Local> {
        match term {
            Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                args,
                destination,
                ..
            } if extracts_carrier_payload(name)
                && destination.projection.is_empty()
                && rc_bare_local_arg(args) == Some(from) =>
            {
                Some(destination.local)
            }
            _ => None,
        }
    }

    /// Whether `local` adds a reference to its value.
    fn is_counted(body: &Body, mentions: &Mentions, local: Local) -> bool {
        mentions.of_local(local).iter().any(|&(bi, at)| {
            at.is_some_and(|si| {
                matches!(&body.blocks[bi].stmts[si].kind, StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name, args }, ..
                } if is_rc_retain_name(name)
                    && matches!(args.first(), Some(Operand::Copy(p)) if p.local == local))
            })
        })
    }

    /// The local that `stmt` makes a reference to `holder`'s node.
    fn taken_by(body: &Body, tcx: &TyCtxt, stmt: &Statement, holder: Local) -> Option<Local> {
        let payload = tcx.frozen_payload(body.locals[holder.0 as usize].ty)?;
        let StatementKind::Assign {
            place,
            rvalue: Rvalue::Use(Operand::Copy(src)),
        } = &stmt.kind
        else {
            return None;
        };
        let taken = place.projection.is_empty()
            && src.projection.is_empty()
            && src.local == holder
            && place.local.0 > body.arity
            && match tcx.kind_of(body.locals[place.local.0 as usize].ty) {
                // A non-aggregate payload is wrapped in a tuple.
                TyKind::Ref { inner, .. } => {
                    *inner == payload
                        || matches!(tcx.kind_of(*inner), TyKind::Tuple(of) if *of == [payload])
                }
                _ => false,
            };
        taken.then_some(place.local)
    }
}

/// Classifies every mention of `holder`: its definitions out of the class or
/// its root, its retains and releases, and reads that are borrows. `None` when
/// any mention is of another shape.
fn classify_holder_uses(
    body: &Body,
    mentions: &Mentions,
    holder: Local,
    rc: &HolderRc,
    is_member: &[bool],
    chain: &[bool],
    views: &HolderViews,
) -> Option<HolderUses> {
    let mut defs = Vec::new();
    let mut retains = 0usize;
    let mut releases = 0usize;
    // A definition may name another member of the class, the local the class
    // borrows from, or any view of that local's value; nothing else.
    let feeds_holder = |src: Local| is_member[src.0 as usize] || chain[src.0 as usize];
    // Every statement this classifies names the holder, so only those are read.
    for &(bi, at) in mentions.of_local(holder) {
        let block = &body.blocks[bi];
        if let Some(si) = at {
            let stmt = &block.stmts[si];
            match classify_holder_stmt(stmt, holder, rc, &feeds_holder) {
                HolderStmt::Reject => return None,
                HolderStmt::Retain => retains += 1,
                HolderStmt::Release => releases += 1,
                HolderStmt::Bookkeeping => {}
                HolderStmt::Define => defs.push(HolderDef::Stmt(bi, si)),
                HolderStmt::Other => {
                    let takes_view = matches!(&stmt.kind, StatementKind::Assign { place, .. }
                        if place.projection.is_empty() && views.refs.contains(&place.local));
                    if stmt_mentions_local(stmt, holder)
                        && !takes_view
                        && !stmt_use_is_borrow(stmt, holder, is_member)
                    {
                        return None;
                    }
                }
            }
            continue;
        }
        let t = &block.terminator;
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            destination,
            ..
        } = t
            && destination.local == holder
            && destination.projection.is_empty()
            && extracts_carrier_payload(name)
        {
            if !rc_bare_local_arg(args).is_some_and(&feeds_holder) {
                return None;
            }
            defs.push(HolderDef::Term(bi));
            continue;
        }
        if term_mentions_local(t, holder) && !term_use_is_borrow(t, holder, is_member) {
            return None;
        }
    }
    if defs.is_empty() {
        return None;
    }
    Some(HolderUses {
        defs,
        retains,
        releases,
    })
}

/// The guarded-walk call a statement makes on a bare local, as
/// `(name, local, meta)`.
fn guarded_walk_call(stmt: &Statement) -> Option<(&str, Local, &str)> {
    let StatementKind::Assign {
        rvalue: Rvalue::CallIntrinsic { name, args },
        ..
    } = &stmt.kind
    else {
        return None;
    };
    if !matches!(
        *name,
        "gos_rt_aggr_retain_children" | "gos_rt_aggr_release_children" | "gos_rt_aggr_zero_guarded"
    ) {
        return None;
    }
    let (local, meta) = rc_walk_local_arg(args)?;
    Some((name, local, meta))
}

/// The index of the next statement that is not a `Nop`.
fn next_live_stmt(stmts: &[Statement], from: usize) -> Option<usize> {
    (from..stmts.len()).find(|&i| !matches!(stmts[i].kind, StatementKind::Nop))
}

/// Whether the source of a move still holds children anything reads after
/// `at`.
///
/// A release of the source is what the move gives up; anything that reads its
/// slots for their children afterwards would then read words the destination
/// now owns. A guarded zero settles them: every later walk over the source is
/// a no-op on zeroed words, and a redefinition ends the question.
fn source_is_settled_after(
    body: &Body,
    succs: &[Vec<usize>],
    at: (usize, usize),
    source: Local,
    meta: &str,
) -> bool {
    let n = body.blocks.len();
    let mut visited = vec![[false; 2]; n];
    let mut stack = vec![(at.0, at.1 + 1, false)];
    while let Some((b, from, mut zeroed)) = stack.pop() {
        let blk = &body.blocks[b];
        let mut ended = false;
        for stmt in &blk.stmts[from..] {
            match guarded_walk_call(stmt) {
                Some(("gos_rt_aggr_zero_guarded", local, carried))
                    if local == source && carried == meta =>
                {
                    zeroed = true;
                    continue;
                }
                Some(("gos_rt_aggr_release_children", local, carried))
                    if local == source && carried == meta =>
                {
                    // Only a walk the zero has already emptied may follow.
                    if !zeroed {
                        return false;
                    }
                    continue;
                }
                _ => {}
            }
            if stmt_writes_bare(stmt, source) {
                ended = true;
                break;
            }
            if stmt_mentions_local(stmt, source) {
                return false;
            }
        }
        if ended {
            continue;
        }
        let t = &blk.terminator;
        if term_writes_bare(t, source) {
            continue;
        }
        if term_mentions_local(t, source) {
            return false;
        }
        for &s in &succs[b] {
            if !visited[s][usize::from(zeroed)] {
                visited[s][usize::from(zeroed)] = true;
                stack.push((s, 0, zeroed));
            }
        }
    }
    true
}

/// The operand locals of an `Aggregate` rvalue, or `None` when any operand is
/// something other than a bare local or a constant.
fn aggregate_operand_locals(rvalue: &Rvalue) -> Option<Vec<Local>> {
    let Rvalue::Aggregate { operands, .. } = rvalue else {
        return None;
    };
    let mut out = Vec::new();
    for operand in operands {
        match operand {
            Operand::Const(_) => {}
            Operand::Copy(place) if place.projection.is_empty() => out.push(place.local),
            _ => return None,
        }
    }
    Some(out)
}

/// Where the share an operand handed to an aggregate is given back, or `None`
/// when the operand is read again, is written again, or reaches a return with
/// its share still in hand.
///
/// On every path out of the aggregate the operand's own accounting has to end
/// at exactly one release, with nothing reading its children on the way and
/// nothing touching it afterwards. That is what makes the aggregate's retain
/// and those releases one share moving between two holders.
fn operand_share_moves_out(
    body: &Body,
    succs: &[Vec<usize>],
    at: (usize, usize),
    operand: Local,
    rc: &HolderRc,
) -> Option<Vec<(usize, usize)>> {
    let is_release = |stmt: &Statement| -> bool {
        let StatementKind::Assign {
            rvalue: Rvalue::CallIntrinsic { name, args },
            ..
        } = &stmt.kind
        else {
            return false;
        };
        if !rc.releases.contains(name) {
            return false;
        }
        match &rc.meta {
            Some(meta) => rc_walk_local_arg(args) == Some((operand, meta.as_str())),
            None => rc_arg_names_holder(args, operand),
        }
    };
    let mut sites = Vec::new();
    let mut visited = vec![[false; 2]; body.blocks.len()];
    let mut stack = vec![(at.0, at.1 + 1, false)];
    while let Some((b, from, mut found)) = stack.pop() {
        let blk = &body.blocks[b];
        let mut ended = false;
        for (si, stmt) in blk.stmts.iter().enumerate().skip(from) {
            if !found && is_release(stmt) {
                if !sites.contains(&(b, si)) {
                    sites.push((b, si));
                }
                found = true;
                continue;
            }
            if stmt_writes_bare(stmt, operand) {
                if !found {
                    return None;
                }
                ended = true;
                break;
            }
            if stmt_mentions_local(stmt, operand) {
                return None;
            }
        }
        if ended {
            continue;
        }
        let t = &blk.terminator;
        if term_writes_bare(t, operand) {
            if !found {
                return None;
            }
            continue;
        }
        if term_mentions_local(t, operand) {
            return None;
        }
        if succs[b].is_empty() {
            if !found {
                return None;
            }
            continue;
        }
        for &s in &succs[b] {
            if !visited[s][usize::from(found)] {
                visited[s][usize::from(found)] = true;
                stack.push((s, 0, found));
            }
        }
    }
    (!sites.is_empty()).then_some(sites)
}

/// The counting sibling of a materialising runtime call: same answer when all
/// the caller wanted was how many, without building any of them.
fn counting_sibling(name: &str) -> Option<&'static str> {
    match name {
        "gos_rt_regex_find_all" => Some("gos_rt_regex_count"),
        _ => None,
    }
}

/// Rewrites a materialising call whose one reader is `len()` into the call
/// that answers the count.
///
/// Building a sequence to ask how long it is allocates one element per match
/// and frees them again. Where the sequence local is read exactly once, by
/// `gos_rt_vec_len`, and otherwise only freed, the counting sibling answers
/// the same number without any of that.
pub(crate) fn reduce_materialised_counts(body: &mut Body) {
    let n_locals = body.locals.len();
    if n_locals == 0 {
        return;
    }
    // Per local: the one materialising definition, the one length read, the
    // frees, and whether anything else mentions it.
    let mut definition: Vec<Option<(usize, usize)>> = vec![None; n_locals];
    let mut length_read: Vec<Option<(usize, usize)>> = vec![None; n_locals];
    let mut frees: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n_locals];
    let mut disqualified = vec![false; n_locals];
    let mut mentions = vec![0usize; n_locals];
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                for local in stmt_mentioned_locals(stmt) {
                    if let Some(flag) = disqualified.get_mut(local.0 as usize) {
                        *flag = true;
                    }
                }
                continue;
            };
            if let Rvalue::CallIntrinsic { name, args } = rvalue {
                if counting_sibling(name).is_some() && place.projection.is_empty() {
                    if definition[place.local.0 as usize]
                        .replace((bi, si))
                        .is_some()
                    {
                        disqualified[place.local.0 as usize] = true;
                    }
                } else if *name == "gos_rt_vec_len"
                    && let Some(read) = rc_bare_local_arg(args)
                {
                    mentions[read.0 as usize] += 1;
                    if length_read[read.0 as usize].replace((bi, si)).is_some() {
                        disqualified[read.0 as usize] = true;
                    }
                    continue;
                } else if *name == "gos_rt_vec_free"
                    && let Some(freed) = rc_bare_local_arg(args)
                {
                    frees[freed.0 as usize].push((bi, si));
                    continue;
                }
            }
            for local in stmt_mentioned_locals(stmt) {
                if local != place.local
                    && let Some(count) = mentions.get_mut(local.0 as usize)
                {
                    *count += 1;
                }
            }
        }
        for local in term_mentioned_locals(&block.terminator) {
            if let Some(flag) = disqualified.get_mut(local.0 as usize) {
                *flag = true;
            }
        }
    }
    for (local, blocked) in disqualified.iter().enumerate() {
        if *blocked || mentions[local] != 1 {
            continue;
        }
        let (Some((dbi, dsi)), Some((lbi, lsi))) = (definition[local], length_read[local]) else {
            continue;
        };
        let StatementKind::Assign {
            rvalue: Rvalue::CallIntrinsic { name, args },
            ..
        } = &body.blocks[dbi].stmts[dsi].kind
        else {
            continue;
        };
        let Some(counting) = counting_sibling(name) else {
            continue;
        };
        let args = args.clone();
        // The count lands where the length read did, so every reader of the
        // length sees the same value from the same place.
        let StatementKind::Assign { place, .. } = body.blocks[lbi].stmts[lsi].kind.clone() else {
            continue;
        };
        body.blocks[lbi].stmts[lsi].kind = StatementKind::Assign {
            place,
            rvalue: Rvalue::CallIntrinsic {
                name: counting,
                args,
            },
        };
        body.blocks[dbi].stmts[dsi].kind = StatementKind::Nop;
        for (fbi, fsi) in &frees[local] {
            body.blocks[*fbi].stmts[*fsi].kind = StatementKind::Nop;
        }
    }
}

/// Whether a structural box meta names exactly the carrier-blob children a
/// guarded copy-blob meta walks, so a share moving between a holder of one and
/// a holder of the other is every share either accounts for.
fn structural_children_are_guarded_blobs(structural: &[i64], guarded: &[i64]) -> bool {
    use gossamer_abi::rc::{
        RC_CHILD_KIND_SHIFT, RC_KIND_STRUCT, RC_KIND_STRUCT_GUARDED, rc_child_blob_kind, rc_kind,
    };
    let [kind, variants, _, count, entries @ ..] = structural else {
        return false;
    };
    let [guarded_kind, pairs, triples @ ..] = guarded else {
        return false;
    };
    if rc_kind(*kind) != RC_KIND_STRUCT
        || *variants != 1
        || rc_kind(*guarded_kind) != RC_KIND_STRUCT_GUARDED
        || usize::try_from(*count).ok() != Some(entries.len())
        || usize::try_from(*pairs).ok().map(|n| n * 3) != Some(triples.len())
    {
        return false;
    }
    let mut named: Vec<i64> = entries.to_vec();
    let mut walked: Vec<i64> = triples
        .chunks_exact(3)
        .map(|triple| (rc_child_blob_kind(triple[0]) << RC_CHILD_KIND_SHIFT) | triple[2])
        .collect();
    named.sort_unstable();
    walked.sort_unstable();
    named == walked
}

/// Hands an `Option` / `Result` carrier the share its payload was holding.
///
/// Boxing a guarded aggregate into a carrier copies its words and gives the
/// box a share of every child those words name; the walk that follows gives
/// the source's back. Where the source is settled straight after, the two are
/// one share moving into the box, which the owning constructor takes without
/// minting.
fn move_payload_shares_into_carriers(body: &mut Body, tcx: &TyCtxt) {
    let succs: Vec<Vec<usize>> = body
        .blocks
        .iter()
        .map(|b| successor_indices(&b.terminator))
        .collect();
    let share = crate::ownership::ShareFacts::compute(body);
    let mut moves: Vec<(usize, usize, usize)> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            let StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { name, args },
                ..
            } = &stmt.kind
            else {
                continue;
            };
            if *name != "gos_rt_result_new" || args.len() != 2 {
                continue;
            }
            let Some(Operand::Copy(payload)) = args.get(1) else {
                continue;
            };
            if !payload.projection.is_empty() {
                continue;
            }
            let source = payload.local;
            if share.is_goroutine_shared(source) || body.locals[source.0 as usize].region {
                continue;
            }
            let ty = body.locals[source.0 as usize].ty;
            let Some(rc) = holder_rc_names(tcx, ty) else {
                continue;
            };
            let Some(meta) = rc.meta.clone() else {
                continue;
            };
            // A box owning its payload's children under the structural meta
            // takes a share of every child it names. The source's guarded walk
            // gives up the same shares only when those children are exactly the
            // carrier blobs the walk releases.
            if let Some(structural) = tcx.rc_meta(&format!("gos_rc_meta_boxaggr_{}", ty.as_u32()))
                && !tcx
                    .rc_meta(&meta)
                    .is_some_and(|guarded| structural_children_are_guarded_blobs(structural, guarded))
            {
                continue;
            }
            let Some(ri) = next_live_stmt(&block.stmts, si + 1) else {
                continue;
            };
            let Some(("gos_rt_aggr_release_children", released, carried)) =
                guarded_walk_call(&block.stmts[ri])
            else {
                continue;
            };
            if released != source || carried != meta {
                continue;
            }
            if !source_is_settled_after(body, &succs, (bi, ri), source, &meta) {
                continue;
            }
            moves.push((bi, si, ri));
        }
    }
    for (bi, si, ri) in moves {
        if let StatementKind::Assign {
            rvalue: Rvalue::CallIntrinsic { name, .. },
            ..
        } = &mut body.blocks[bi].stmts[si].kind
        {
            *name = "gos_rt_result_new_owned";
        }
        body.blocks[bi].stmts[ri].kind = StatementKind::Nop;
    }
}

/// Cancels the accounting a whole-aggregate move leaves behind.
///
/// `dst = src` copies the words, so both slots name the same children while
/// the source is still live. The pair the drop schedule emits around such a
/// copy - a walk that gives the destination a share and a walk that gives the
/// source's back - moves one share between two holders that hold it at once,
/// which is what the destination inherits when neither runs. The children keep
/// the count the source already had, so nothing outside the pair sees a
/// different number.
pub(crate) fn elide_moved_aggregate_shares(body: &mut Body, tcx: &TyCtxt) {
    let succs: Vec<Vec<usize>> = body
        .blocks
        .iter()
        .map(|b| successor_indices(&b.terminator))
        .collect();
    let mut cancelled: Vec<(usize, usize)> = Vec::new();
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
            let (dst, source) = (place.local, src.local);
            if dst == source {
                continue;
            }
            let Some(ri) = next_live_stmt(&block.stmts, si + 1) else {
                continue;
            };
            let Some(("gos_rt_aggr_retain_children", retained, meta)) =
                guarded_walk_call(&block.stmts[ri])
            else {
                continue;
            };
            if retained != dst {
                continue;
            }
            let Some(ji) = next_live_stmt(&block.stmts, ri + 1) else {
                continue;
            };
            let Some(("gos_rt_aggr_release_children", released, released_meta)) =
                guarded_walk_call(&block.stmts[ji])
            else {
                continue;
            };
            if released != source || released_meta != meta {
                continue;
            }
            if !source_is_settled_after(body, &succs, (bi, ji), source, meta) {
                continue;
            }
            cancelled.push((bi, ri));
            cancelled.push((bi, ji));
        }
    }
    for (bi, si) in cancelled {
        body.blocks[bi].stmts[si].kind = StatementKind::Nop;
    }
    elide_shares_moved_into_aggregates(body, tcx);
    move_payload_shares_into_carriers(body, tcx);
}

/// Cancels the share an aggregate constructor mints for children its operands
/// were already holding.
///
/// `dst = Aggregate{ .. }` writes each operand's words into the new value, and
/// the walk that follows gives the new value a share of every guarded child
/// those words name. Where each such operand then gives its own share back
/// with nothing reading it in between, the two are one share moving from the
/// operand's slot into the aggregate's, which is what the aggregate holds when
/// neither is booked.
fn elide_shares_moved_into_aggregates(body: &mut Body, tcx: &TyCtxt) {
    let succs: Vec<Vec<usize>> = body
        .blocks
        .iter()
        .map(|b| successor_indices(&b.terminator))
        .collect();
    let share = crate::ownership::ShareFacts::compute(body);
    let mut cancelled: Vec<(usize, usize)> = Vec::new();
    for bi in 0..body.blocks.len() {
        for si in 0..body.blocks[bi].stmts.len() {
            let StatementKind::Assign { place, rvalue } = &body.blocks[bi].stmts[si].kind else {
                continue;
            };
            if !place.projection.is_empty() {
                continue;
            }
            let destination = place.local;
            let Some(operands) = aggregate_operand_locals(rvalue) else {
                continue;
            };
            let Some(ri) = next_live_stmt(&body.blocks[bi].stmts, si + 1) else {
                continue;
            };
            let Some(("gos_rt_aggr_retain_children", retained, _)) =
                guarded_walk_call(&body.blocks[bi].stmts[ri])
            else {
                continue;
            };
            if retained != destination {
                continue;
            }
            // Only the operands whose own words the walk reaches carry a share
            // for it to mint; a scalar or a container field is booked
            // elsewhere and is left alone.
            let mut guarded: Vec<(Local, HolderRc)> = Vec::new();
            let mut usable = true;
            for &operand in &operands {
                let ty = body.locals[operand.0 as usize].ty;
                let Some(rc) = holder_rc_names(tcx, ty) else {
                    continue;
                };
                if rc.meta.is_none() && !is_guarded_option(tcx, ty) {
                    continue;
                }
                if guarded.iter().any(|(seen, _)| *seen == operand)
                    || share.is_goroutine_shared(operand)
                    || body.locals[operand.0 as usize].region
                {
                    usable = false;
                    break;
                }
                guarded.push((operand, rc));
            }
            if !usable || guarded.is_empty() {
                continue;
            }
            let mut sites = vec![(bi, ri)];
            for (operand, rc) in &guarded {
                if let Some(found) = operand_share_moves_out(body, &succs, (bi, ri), *operand, rc)
                {
                    sites.extend(found);
                } else {
                    usable = false;
                    break;
                }
            }
            if usable {
                cancelled.extend(sites);
            }
        }
    }
    for (bi, si) in cancelled {
        body.blocks[bi].stmts[si].kind = StatementKind::Nop;
    }
}


/// Turns the share a heap store takes of a counted local into a move when the
/// local's own share is given back and nothing else reads it.
///
/// `gos_store(node, off, x)` followed by `retain(x)` books a second share for
/// the node while `x` keeps its own until a later release. Where every path
/// from the retain reaches a release of `x` and mentions `x` in no other way,
/// the two are one share changing holders. Zeroing `x` in place of the retain
/// hands the node that share and leaves every later release of `x` reading a
/// null word, which the zeroed-word analysis then removes. A release that
/// lands on a still-live count is what buffers an object for the cycle
/// collector, so a construction that pairs the two would feed it every node.
///
/// The zero is written where the retain stood, so no path reaches a release of
/// `x` still holding its share, including a release in a block other paths
/// also reach. `x` must be a local of this body that owns a share: a
/// parameter is lent, a region local is a view, and a goroutine-shared value
/// is counted under the atomic protocol.
pub(crate) fn move_stored_rc_shares(body: &mut Body, tcx: &TyCtxt) {
    let n_locals = body.locals.len();
    let arity = body.arity as usize;
    let succs: Vec<Vec<usize>> = body
        .blocks
        .iter()
        .map(|b| successor_indices(&b.terminator))
        .collect();
    let share = crate::ownership::ShareFacts::compute(body);
    let release = HolderRc {
        retains: &["gos_rt_rc_retain"],
        releases: &["gos_rt_rc_release"],
        meta: None,
    };
    let mut moves: Vec<(usize, usize, Local)> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        for (ri, stmt) in block.stmts.iter().enumerate() {
            let StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { name: "gos_rt_rc_retain", args },
                ..
            } = &stmt.kind
            else {
                continue;
            };
            let Some(x) = rc_bare_local_arg(args) else {
                continue;
            };
            let i = x.0 as usize;
            if i <= arity
                || i >= n_locals
                || body.locals[i].region
                || !matches!(tcx.kind_of(body.locals[i].ty), TyKind::Adt { .. })
                || !tcx.is_rc_managed(body.locals[i].ty)
                || share.is_goroutine_shared(x)
            {
                continue;
            }
            let Some(si) = (0..ri)
                .rev()
                .find(|&k| !matches!(block.stmts[k].kind, StatementKind::Nop))
            else {
                continue;
            };
            let stored = matches!(
                &block.stmts[si].kind,
                StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name: "gos_store", args },
                    ..
                } if matches!(args.as_slice(), [holder, _, Operand::Copy(v)]
                    if v.projection.is_empty() && v.local == x
                        && !operand_mentions_local(holder, x))
            );
            if !stored {
                continue;
            }
            if operand_share_moves_out(body, &succs, (bi, ri), x, &release).is_some() {
                moves.push((bi, ri, x));
            }
        }
    }
    for (bi, ri, x) in moves {
        body.blocks[bi].stmts[ri].kind = StatementKind::Assign {
            place: Place::local(x),
            rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
        };
    }
}

/// Which accounting a zeroed-word analysis follows.
#[derive(Clone, Copy)]
enum ZeroedWords {
    /// A guarded aggregate, zeroed by `gos_rt_aggr_zero_guarded` and walked by
    /// the `gos_rt_aggr_*_children` calls.
    Guarded,
    /// An `Option` / `Result` holder, zeroed by the whole-local zero store the
    /// lowering puts at entry (both carrier words) and read by the
    /// `gos_rt_option_slot_*` calls, which act only on a copy-blob payload.
    OptionSlot,
    /// A counted pointer local, zeroed by a whole-local zero store at entry or
    /// where its share moved to another holder, and released by
    /// `gos_rt_rc_release`, `gos_rt_vec_free`, or a `String` free, which do
    /// nothing with a null pointer.
    Counted,
    /// A `Result` / `Option` carrier holding no payload: the `Err` with a null
    /// payload word the lowering stores at entry and after a move, or the zero
    /// carrier. The carrier payload helpers act only on a non-null payload word.
    EmptyCarrier,
}

impl ZeroedWords {
    /// The local `stmt` zeroes under this analysis.
    fn zero_of(self, stmt: &Statement) -> Option<Local> {
        match self {
            Self::Guarded => match guarded_walk_call(stmt) {
                Some(("gos_rt_aggr_zero_guarded", local, _)) => Some(local),
                _ => None,
            },
            Self::OptionSlot | Self::Counted => match &stmt.kind {
                StatementKind::Assign {
                    place,
                    rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                } if place.projection.is_empty() => Some(place.local),
                _ => None,
            },
            Self::EmptyCarrier => match &stmt.kind {
                StatementKind::Assign { place, rvalue } if place.projection.is_empty() => {
                    let empty = match rvalue {
                        Rvalue::Use(Operand::Const(ConstValue::Int(0))) => true,
                        Rvalue::CallIntrinsic {
                            name: "gos_rt_result_new",
                            args,
                        } => matches!(
                            args.as_slice(),
                            [Operand::Const(ConstValue::Int(_)), Operand::Const(ConstValue::Int(0))]
                        ),
                        _ => false,
                    };
                    empty.then_some(place.local)
                }
                _ => None,
            },
        }
    }

    /// The accounting call `stmt` makes on a local's words, as `(name, local)`.
    /// Such a call reads the words and leaves them as it found them.
    fn accounting_of(self, stmt: &Statement) -> Option<(&str, Local)> {
        match self {
            Self::Guarded => guarded_walk_call(stmt).map(|(name, local, _)| (name, local)),
            Self::OptionSlot => {
                let StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name, args },
                    ..
                } = &stmt.kind
                else {
                    return None;
                };
                if !matches!(*name, "gos_rt_option_slot_release" | "gos_rt_option_slot_retain") {
                    return None;
                }
                Some((name, rc_bare_local_arg(args)?))
            }
            Self::Counted => {
                let StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name, args },
                    ..
                } = &stmt.kind
                else {
                    return None;
                };
                if !matches!(
                    *name,
                    "gos_rt_rc_release"
                        | "gos_rt_rc_retain"
                        | "gos_rt_vec_free"
                        | "gos_rt_str_free"
                        | "gos_rt_str_free_typed"
                ) {
                    return None;
                }
                Some((name, rc_bare_local_arg(args)?))
            }
            Self::EmptyCarrier => {
                let StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name, args },
                    ..
                } = &stmt.kind
                else {
                    return None;
                };
                if !matches!(
                    *name,
                    "gos_rt_result_payload_release"
                        | "gos_rt_result_ok_payload_release"
                        | "gos_rt_result_payload_retain"
                ) {
                    return None;
                }
                match args.first() {
                    Some(Operand::Copy(p)) if p.projection.is_empty() => Some((name, p.local)),
                    _ => None,
                }
            }
        }
    }

    /// Whether `name` does nothing when the words it reads are zero.
    fn is_inert_on_zero(self, name: &str) -> bool {
        match self {
            Self::Guarded => name == "gos_rt_aggr_release_children",
            Self::OptionSlot => {
                matches!(name, "gos_rt_option_slot_release" | "gos_rt_option_slot_retain")
            }
            Self::Counted => matches!(
                name,
                "gos_rt_rc_release"
                    | "gos_rt_rc_retain"
                    | "gos_rt_vec_free"
                    | "gos_rt_str_free"
                    | "gos_rt_str_free_typed"
            ),
            Self::EmptyCarrier => matches!(
                name,
                "gos_rt_result_payload_release"
                    | "gos_rt_result_ok_payload_release"
                    | "gos_rt_result_payload_retain"
            ),
        }
    }
}

/// Removes the accounting calls that read words already known to be zero, and
/// the guarded zeros whose words nothing reads.
///
/// The lowering brackets each guarded local with a zero at entry so the
/// release standing before its first assignment walks nothing, and with a zero
/// after a move so every later release walks nothing either. An option holder
/// gets the same entry zero, and the release before its first assignment reads
/// the zero payload word the same way. Where the analysis can see that a call
/// stands on zeroed words the call does nothing, and where every reader of a
/// guarded zero has gone the zero itself writes words no one reads.
pub(crate) fn elide_settled_guarded_walks(body: &mut Body) {
    let n_blocks = body.blocks.len();
    let n_locals = body.locals.len();
    if n_blocks == 0 || n_locals == 0 {
        return;
    }
    let succs: Vec<Vec<usize>> = body
        .blocks
        .iter()
        .map(|b| successor_indices(&b.terminator))
        .collect();

    for kind in [
        ZeroedWords::Guarded,
        ZeroedWords::OptionSlot,
        ZeroedWords::Counted,
        ZeroedWords::EmptyCarrier,
    ] {
        let Some(zeroed) = ZeroedLocals::of(body, kind) else {
            continue;
        };
        let entry_state = zeroed_entry_states(body, &succs, kind, &zeroed);
        let mut dead: Vec<(usize, usize)> = Vec::new();
        for (b, block) in body.blocks.iter().enumerate() {
            let mut state = entry_state[b].clone();
            for (si, stmt) in block.stmts.iter().enumerate() {
                if let Some((name, local)) = kind.accounting_of(stmt)
                    && kind.is_inert_on_zero(name)
                    && zeroed.slot(local).is_some_and(|slot| state[slot])
                {
                    dead.push((b, si));
                }
                zeroed_state_after(stmt, &mut state, kind, &zeroed);
            }
        }
        for &(b, si) in &dead {
            body.blocks[b].stmts[si].kind = StatementKind::Nop;
        }
    }

    // A zero whose words nothing reads before the local is written again.
    let mut dead_zeros: Vec<(usize, usize)> = Vec::new();
    for b in 0..body.blocks.len() {
        for si in 0..body.blocks[b].stmts.len() {
            let Some(("gos_rt_aggr_zero_guarded", local, _)) =
                guarded_walk_call(&body.blocks[b].stmts[si])
            else {
                continue;
            };
            if zeroed_words_are_unread(body, &succs, (b, si), local) {
                dead_zeros.push((b, si));
            }
        }
    }
    for (b, si) in dead_zeros {
        body.blocks[b].stmts[si].kind = StatementKind::Nop;
    }
}

/// The locals some statement of a body zeroes for one [`ZeroedWords`] kind,
/// each with its slot in the analysis state. Every other local is never known
/// to be zero on a path from the entry, so the state tracks only these.
struct ZeroedLocals {
    slots: Vec<Option<usize>>,
    len: usize,
}

impl ZeroedLocals {
    /// The zeroed locals of `body` for `kind`, or `None` when it zeroes none.
    fn of(body: &Body, kind: ZeroedWords) -> Option<Self> {
        let mut slots = vec![None; body.locals.len()];
        let mut len = 0;
        for stmt in body.blocks.iter().flat_map(|b| &b.stmts) {
            if let Some(local) = kind.zero_of(stmt)
                && let Some(slot) = slots.get_mut(local.0 as usize)
                && slot.is_none()
            {
                *slot = Some(len);
                len += 1;
            }
        }
        (len > 0).then_some(Self { slots, len })
    }

    /// The state slot of `local`, when some statement zeroes it.
    fn slot(&self, local: Local) -> Option<usize> {
        self.slots.get(local.0 as usize).copied().flatten()
    }
}

/// Must-analysis: a local is zeroed at a block's entry when every path there
/// ends in a zero with nothing writing the local since. Every block but the
/// entry starts optimistic and loses bits until the fixpoint; the entry starts
/// from stack words, which are not zero.
fn zeroed_entry_states(
    body: &Body,
    succs: &[Vec<usize>],
    kind: ZeroedWords,
    zeroed: &ZeroedLocals,
) -> Vec<Vec<bool>> {
    let n_blocks = body.blocks.len();
    let mut entry_state: Vec<Vec<bool>> = vec![vec![true; zeroed.len]; n_blocks];
    entry_state[0] = vec![false; zeroed.len];
    // Bits only ever clear, so a block needs another visit only when its entry
    // state just lost one.
    let mut pending: Vec<usize> = (0..n_blocks).rev().collect();
    let mut queued = vec![true; n_blocks];
    let mut out = vec![false; zeroed.len];
    while let Some(b) = pending.pop() {
        queued[b] = false;
        out.clone_from(&entry_state[b]);
        zeroed_state_through(&body.blocks[b], &mut out, kind, zeroed);
        for &s in &succs[b] {
            if s == 0 {
                continue;
            }
            let mut lost = false;
            for (slot, held) in entry_state[s].iter_mut().zip(out.iter()) {
                if *slot && !*held {
                    *slot = false;
                    lost = true;
                }
            }
            if lost && !queued[s] {
                queued[s] = true;
                pending.push(s);
            }
        }
    }
    entry_state
}

/// Advances the zeroed-word state across one statement.
fn zeroed_state_after(stmt: &Statement, state: &mut [bool], kind: ZeroedWords, zeroed: &ZeroedLocals) {
    if let Some(local) = kind.zero_of(stmt) {
        if let Some(slot) = zeroed.slot(local) {
            state[slot] = true;
        }
        return;
    }
    // An accounting call reads the words and leaves them as it found them.
    if kind.accounting_of(stmt).is_some() {
        return;
    }
    for local in refilled_locals(stmt) {
        if let Some(slot) = zeroed.slot(local) {
            state[slot] = false;
        }
    }
}

/// The locals `stmt` writes whole or through a projection, or lends out, which
/// leaves their words no longer known to be zero.
fn refilled_locals(stmt: &Statement) -> impl Iterator<Item = Local> {
    let (first, second) = match &stmt.kind {
        StatementKind::Assign { place, rvalue } => (
            Some(place.local),
            match rvalue {
                Rvalue::Ref { place: p, .. } => Some(p.local),
                _ => None,
            },
        ),
        StatementKind::SetDiscriminant { place, .. } => (Some(place.local), None),
        StatementKind::IterSource { dst, .. } | StatementKind::IterAdapter { dst, .. } => {
            (Some(dst.local), None)
        }
        StatementKind::IterNext { dst_option, .. } => (Some(dst_option.local), None),
        _ => (None, None),
    };
    first.into_iter().chain(second)
}

/// Advances the zeroed-word state across a whole block.
fn zeroed_state_through(
    block: &BasicBlock,
    state: &mut [bool],
    kind: ZeroedWords,
    zeroed: &ZeroedLocals,
) {
    for stmt in &block.stmts {
        zeroed_state_after(stmt, state, kind, zeroed);
    }
    if let Terminator::Call { destination, .. } = &block.terminator
        && let Some(slot) = zeroed.slot(destination.local)
    {
        state[slot] = false;
    }
}

/// `true` when nothing reads `local` between the zero at `at` and the next
/// write of it, on every path.
fn zeroed_words_are_unread(
    body: &Body,
    succs: &[Vec<usize>],
    at: (usize, usize),
    local: Local,
) -> bool {
    let mut visited = vec![false; body.blocks.len()];
    let mut stack = vec![(at.0, at.1 + 1)];
    while let Some((b, from)) = stack.pop() {
        let blk = &body.blocks[b];
        let mut ended = false;
        for stmt in &blk.stmts[from..] {
            if stmt_writes_bare(stmt, local) {
                ended = true;
                break;
            }
            if stmt_mentions_local(stmt, local) {
                return false;
            }
        }
        if ended {
            continue;
        }
        let t = &blk.terminator;
        if term_writes_bare(t, local) {
            continue;
        }
        if term_mentions_local(t, local) {
            return false;
        }
        for &s in &succs[b] {
            if !visited[s] {
                visited[s] = true;
                stack.push((s, 0));
            }
        }
    }
    true
}

/// Borrowed-holder RC elision.
///
/// A read through a nested place (`st.tables[i].slots[j]`, `st.buffer[p]`,
/// `keys[c]`), a `&self` call on a field, and a walk that rebinds a cursor
/// down a tree and back are all lowered by copying a heap-valued intermediate
/// into a local, and the drop schedule gives that local a share of its own:
/// a retain where the copy lands and a release on every exit. Such a local
/// only ever borrows - the value it names stays owned by the place it was
/// copied from - so its share is redundant for as long as that place is
/// neither written nor released.
///
/// The locals are handled as an alias class: the set connected by definition
/// edges, which is a single holder in the simple case and the whole cursor
/// set where several locals feed one another. A class is elided when all of
/// the following hold:
/// - every member carries accounting this pass recognises (a `String`, a
///   `Vec`, a guarded `Option` slot, or a struct whose share is a count on
///   each of its `Vec` and RC fields), and none is a parameter, a region
///   local, or goroutine-shared;
/// - exactly one definition edge leaves the class, to a root that is neither
///   a member nor goroutine-shared, and every write to a member takes its
///   value from another member or from that root;
/// - every other read of a member is a borrow: a projected read, an argument
///   to a user function or to a runtime helper known to leave its share
///   alone, a bare copy into another member, or storage bookkeeping - never
///   a bare copy out of the class, a capture, or a reference;
/// - from every definition of every member, on every path, nothing writes
///   into, references, or releases the structure the class aliases, and no
///   call receives a writable path to it.
///
/// Without the class's shares the root keeps every value alive across the
/// window, which is what the retains were for, so no count outside the window
/// changes. A guarded member's `zero_guarded` goes with them: it exists so an
/// early release reads a dead payload word, and every release that could read
/// it is one of the calls being removed.
pub(crate) fn elide_borrowed_holder_rc(body: &mut Body, tcx: &TyCtxt, callees: &CalleeParams) {
    let n_blocks = body.blocks.len();
    let n_locals = body.locals.len();
    if n_blocks == 0 || n_locals == 0 {
        return;
    }
    let share = crate::ownership::ShareFacts::compute(body);
    let succs: Vec<Vec<usize>> = body
        .blocks
        .iter()
        .map(|b| successor_indices(&b.terminator))
        .collect();
    let defs = alias_defs(body);
    let roots: Vec<Local> = (0..n_locals)
        .map(|i| alias_root(&defs, Local(i as u32)))
        .collect();
    let paths = std::rc::Rc::new(alias_field_paths(body, &roots));
    let edges = def_edges(body);
    let rcs: Vec<Option<HolderRc>> = body
        .locals
        .iter()
        .map(|decl| holder_rc_names(tcx, decl.ty))
        .collect();
    // A local can carry a class's accounting when it holds a counted value of
    // its own, is not a parameter or a region local, is not adjusted
    // concurrently, and every write to it names a value this analysis can
    // follow to its origin.
    let eligible: Vec<bool> = (0..n_locals)
        .map(|i| {
            let local = Local(i as u32);
            i > body.arity as usize
                && rcs[i].is_some()
                && !body.locals[i].region
                // A holder whose release can run a cleanup keeps its counts,
                // so the cleanup runs where the program placed it. A `Frozen`
                // value read out of an unwritable reference is held by what
                // the reference names for the whole body, so no release here
                // is its last.
                && (!tcx.is_scope_bound(body.locals[i].ty)
                    || (tcx.frozen_payload(body.locals[i].ty).is_some()
                        && is_unwritable_reference(body, tcx, roots[i])))
                && !share.is_goroutine_shared(local)
                && !edges[i].opaque
                && !edges[i].sources.is_empty()
        })
        .collect();

    // Elision only empties statements, so positions found here stay valid.
    let mentions = Mentions::of(body);
    let facts = ElideFacts {
        tcx,
        callees,
        succs: &succs,
        share: &share,
        eligible: &eligible,
        mentions: &mentions,
    };
    let mut seen = vec![false; n_locals];
    let mut elided = 0usize;
    for i in (body.arity as usize + 1)..n_locals {
        if seen[i] || !eligible[i] {
            continue;
        }
        let Some(class) = build_class(&edges, &eligible, &rcs, &roots, &paths, Local(i as u32)) else {
            seen[i] = true;
            continue;
        };
        for &m in &class.members {
            seen[m.0 as usize] = true;
        }
        if try_elide_class(body, &facts, &class) {
            elided += class.members.len();
            continue;
        }
        // A member whose own accounting is redundant does not stop being so
        // because another member of its class reads its value in a shape this
        // pass cannot follow. Each is retried alone.
        if class.members.len() > 1 {
            for &member in &class.members {
                let Some(single) = singleton_class(&rcs, &roots, &paths, member) else {
                    continue;
                };
                if try_elide_class(body, &facts, &single) {
                    elided += 1;
                }
            }
        }
    }
    if elided > 0 && std::env::var_os("GOS_RC_ELIDE_STATS").is_some() {
        eprintln!("[rc-elide] {}: elided {elided} borrowed holder(s)", body.name);
    }
}

/// Whether `root` is a `&` parameter, which is never written in this function.
fn is_unwritable_reference(body: &Body, tcx: &TyCtxt, root: Local) -> bool {
    (1..=body.arity).contains(&root.0)
        && matches!(
            tcx.kind_of(body.locals[root.0 as usize].ty),
            TyKind::Ref {
                mutability: gossamer_types::Mutbl::Not,
                ..
            }
        )
}

/// How many counted fields a struct books a share on one at a time; zero for
/// any other type.
fn counted_field_count(tcx: &TyCtxt, ty: Ty) -> usize {
    if !matches!(tcx.kind_of(ty), TyKind::Adt { .. }) || is_guarded_option(tcx, ty) {
        return 0;
    }
    crate::lower::aggregate_rc_field_paths(tcx, ty).len()
}

/// Qualifies a class and, when it holds, removes every member's accounting.
/// Answers whether it did.
/// What [`try_elide_class`] reads about the body, computed once per pass.
struct ElideFacts<'f> {
    tcx: &'f TyCtxt,
    callees: &'f CalleeParams,
    succs: &'f [Vec<usize>],
    share: &'f crate::ownership::ShareFacts,
    eligible: &'f [bool],
    mentions: &'f Mentions,
}

fn try_elide_class(body: &mut Body, facts: &ElideFacts<'_>, class: &Class) -> bool {
    let ElideFacts {
        tcx,
        callees,
        succs,
        share,
        eligible,
        mentions,
    } = *facts;
    if share.is_goroutine_shared(class.root) || eligible[class.root.0 as usize] {
        return false;
    }
    if !root_keeps_its_share(body, mentions, class) {
        return false;
    }
    let mut retains = 0usize;
    let mut releases = 0usize;
    let mut sites: Vec<(Local, HolderDef)> = Vec::new();
    let mut reached: Vec<Local> = Vec::new();
    for &member in &class.members {
        let Some(views) = HolderViews::of(body, tcx, mentions, member, &class.is_member) else {
            return false;
        };
        let Some(uses) = classify_holder_uses(
            body,
            mentions,
            member,
            class.rc_of(member),
            &class.is_member,
            &class.chain,
            &views,
        ) else {
            return false;
        };
        // A lone holder is bracketed by one retain at its one definition, or
        // by one per counted field where a struct's share is spelled field by
        // field. A class's brackets are spread over its members, and only the
        // total is what the root's own share has to cover.
        if class.members.len() == 1
            && uses.retains != 1
            && !(uses.defs.len() == 1
                && uses.retains == counted_field_count(tcx, body.locals[member.0 as usize].ty))
        {
            return false;
        }
        retains += uses.retains;
        releases += uses.releases;
        sites.extend(uses.defs.iter().map(|&d| (member, d)));
        reached.extend(views.reached);
    }
    if retains == 0 || releases == 0 {
        return false;
    }
    if !sites
        .iter()
        .all(|&(member, def)| {
            let window = HolderWindow {
                holder: member,
                def,
                reached: &reached,
            };
            holder_window_is_clean(body, tcx, callees, succs, class, &window)
        })
    {
        return false;
    }
    // A member's own count operation names the member.
    for &member in &class.members {
        for &(bi, at) in mentions.of_local(member) {
            if let Some(stmt) = at.and_then(|si| body.blocks[bi].stmts.get_mut(si))
                && class.owns_rc_op(stmt)
            {
                stmt.kind = StatementKind::Nop;
            }
        }
    }
    true
}

/// Where each local is mentioned, in body order: `(block, Some(statement))`
/// for a statement and `(block, None)` for the block's terminator.
struct Mentions(Vec<Vec<(usize, Option<usize>)>>);

impl Mentions {
    fn of(body: &Body) -> Self {
        let mut at: Vec<Vec<(usize, Option<usize>)>> = vec![Vec::new(); body.locals.len()];
        for (bi, block) in body.blocks.iter().enumerate() {
            for (si, stmt) in block.stmts.iter().enumerate() {
                for local in stmt_mentioned_locals(stmt) {
                    if let Some(list) = at.get_mut(local.0 as usize) {
                        list.push((bi, Some(si)));
                    }
                }
            }
            for local in term_mentioned_locals(&block.terminator) {
                if let Some(list) = at.get_mut(local.0 as usize) {
                    list.push((bi, None));
                }
            }
        }
        Self(at)
    }

    fn of_local(&self, local: Local) -> &[(usize, Option<usize>)] {
        self.0.get(local.0 as usize).map_or(&[], Vec::as_slice)
    }
}

/// Whether a share outside the class keeps the value the class borrows: a
/// parameter's belongs to the caller, and any other counted local's is the one
/// its releases give back. The root may have handed its value on without a
/// retain to a local outside the class (`let t = T { .. }` builds a temporary
/// and moves it into `t`), and then that local's share is the one. A temporary
/// whose value was handed to a member has moved its share into the class, and
/// nothing outside it would keep the value alive. A root whose type carries no
/// count, such as the address of a vector element, holds no share for a member
/// to take: the members borrow from the structure it addresses.
///
/// The window walk refuses a release of any local of the root's origin while
/// a member holds the value, so whichever local keeps the share keeps it for
/// the whole window.
fn root_keeps_its_share(body: &Body, mentions: &Mentions, class: &Class) -> bool {
    let root = class.root;
    if (root.0 as usize) <= body.arity as usize || class.rcs[root.0 as usize].is_none() {
        return true;
    }
    let releases = |local: Local| {
        mentions.of_local(local).iter().any(|&(bi, at)| {
            at.and_then(|si| body.blocks[bi].stmts.get(si)).is_some_and(|stmt| {
                matches!(&stmt.kind, StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name, args }, ..
                } if is_rc_release_name(name)
                    && matches!(args.first(), Some(Operand::Copy(p)) if p.local == local))
            })
        })
    };
    releases(root)
        || class
            .same_origin
            .iter()
            .enumerate()
            .any(|(i, &origin)| origin && !class.is_member[i] && releases(Local(i as u32)))
}

/// The one-member class a local forms with the origin of its chain of copies.
fn singleton_class(
    rcs: &[Option<HolderRc>],
    roots: &[Local],
    paths: &std::rc::Rc<Vec<Option<Vec<u32>>>>,
    member: Local,
) -> Option<Class> {
    let root = roots[member.0 as usize];
    if root == member {
        return None;
    }
    let n = rcs.len();
    let mut is_member = vec![false; n];
    is_member[member.0 as usize] = true;
    let chain: Vec<bool> = (0..n)
        .map(|i| i == member.0 as usize || roots[i] == root || Local(i as u32) == root)
        .collect();
    Some(Class {
        members: vec![member],
        is_member,
        rcs: rcs.to_vec(),
        root,
        chain,
        same_origin: same_origin(roots, root),
        paths: paths.clone(),
    })
}

/// Per local, whether it starts from the same value `root` does. Two pointers
/// to one box can be loaded separately (`self.f` twice), so a write through
/// either changes what both read.
fn same_origin(roots: &[Local], root: Local) -> Vec<bool> {
    let origin = roots[root.0 as usize];
    (0..roots.len())
        .map(|i| roots[i] == origin || Local(i as u32) == origin)
        .collect()
}

/// Grows the alias class containing `seed`: every local reachable by following
/// definition edges out of a member, stopping at the one local outside the set
/// that feeds it.
///
/// `None` when the walk leaves the set by more than one edge, which means the
/// members do not all name one owner's value.
fn build_class(
    edges: &[DefEdges],
    eligible: &[bool],
    rcs: &[Option<HolderRc>],
    roots: &[Local],
    paths: &std::rc::Rc<Vec<Option<Vec<u32>>>>,
    seed: Local,
) -> Option<Class> {
    let n = edges.len();
    let mut is_member = vec![false; n];
    let mut members = vec![seed];
    is_member[seed.0 as usize] = true;
    let mut stack = vec![seed];
    let mut root: Option<Local> = None;
    while let Some(member) = stack.pop() {
        for &source in &edges[member.0 as usize].sources {
            if is_member[source.0 as usize] {
                continue;
            }
            if eligible[source.0 as usize] {
                is_member[source.0 as usize] = true;
                members.push(source);
                stack.push(source);
                continue;
            }
            match root {
                None => root = Some(source),
                Some(existing) if existing == source => {}
                Some(_) => return None,
            }
        }
    }
    let root = root?;
    if is_member[root.0 as usize] {
        return None;
    }
    // Everything the root's chain of copies reaches is the structure the
    // class borrows from, and so is every member.
    let chain: Vec<bool> = (0..n)
        .map(|i| is_member[i] || roots[i] == root || Local(i as u32) == root)
        .collect();
    Some(Class {
        members,
        is_member,
        rcs: rcs.to_vec(),
        root,
        chain,
        same_origin: same_origin(roots, root),
        paths: paths.clone(),
    })
}

/// Drops the count an aggregate takes on a field it copies out of a
/// parameter the body never writes, when the aggregate is only lent.
///
/// `Ctx { site: self.site, .. }` passed to a call lowers to a copy of
/// `self.site` into a local, a retain of it, the aggregate built from that
/// local, and a release of the aggregate's field on every exit. The
/// parameter's holder keeps the value alive for the whole body, and a program
/// call borrows its arguments, so as long as the aggregate is only handed to
/// such calls or read field by field, the retain and the field's releases
/// balance a count nothing needed. A value shared across goroutines gains the
/// most: its count is a cache line every core writes.
pub(crate) fn elide_lent_parameter_fields(body: &mut Body, tcx: &TyCtxt) {
    let (mut unwritten, defs) = unwritten_parameters(body);
    // A `&mut` parameter's fields can be replaced by any call it is handed.
    for (flag, decl) in unwritten.iter_mut().zip(&body.locals) {
        if matches!(
            tcx.kind_of(decl.ty),
            gossamer_types::TyKind::Ref {
                mutability: gossamer_types::Mutbl::Mut,
                ..
            }
        ) {
            *flag = false;
        }
    }
    for (aggregate, field, copy) in lent_field_candidates(body, tcx, &unwritten, &defs) {
        if let Some(sites) = lent_field_accounting(body, aggregate, field, copy) {
            for (bi, si) in sites {
                body.blocks[bi].stmts[si].kind = StatementKind::Nop;
            }
        }
    }
}

/// Which locals are parameters nothing in the body writes or takes a
/// reference to, and how many times each local is given a whole value.
fn unwritten_parameters(body: &Body) -> (Vec<bool>, Vec<usize>) {
    let n_locals = body.locals.len();
    let mut unwritten: Vec<bool> = (0..n_locals)
        .map(|i| i >= 1 && i <= body.arity as usize)
        .collect();
    let mut defs: Vec<usize> = vec![0; n_locals];
    let clear = |local: Local, unwritten: &mut Vec<bool>| {
        if let Some(flag) = unwritten.get_mut(local.0 as usize) {
            *flag = false;
        }
    };
    for block in &body.blocks {
        for stmt in &block.stmts {
            match &stmt.kind {
                StatementKind::Assign { place, rvalue } => {
                    clear(place.local, &mut unwritten);
                    if place.projection.is_empty() {
                        defs[place.local.0 as usize] += 1;
                    }
                    if let Rvalue::Ref { place, .. } = rvalue {
                        clear(place.local, &mut unwritten);
                    }
                }
                StatementKind::StorageLive(_) | StatementKind::StorageDead(_) | StatementKind::Nop => {}
                _ => {
                    for local in stmt_mentioned_locals(stmt) {
                        clear(local, &mut unwritten);
                    }
                }
            }
        }
        match &block.terminator {
            Terminator::Call { destination, .. } => {
                clear(destination.local, &mut unwritten);
                if destination.projection.is_empty() {
                    defs[destination.local.0 as usize] += 1;
                }
            }
            Terminator::Drop { place, .. } => clear(place.local, &mut unwritten),
            _ => {}
        }
    }
    (unwritten, defs)
}

/// Each `(aggregate, field, copy)` where `copy` takes its one value from the
/// fields of an unwritten parameter, holds a counted value with no cleanup of
/// its own, and is operand `field` of the one value `aggregate` takes.
fn lent_field_candidates(
    body: &Body,
    tcx: &TyCtxt,
    unwritten: &[bool],
    defs: &[usize],
) -> Vec<(Local, usize, Local)> {
    let n_locals = body.locals.len();
    let mut copied = vec![false; n_locals];
    let stmts = || body.blocks.iter().flat_map(|block| &block.stmts);
    for stmt in stmts() {
        if let StatementKind::Assign {
            place,
            rvalue: Rvalue::Use(Operand::Copy(source)),
        } = &stmt.kind
            && place.projection.is_empty()
            && defs[place.local.0 as usize] == 1
            && unwritten.get(source.local.0 as usize).copied().unwrap_or(false)
            && source
                .projection
                .iter()
                .all(|p| matches!(p, crate::ir::Projection::Field(_)))
        {
            let ty = body.locals[place.local.0 as usize].ty;
            copied[place.local.0 as usize] = tcx.is_rc_managed(ty) && !tcx.is_scope_bound(ty);
        }
    }
    let mut out = Vec::new();
    for stmt in stmts() {
        if let StatementKind::Assign {
            place,
            rvalue: Rvalue::Aggregate { operands, .. },
        } = &stmt.kind
            && place.projection.is_empty()
            && defs[place.local.0 as usize] == 1
            && place.local.0 > body.arity
            && !body.locals[place.local.0 as usize].region
        {
            for (field, operand) in operands.iter().enumerate() {
                if let Operand::Copy(copy) = operand
                    && copy.projection.is_empty()
                    && copied[copy.local.0 as usize]
                {
                    out.push((place.local, field, copy.local));
                }
            }
        }
    }
    out
}

/// The retain of `copy` and the releases of `aggregate.field`, when those are
/// the only counts either takes and `aggregate` is only lent: handed whole to
/// program calls or read through its other fields.
fn lent_field_accounting(
    body: &Body,
    aggregate: Local,
    field: usize,
    copy: Local,
) -> Option<Vec<(usize, usize)>> {
    let field_place = Place {
        local: aggregate,
        projection: vec![crate::ir::Projection::Field(u32::try_from(field).ok()?)],
    };
    let mut retains = Vec::new();
    let mut releases = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            match lent_field_use(stmt, aggregate, field, &field_place, copy)? {
                LentUse::Retain => retains.push((bi, si)),
                LentUse::Release => releases.push((bi, si)),
                LentUse::Other => {}
            }
        }
        if !lent_terminator(&block.terminator, aggregate, field, copy) {
            return None;
        }
    }
    (retains.len() == 1 && !releases.is_empty()).then(|| {
        retains.extend(releases);
        retains
    })
}

/// What one statement does with a lent aggregate's field.
enum LentUse {
    Retain,
    Release,
    Other,
}

/// `None` when `stmt` uses `aggregate` or `copy` in a way that is not a lend.
fn lent_field_use(
    stmt: &Statement,
    aggregate: Local,
    field: usize,
    field_place: &Place,
    copy: Local,
) -> Option<LentUse> {
    let StatementKind::Assign { place, rvalue } = &stmt.kind else {
        let touched = stmt_mentions_local(stmt, aggregate) || stmt_mentions_local(stmt, copy);
        return (!touched || matches!(stmt.kind, StatementKind::StorageLive(_) | StatementKind::StorageDead(_) | StatementKind::Nop))
            .then_some(LentUse::Other);
    };
    if let Rvalue::CallIntrinsic { name, args } = rvalue
        && let [Operand::Copy(arg)] = args.as_slice()
    {
        if arg.local == copy && arg.projection.is_empty() {
            return (*name == "gos_rt_rc_retain").then_some(LentUse::Retain);
        }
        if arg == field_place {
            return (*name == "gos_rt_rc_release").then_some(LentUse::Release);
        }
    }
    if place.local == aggregate {
        // Its one definition, naming `copy` as this field alone.
        let Rvalue::Aggregate { operands, .. } = rvalue else {
            return None;
        };
        let elsewhere = operands.iter().enumerate().any(|(at, op)| {
            at != field && matches!(op, Operand::Copy(p) if p.local == copy)
        });
        return (!elsewhere).then_some(LentUse::Other);
    }
    if place.local == copy {
        // Its one definition, the copy out of the parameter.
        return matches!(rvalue, Rvalue::Use(Operand::Copy(_))).then_some(LentUse::Other);
    }
    if rvalue_mentions_local(rvalue, copy) && !matches!(rvalue, Rvalue::Aggregate { .. }) {
        return None;
    }
    if place_mentions_local(place, aggregate) || place_mentions_local(place, copy) {
        return None;
    }
    let reads_aggregate = rvalue_mentions_local(rvalue, aggregate);
    (!reads_aggregate || reads_other_field(rvalue, aggregate, field)).then_some(LentUse::Other)
}

/// Whether `terminator` only lends `aggregate`, and leaves `copy` alone.
fn lent_terminator(terminator: &Terminator, aggregate: Local, field: usize, copy: Local) -> bool {
    let Terminator::Call {
        callee,
        args,
        destination,
        ..
    } = terminator
    else {
        return !term_mentions_local(terminator, aggregate) && !term_mentions_local(terminator, copy);
    };
    let program_call = matches!(callee, Operand::FnRef { .. })
        || matches!(callee, Operand::Copy(p) if p.local != aggregate && p.local != copy);
    let args_lend = args.iter().all(|arg| match arg {
        Operand::Copy(p) if p.local == aggregate => {
            (program_call && p.projection.is_empty())
                || matches!(p.projection.as_slice(), [crate::ir::Projection::Field(f)] if *f as usize != field)
        }
        Operand::Copy(p) => p.local != copy,
        _ => true,
    });
    args_lend && destination.local != aggregate && destination.local != copy
}

/// Whether every mention of `aggregate` in `rvalue` reads a field of it
/// other than `field`.
fn reads_other_field(rvalue: &Rvalue, aggregate: Local, field: usize) -> bool {
    let operand_ok = |op: &Operand| match op {
        Operand::Copy(p) if p.local == aggregate => p.projection.first().is_some_and(|first| {
            matches!(first, crate::ir::Projection::Field(f) if *f as usize != field)
        }),
        _ => true,
    };
    match rvalue {
        Rvalue::Use(op) => operand_ok(op),
        Rvalue::CallIntrinsic { args, .. } => args.iter().all(operand_ok),
        Rvalue::BinaryOp { lhs, rhs, .. } => operand_ok(lhs) && operand_ok(rhs),
        Rvalue::UnaryOp { operand, .. } => operand_ok(operand),
        _ => false,
    }
}

/// Removes each `local = 0` that no path reads before the local is written
/// whole again: a null a later release or read can never see.
///
/// The drop passes null a releasable local at entry and after an early
/// release, so the releases at each exit stay safe on every path. In a body
/// with many locals most of those nulls are overwritten before anything reads
/// them, and a burst of them at entry fills the store buffer. Liveness over
/// the body's edges decides: a null is kept where the local is live after it.
/// A local whose address is taken, a parameter, and the return slot keep
/// every write. Runs before the unwind releases are added, which name a
/// local only where a release of it is reachable without a write first,
/// exactly where the null stays live; the pads of deferred expressions are
/// reached from the entry probe, so what they read stays live from entry.
pub fn remove_dead_zero_stores(body: &mut Body) {
    let n_blocks = body.blocks.len();
    let n_locals = body.locals.len();
    if n_blocks == 0 || n_locals == 0 {
        return;
    }
    let mut kept = LocalBits::new(n_locals);
    for i in 0..=body.arity as usize {
        kept.insert(Local(u32::try_from(i).unwrap_or(u32::MAX)));
    }
    for stmt in body.blocks.iter().flat_map(|b| &b.stmts) {
        if let StatementKind::Assign {
            rvalue: Rvalue::Ref { place, .. },
            ..
        } = &stmt.kind
        {
            kept.insert(place.local);
        }
    }
    let succs: Vec<Vec<usize>> = body
        .blocks
        .iter()
        .map(|b| successor_indices(&b.terminator))
        .collect();
    let live_in = live_locals_in(body, &succs);
    for (bi, block) in body.blocks.iter_mut().enumerate() {
        let mut live = LocalBits::new(n_locals);
        for &s in &succs[bi] {
            if let Some(next) = live_in.get(s) {
                live.union_with(next);
            }
        }
        live.step_term(&block.terminator);
        let mut dead: Vec<usize> = Vec::new();
        for (si, stmt) in block.stmts.iter().enumerate().rev() {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
            } = &stmt.kind
                && place.projection.is_empty()
                && !kept.contains(place.local)
                && !live.contains(place.local)
            {
                dead.push(si);
                continue;
            }
            live.step_stmt(stmt);
        }
        for si in dead {
            block.stmts[si].kind = StatementKind::Nop;
        }
    }
}

/// The locals live on entry to each block of `body`, to a fixed point.
fn live_locals_in(body: &Body, succs: &[Vec<usize>]) -> Vec<LocalBits> {
    let n_locals = body.locals.len();
    let mut live_in = vec![LocalBits::new(n_locals); body.blocks.len()];
    let mut changed = true;
    while changed {
        changed = false;
        for (bi, block) in body.blocks.iter().enumerate().rev() {
            let mut live = LocalBits::new(n_locals);
            for &s in &succs[bi] {
                if let Some(next) = live_in.get(s) {
                    live.union_with(next);
                }
            }
            live.step_term(&block.terminator);
            for stmt in block.stmts.iter().rev() {
                live.step_stmt(stmt);
            }
            if live != live_in[bi] {
                live_in[bi] = live;
                changed = true;
            }
        }
    }
    live_in
}

/// A set of a body's locals, stepped backward over its code as liveness.
#[derive(Clone, PartialEq, Eq)]
struct LocalBits {
    words: Vec<u64>,
    n: usize,
}

impl LocalBits {
    fn new(n: usize) -> Self {
        Self {
            words: vec![0; n.div_ceil(64)],
            n,
        }
    }

    fn insert(&mut self, local: Local) {
        let i = local.0 as usize;
        if i < self.n {
            self.words[i / 64] |= 1 << (i % 64);
        }
    }

    fn remove(&mut self, local: Local) {
        let i = local.0 as usize;
        if i < self.n {
            self.words[i / 64] &= !(1 << (i % 64));
        }
    }

    fn contains(&self, local: Local) -> bool {
        let i = local.0 as usize;
        i < self.n && self.words[i / 64] & (1 << (i % 64)) != 0
    }

    fn union_with(&mut self, other: &Self) {
        for (w, v) in self.words.iter_mut().zip(&other.words) {
            *w |= v;
        }
    }

    fn read_place(&mut self, place: &Place) {
        self.insert(place.local);
        for p in &place.projection {
            if let Projection::Index(l) = p {
                self.insert(*l);
            }
        }
    }

    /// `place` written: a whole write ends the local's liveness, a write
    /// into part of it reads the rest.
    fn write_place(&mut self, place: &Place) {
        if place.projection.is_empty() {
            self.remove(place.local);
        } else {
            self.read_place(place);
        }
    }

    fn read_operand(&mut self, op: &Operand) {
        if let Operand::Copy(p) = op {
            self.read_place(p);
        }
    }

    fn step_stmt(&mut self, stmt: &Statement) {
        match &stmt.kind {
            StatementKind::Assign { place, rvalue } => {
                self.write_place(place);
                for local in rvalue_locals(rvalue) {
                    self.insert(local);
                }
            }
            StatementKind::StorageLive(_) | StatementKind::StorageDead(_) | StatementKind::Nop => {}
            _ => {
                for local in stmt_mentioned_locals(stmt) {
                    self.insert(local);
                }
            }
        }
    }

    fn step_term(&mut self, term: &Terminator) {
        match term {
            Terminator::Call {
                callee,
                args,
                destination,
                ..
            } => {
                self.write_place(destination);
                self.read_operand(callee);
                for arg in args {
                    self.read_operand(arg);
                }
            }
            Terminator::SwitchInt { discriminant, .. } => self.read_operand(discriminant),
            Terminator::Return => self.insert(Local(0)),
            Terminator::Goto { .. }
            | Terminator::Resume
            | Terminator::Unreachable
            | Terminator::Panic { .. } => {}
            other => {
                for i in 0..self.n {
                    let local = Local(u32::try_from(i).unwrap_or(u32::MAX));
                    if term_mentions_local(other, local) {
                        self.insert(local);
                    }
                }
            }
        }
    }
}

/// The locals `rvalue` reads, `Index` projections included.
fn rvalue_locals(rvalue: &Rvalue) -> Vec<Local> {
    let mut out = Vec::new();
    let mut operand = |op: &Operand| {
        if let Operand::Copy(p) = op {
            out.push(p.local);
            for proj in &p.projection {
                if let Projection::Index(l) = proj {
                    out.push(*l);
                }
            }
        }
    };
    match rvalue {
        Rvalue::Use(op) | Rvalue::UnaryOp { operand: op, .. } | Rvalue::Cast { operand: op, .. } => {
            operand(op);
        }
        Rvalue::BinaryOp { lhs, rhs, .. } => {
            operand(lhs);
            operand(rhs);
        }
        Rvalue::Aggregate { operands, .. } => operands.iter().for_each(&mut operand),
        Rvalue::Repeat { value, .. } => operand(value),
        Rvalue::CallIntrinsic { args, .. } => args.iter().for_each(&mut operand),
        Rvalue::Len(p) | Rvalue::Ref { place: p, .. } => {
            out.push(p.local);
            for proj in &p.projection {
                if let Projection::Index(l) = proj {
                    out.push(*l);
                }
            }
        }
        Rvalue::StaticLoad(_) => {}
    }
    out
}
