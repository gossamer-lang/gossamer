// ---------------------------------------------------------------------------
// Share transfer and clone moves driven by uniqueness facts.
// ---------------------------------------------------------------------------

/// How many shares `transfer_last_use_shares` moved and clones
/// `move_unique_clones` turned into handoffs, for `--uniqueness-report`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UniquenessReport {
    /// Retains dropped because the holder they paid for took the last share
    /// of a value no one reads again.
    pub shares_transferred: usize,
    /// Deep copies replaced by handing the copied value over.
    pub clones_moved: usize,
}

/// The plain strong retains, each paired with the types whose share it pays
/// for.
fn plain_retain_matches(name: &str, tcx: &TyCtxt, ty: Ty) -> bool {
    match name {
        "gos_rt_vec_retain" => matches!(
            tcx.kind_of(ty),
            TyKind::Vec(_) | TyKind::Slice(_) | TyKind::Array { .. }
        ),
        "gos_rt_str_retain_typed" | "gos_rt_str_retain" => {
            matches!(tcx.kind_of(ty), TyKind::String)
        }
        "gos_rt_rc_retain" => tcx.is_rc_managed(ty),
        // A map has no count, so its copy's "retain" is a clone of the table;
        // handing the source's own table on instead is the same transfer.
        "gos_rt_map_field_clone" => matches!(tcx.kind_of(ty), TyKind::HashMap { .. }),
        _ => false,
    }
}

/// `true` when `place` projects only through fields, so it names a slot a
/// constant can be written into.
fn fields_only(place: &Place) -> bool {
    place
        .projection
        .iter()
        .all(|step| matches!(step, Projection::Field(_)))
}

/// Where a transferred share's source is set to null.
enum NullAt {
    /// In place of the retain, at this statement index of the same block.
    Retain(usize),
    /// At the start of this block, which the consuming call reaches.
    Entry(BlockId),
}

struct ShareTransfer {
    block: usize,
    retain: usize,
    source: Place,
    null_at: NullAt,
}

/// Whether `stmt` is a plain strong retain.
fn is_retain_stmt(stmt: &Statement) -> bool {
    matches!(
        &stmt.kind,
        StatementKind::Assign { rvalue: Rvalue::CallIntrinsic { name, .. }, .. }
            if is_rc_retain_name(name)
    )
}

/// The place whose share the retain at `stmts[i]` of `retained` pays for, and
/// whether the holder is made by the statement before it or by the consuming
/// call that ends the block.
///
/// A retain follows the statement that made the new holder, possibly after
/// the retains of that statement's other operands. It names either the
/// operand the holder was made from, or, for a whole copy `d = a`, a place
/// inside the destination whose counterpart in `a` is the source.
fn retained_source(block: &BasicBlock, i: usize, retained: &Place) -> Option<(Place, bool)> {
    let maker_at = block.stmts[..i]
        .iter()
        .rposition(|stmt| !is_retain_stmt(stmt));
    let maker = maker_at.map(|m| &block.stmts[m]);
    // The retains that follow the maker account for the holder it made. When
    // they name both the value handed on and the holder it went to, two
    // spellings pay for one handoff and which of them is the holder's share
    // cannot be told apart, so none of them moves.
    if let (
        Some(m),
        Some(Statement {
            kind: StatementKind::Assign { place, rvalue },
            ..
        }),
    ) = (maker_at, maker)
    {
        let group_end = block.stmts[m + 1..]
            .iter()
            .position(|stmt| !is_retain_stmt(stmt))
            .map_or(block.stmts.len(), |n| m + 1 + n);
        let mut sources: Vec<Local> = Vec::new();
        match rvalue {
            Rvalue::Use(Operand::Copy(p))
            | Rvalue::Cast {
                operand: Operand::Copy(p),
                ..
            } => {
                sources.push(p.local);
            }
            Rvalue::Aggregate { operands, .. } => {
                sources.extend(operands.iter().filter_map(|op| match op {
                    Operand::Copy(p) => Some(p.local),
                    _ => None,
                }));
            }
            _ => {}
        }
        let group = &block.stmts[m + 1..group_end];
        let names_holder = group
            .iter()
            .any(|stmt| stmt_mentions_local(stmt, place.local));
        let names_source = group
            .iter()
            .any(|stmt| sources.iter().any(|src| stmt_mentions_local(stmt, *src)));
        if names_holder && names_source {
            return None;
        }
    }
    if let Some(source) = map_clone_field_source(&block.stmts[i], maker, retained) {
        return Some((source, true));
    }
    if let Some(Statement {
        kind: StatementKind::Assign { place, rvalue },
        ..
    }) = maker
        && place.local != retained.local
    {
        // The holder took the retained place itself, or the aggregate it
        // lies inside, whose leaves each take their own retain.
        let holds = |op: &Operand| matches!(op, Operand::Copy(p) if contains_place(p, retained));
        let reads_retained = match rvalue {
            Rvalue::Use(op) | Rvalue::Cast { operand: op, .. } => holds(op),
            Rvalue::Aggregate { operands, .. } => operands.iter().any(holds),
            _ => false,
        };
        if reads_retained && !place_mentions_local(place, retained.local) {
            return Some((retained.clone(), true));
        }
    }
    if let Some(Statement {
        kind:
            StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(copied)),
            },
        ..
    }) = maker
        && place.projection.is_empty()
        && fields_only(copied)
        && place.local == retained.local
        && copied.local != retained.local
    {
        // `d = a.f` hands `d.p` the share `a.f.p` holds.
        let mut source = copied.clone();
        source
            .projection
            .extend(retained.projection.iter().cloned());
        return Some((source, true));
    }
    if consumed_by_call(block, i, retained) {
        return Some((retained.clone(), false));
    }
    None
}

/// Whether the retain at `stmts[i]` of `retained` is the reference the
/// consuming call that ends the block keeps.
fn consumed_by_call(block: &BasicBlock, i: usize, retained: &Place) -> bool {
    // Releasing the call's destination before it is overwritten releases a
    // different value.
    let destination = match &block.terminator {
        Terminator::Call { destination, .. } if destination.projection.is_empty() => {
            Some(destination.local)
        }
        _ => None,
    };
    let releases_destination = |stmt: &Statement| {
        matches!(
            &stmt.kind,
            StatementKind::Assign { rvalue: Rvalue::CallIntrinsic { name, args }, .. }
                if is_rc_release_name(name)
                    && matches!(args.first(), Some(Operand::Copy(p))
                        if Some(p.local) == destination && p.local != retained.local)
        )
    };
    let rest_leaves_it_alone = block.stmts[i + 1..].iter().all(|stmt| {
        matches!(stmt.kind, StatementKind::Nop)
            || releases_destination(stmt)
            || (is_retain_stmt(stmt) && !stmt_mentions_local(stmt, retained.local))
    });
    // Only a call that takes the argument's share for itself makes the retain
    // before it the new holder's. A call that borrows its argument reads the
    // source while it runs, and the retain is then the source's own share.
    if !rest_leaves_it_alone {
        return false;
    }
    let Terminator::Call {
        callee: Operand::Const(ConstValue::Str(callee)),
        args,
        ..
    } = &block.terminator
    else {
        return false;
    };
    let first = crate::lower::first_consumed_arg(callee);
    crate::lower::is_consuming_call(callee)
        && args
            .iter()
            .skip(first)
            .any(|op| matches!(op, Operand::Copy(p) if p == retained))
        && !args
            .iter()
            .take(first)
            .any(|op| matches!(op, Operand::Copy(p) if p.local == retained.local))
}

/// The operand a tuple aggregate filled the field slot `retained` from, when
/// `clone` is the map clone that rewrites that slot right after `maker` built
/// it. A map clone names the slot it rewrites rather than the value it copies,
/// so the operand is the share it pays for.
fn map_clone_field_source(
    clone: &Statement,
    maker: Option<&Statement>,
    retained: &Place,
) -> Option<Place> {
    let StatementKind::Assign {
        rvalue: Rvalue::CallIntrinsic { name, .. },
        ..
    } = &clone.kind
    else {
        return None;
    };
    let Some(Statement {
        kind:
            StatementKind::Assign {
                place,
                rvalue:
                    Rvalue::Aggregate {
                        kind: crate::ir::AggregateKind::Tuple,
                        operands,
                    },
            },
        ..
    }) = maker
    else {
        return None;
    };
    if *name != "gos_rt_map_field_clone"
        || retained.local != place.local
        || retained.projection.len() != place.projection.len() + 1
        || !retained.projection.starts_with(&place.projection)
    {
        return None;
    }
    let Some(Projection::Field(k)) = retained.projection.last() else {
        return None;
    };
    match operands.get(*k as usize) {
        Some(Operand::Copy(operand)) if operand.local != place.local => Some(operand.clone()),
        _ => None,
    }
}

/// Moves the share a local's last use hands on instead of paying for a new
/// one.
///
/// A copy, store, aggregate, or consuming call that gives a value a new holder
/// is followed by a retain: the new holder's share, while the source keeps its
/// own until its release. When the source is read by nothing after that but
/// its own releases, the two shares are one too many. The retain is dropped
/// and the source is set to null, so its releases find nothing to give back
/// and the new holder carries the only share:
///
/// ```text
/// t = Aggregate(a, b)            t = Aggregate(a, b)
/// retain(b)                  ->  b = 0
/// ...                            ...
/// release(b)                     release(b)       // a no-op on null
/// ```
///
/// The source must own the share it gives up: it is released on every path
/// from the handoff, so the release the null turns into a no-op is the one
/// the dropped retain balanced. A view of storage something else owns, such
/// as an element read, has no share of its own to give. A borrowed source is
/// skipped, since a live reference reads it after its last direct use, as is
/// a parameter, whose share belongs to the caller, a region local, and a
/// value another goroutine may count.
pub(crate) fn transfer_last_use_shares(
    body: &mut Body,
    tcx: &TyCtxt,
    summaries: &crate::uniqueness::CallSummaries,
) -> usize {
    let transfers = find_share_transfers(body, tcx, summaries);
    let count = transfers.len();
    // Every in-place rewrite lands before any statement is inserted, so the
    // indices the transfers were found at still name the retains they mean.
    let mut entries: Vec<(BlockId, Statement)> = Vec::new();
    for transfer in transfers {
        let block = &mut body.blocks[transfer.block];
        let retain = &block.stmts[transfer.retain];
        let null = Statement {
            kind: StatementKind::Assign {
                place: transfer.source.clone(),
                rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
            },
            span: retain.span,
            inlined: retain.inlined.clone(),
        };
        match transfer.null_at {
            NullAt::Retain(i) => block.stmts[i] = null,
            NullAt::Entry(target) => {
                block.stmts[transfer.retain].kind = StatementKind::Nop;
                entries.push((target, null));
            }
        }
    }
    for (target, null) in entries {
        body.blocks[target.0 as usize].stmts.insert(0, null);
    }
    count
}

/// Moves a carrier's payload share to the binding that extracts it when the
/// extraction is the carrier's last read.
///
/// `let e = c?` reads the payload out of `c` and retains it for `e`, while
/// `c` keeps its own share until its release. When nothing reads `c` again,
/// those are one share changing holders:
///
/// ```text
/// v = gos_rt_result_payload(c)           v = gos_rt_result_payload(c)
/// e = v                                  e = v
/// retain(v)                          ->  c = None
/// ...                                    ...
/// gos_rt_result_payload_release(c)       gos_rt_result_payload_release(c)
/// ```
///
/// A release that leaves a count above zero is what buffers an object for
/// the cycle collector, so the pair otherwise feeds it every value a `?`
/// unwraps. `c` must be a frame-owned carrier released on every path after
/// the retain by a release whose kind for each payload-carrying arm is the
/// storage the retain counts.
pub(crate) fn transfer_carrier_payload_shares(
    body: &mut Body,
    tcx: &TyCtxt,
    summaries: &crate::uniqueness::CallSummaries,
) -> usize {
    let transfers = find_carrier_payload_transfers(body, tcx, summaries);
    for &(bi, retain, carrier) in &transfers {
        let stmt = &mut body.blocks[bi].stmts[retain];
        stmt.kind = StatementKind::Assign {
            place: Place::local(carrier),
            rvalue: Rvalue::CallIntrinsic {
                name: "gos_rt_result_new",
                args: vec![
                    Operand::Const(ConstValue::Int(1)),
                    Operand::Const(ConstValue::Int(0)),
                ],
            },
        };
    }
    transfers.len()
}

/// The carrier release kind that gives back the share the retain `name`
/// takes.
fn carrier_kind_of_retain(name: &str) -> Option<i128> {
    match name {
        "gos_rt_str_retain_typed" | "gos_rt_str_retain" => Some(1),
        "gos_rt_vec_retain" => Some(2),
        "gos_rt_rc_retain" => Some(4),
        _ => None,
    }
}

/// The local `gos_rt_result_payload` reads `value` out of, found walking back
/// from statement `before` of block `bi` and, when the block starts the path,
/// through the one block that jumps to it. Neither the value nor the carrier
/// may be written between the extraction and the retain.
fn payload_carrier(
    body: &Body,
    preds: &[Vec<usize>],
    bi: usize,
    before: usize,
    value: Local,
) -> Option<Local> {
    let writes = |stmt: &Statement, local: Local| matches!(&stmt.kind, StatementKind::Assign { place, .. } if place.local == local);
    let mut block = bi;
    let mut end = before;
    let mut written_after: Vec<&Statement> = Vec::new();
    let mut visited = vec![false; body.blocks.len()];
    loop {
        if std::mem::replace(&mut visited[block], true) && block != bi {
            return None;
        }
        let stmts = &body.blocks[block].stmts[..end];
        if let Some(at) = stmts.iter().rposition(|stmt| writes(stmt, value)) {
            let StatementKind::Assign {
                rvalue:
                    Rvalue::CallIntrinsic {
                        name: "gos_rt_result_payload",
                        args,
                    },
                ..
            } = &stmts[at].kind
            else {
                return None;
            };
            let [Operand::Copy(carrier)] = args.as_slice() else {
                return None;
            };
            if !carrier.projection.is_empty() {
                return None;
            }
            let carrier = carrier.local;
            let rewritten = stmts[at + 1..]
                .iter()
                .chain(written_after.iter().copied())
                .any(|stmt| writes(stmt, carrier));
            return (!rewritten).then_some(carrier);
        }
        written_after.extend(stmts.iter());
        let [pred] = preds[block].as_slice() else {
            return None;
        };
        if !matches!(body.blocks[*pred].terminator, Terminator::Goto { .. }) || visited[*pred] {
            return None;
        }
        block = *pred;
        end = body.blocks[block].stmts.len();
    }
}

fn find_carrier_payload_transfers(
    body: &Body,
    tcx: &TyCtxt,
    summaries: &crate::uniqueness::CallSummaries,
) -> Vec<(usize, usize, Local)> {
    use crate::uniqueness::{Point, Uniqueness};

    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); body.blocks.len()];
    for (bi, block) in body.blocks.iter().enumerate() {
        for succ in successor_indices(&block.terminator) {
            if let Some(list) = preds.get_mut(succ) {
                list.push(bi);
            }
        }
    }
    let mut candidates = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        for (i, stmt) in block.stmts.iter().enumerate() {
            let StatementKind::Assign {
                place: sink,
                rvalue: Rvalue::CallIntrinsic { name, args },
            } = &stmt.kind
            else {
                continue;
            };
            let Some(kind) = carrier_kind_of_retain(name) else {
                continue;
            };
            let [Operand::Copy(retained)] = args.as_slice() else {
                continue;
            };
            if !sink.projection.is_empty() || !retained.projection.is_empty() {
                continue;
            }
            let Some(carrier) = payload_carrier(body, &preds, bi, i, retained.local) else {
                continue;
            };
            candidates.push((bi, i, carrier, kind));
        }
    }
    if candidates.is_empty() {
        return Vec::new();
    }
    let facts = crate::uniqueness::analyze(body, tcx, summaries);
    let mut out = Vec::new();
    for (bi, i, carrier, kind) in candidates {
        let ci = carrier.0 as usize;
        if ci <= body.arity as usize || ci >= body.locals.len() || body.locals[ci].region {
            continue;
        }
        let point = Point {
            block: body.blocks[bi].id,
            stmt: i,
        };
        if facts.at(point, carrier) == Uniqueness::Borrowed || facts.live_after(point, carrier) {
            continue;
        }
        let place = Place::local(carrier);
        let gives_back = |stmt: &Statement| -> ShareStep {
            let StatementKind::Assign {
                place: dest,
                rvalue,
            } = &stmt.kind
            else {
                return ShareStep::Untouched;
            };
            if let Rvalue::CallIntrinsic { name, args } = rvalue
                && let Some(Operand::Copy(released)) = args.first()
                && released.local == carrier
            {
                let constant = |op: Option<&Operand>| match op {
                    Some(Operand::Const(ConstValue::Int(n))) => Some(*n),
                    _ => None,
                };
                if *name == "gos_rt_result_payload_release"
                    && released.projection.is_empty()
                    && let (Some(ok), Some(err)) = (constant(args.get(1)), constant(args.get(2)))
                    && [ok, err].iter().all(|&k| k == 0 || k == kind)
                    && (ok == kind || err == kind)
                {
                    return ShareStep::Released;
                }
                return ShareStep::Ended;
            }
            if dest.local == carrier {
                return ShareStep::Ended;
            }
            ShareStep::Untouched
        };
        if released_on_every_path_by(body, bi, i + 1, &place, gives_back) {
            out.push((bi, i, carrier));
        }
    }
    out
}

/// The releases that give back a share the retain `name` takes.
fn paired_releases(name: &str) -> &'static [&'static str] {
    match name {
        "gos_rt_vec_retain" => &["gos_rt_vec_free"],
        "gos_rt_str_retain_typed" | "gos_rt_str_retain" => {
            &["gos_rt_str_free_typed", "gos_rt_str_free"]
        }
        "gos_rt_rc_retain" => &["gos_rt_rc_release"],
        "gos_rt_map_field_clone" => &["gos_rt_map_field_release", "gos_rt_map_free"],
        _ => &[],
    }
}

/// `true` when `inner` is `outer` or lies inside it.
fn contains_place(outer: &Place, inner: &Place) -> bool {
    outer.local == inner.local
        && outer.projection.len() <= inner.projection.len()
        && outer
            .projection
            .iter()
            .zip(&inner.projection)
            .all(|(x, y)| x == y)
}

/// `true` when `a` and `b` name overlapping storage: one is the other or
/// lies inside it.
fn places_overlap(a: &Place, b: &Place) -> bool {
    a.local == b.local && a.projection.iter().zip(&b.projection).all(|(x, y)| x == y)
}

/// What a statement does to the share held at `place`.
enum ShareStep {
    /// Gives the share back.
    Released,
    /// Overwrites or otherwise ends the share without giving it back here.
    Ended,
    /// Leaves it alone.
    Untouched,
}

fn statement_share_step(stmt: &Statement, place: &Place, releases: &[&str]) -> ShareStep {
    let StatementKind::Assign {
        place: dest,
        rvalue,
    } = &stmt.kind
    else {
        return ShareStep::Untouched;
    };
    if let Rvalue::CallIntrinsic { name, args } = rvalue
        && is_rc_release_name(name)
        && let Some(Operand::Copy(released)) = args.first()
        && places_overlap(released, place)
    {
        return if released == place && releases.contains(name) {
            ShareStep::Released
        } else {
            ShareStep::Ended
        };
    }
    if places_overlap(dest, place) {
        return ShareStep::Ended;
    }
    ShareStep::Untouched
}

/// Whether the share held at `place` is given back on every path from
/// statement `from` of block `block`, before anything overwrites it or the
/// function returns.
///
/// A binding that owns its share is released at the end of its life; a view
/// of storage something else owns (an element read, a borrowed field) is not.
/// Only an owned share can move to a new holder.
fn released_on_every_path(
    body: &Body,
    block: usize,
    from: usize,
    place: &Place,
    releases: &[&str],
) -> bool {
    released_on_every_path_by(body, block, from, place, |stmt| {
        statement_share_step(stmt, place, releases)
    })
}

/// [`released_on_every_path`] with `step` saying what each statement does to
/// the share held at `place`.
fn released_on_every_path_by(
    body: &Body,
    block: usize,
    from: usize,
    place: &Place,
    step: impl Fn(&Statement) -> ShareStep,
) -> bool {
    // `Some(answer)` when the block settles the question itself, `None` when
    // it falls through to its successors.
    let scan = |bi: usize, start: usize| -> Option<bool> {
        let b = &body.blocks[bi];
        for stmt in b.stmts.iter().skip(start) {
            match step(stmt) {
                ShareStep::Released => return Some(true),
                ShareStep::Ended => return Some(false),
                ShareStep::Untouched => {}
            }
        }
        match &b.terminator {
            Terminator::Return => Some(false),
            Terminator::Unreachable | Terminator::Panic { .. } => Some(true),
            Terminator::Call { destination, .. } if places_overlap(destination, place) => {
                Some(false)
            }
            Terminator::Drop { place: dropped, .. } if places_overlap(dropped, place) => {
                Some(false)
            }
            _ => None,
        }
    };
    if let Some(answer) = scan(block, from) {
        return answer;
    }
    // Only blocks reachable from here can decide the answer.
    let n = body.blocks.len();
    let mut reachable: Vec<usize> = Vec::new();
    let mut seen = vec![false; n];
    let mut stack: Vec<usize> = successor_indices(&body.blocks[block].terminator);
    while let Some(bi) = stack.pop() {
        if bi >= n || std::mem::replace(&mut seen[bi], true) {
            continue;
        }
        reachable.push(bi);
        stack.extend(successor_indices(&body.blocks[bi].terminator));
    }
    let whole: Vec<Option<bool>> = (0..n)
        .map(|bi| if seen[bi] { scan(bi, 0) } else { None })
        .collect();
    let succs: Vec<Vec<usize>> = (0..n)
        .map(|bi| {
            if seen[bi] {
                successor_indices(&body.blocks[bi].terminator)
            } else {
                Vec::new()
            }
        })
        .collect();
    let mut must = vec![true; n];
    loop {
        let mut changed = false;
        for &bi in &reachable {
            let value = whole[bi].unwrap_or_else(|| {
                succs[bi]
                    .iter()
                    .all(|&s| must.get(s).copied().unwrap_or(false))
            });
            if value != must[bi] {
                must[bi] = value;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    successor_indices(&body.blocks[block].terminator)
        .into_iter()
        .all(|s| must.get(s).copied().unwrap_or(false))
}

/// The retains [`transfer_last_use_shares`] can drop, with where each
/// source is set to null.
fn find_share_transfers(
    body: &Body,
    tcx: &TyCtxt,
    summaries: &crate::uniqueness::CallSummaries,
) -> Vec<ShareTransfer> {
    use crate::uniqueness::{Point, Uniqueness};

    // Most bodies hold no candidate; the analysis runs for the first one.
    let facts_cell = std::cell::OnceCell::new();
    let facts = || facts_cell.get_or_init(|| crate::uniqueness::analyze(body, tcx, summaries));
    let preds = block_predecessor_counts(body);
    let mut out: Vec<ShareTransfer> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        for (i, stmt) in block.stmts.iter().enumerate() {
            let StatementKind::Assign {
                place: sink,
                rvalue: Rvalue::CallIntrinsic { name, args },
            } = &stmt.kind
            else {
                continue;
            };
            let [Operand::Copy(retained)] = args.as_slice() else {
                continue;
            };
            if !sink.projection.is_empty() || !fields_only(retained) {
                continue;
            }
            let Some((source, before)) = retained_source(block, i, retained) else {
                continue;
            };
            // A source owns one share, so it stands in for one retain of the
            // group after its handoff; the others pay for holders made later.
            if out
                .iter()
                .any(|t| t.block == bi && places_overlap(&t.source, &source))
            {
                continue;
            }
            let root = source.local;
            let ri = root.0 as usize;
            if ri <= body.arity as usize
                || ri >= body.locals.len()
                || body.locals[ri].region
                || !fields_only(&source)
            {
                continue;
            }
            let Some(ty) = crate::uniqueness::place_ty(tcx, body, &source) else {
                continue;
            };
            if !plain_retain_matches(name, tcx, ty) {
                continue;
            }
            let point = Point {
                block: block.id,
                stmt: i,
            };
            if facts().at(point, root) == Uniqueness::Borrowed {
                continue;
            }
            let releases = paired_releases(name);
            let null_at = if before {
                if facts().live_after(point, root)
                    || !released_on_every_path(body, bi, i + 1, &source, releases)
                {
                    continue;
                }
                NullAt::Retain(i)
            } else {
                let Terminator::Call {
                    target: Some(target),
                    ..
                } = &block.terminator
                else {
                    continue;
                };
                let ti = target.0 as usize;
                if ti == bi || preds.get(ti).copied() != Some(1) {
                    continue;
                }
                if facts().live_on_entry(*target, root)
                    || !released_on_every_path(body, ti, 0, &source, releases)
                {
                    continue;
                }
                NullAt::Entry(*target)
            };
            out.push(ShareTransfer {
                block: bi,
                retain: i,
                source,
                null_at,
            });
        }
    }
    out
}

pub(crate) fn block_predecessor_counts(body: &Body) -> Vec<usize> {
    let mut counts = vec![0; body.blocks.len()];
    for block in &body.blocks {
        for succ in successor_indices(&block.terminator) {
            if let Some(slot) = counts.get_mut(succ) {
                *slot += 1;
            }
        }
    }
    counts
}

/// The release that gives back the value a deep-copy helper answers, which is
/// also the one its argument takes, or `None` for any other helper.
fn value_clone_release(name: &str) -> Option<&'static str> {
    match name {
        "gos_rt_vec_clone" => Some("gos_rt_vec_free"),
        "gos_rt_map_clone" => Some("gos_rt_map_free"),
        "gos_rt_set_clone" => Some("gos_rt_set_free"),
        "gos_rt_deque_clone" | "gos_rt_queue_clone" | "gos_rt_stack_clone" => {
            Some("gos_rt_deque_free")
        }
        _ => None,
    }
}

/// Hands a value to the binding that copies it when nothing else can observe
/// the value and nothing reads it again.
///
/// `let b = a` gives `b` a value of its own, which the lowering spells as a
/// deep copy. When `a` is unique at the copy and dead after it, no program
/// can tell the copy from `a` itself:
///
/// ```text
/// b = gos_rt_vec_clone(a)      b = a
///                          ->  a = 0
/// ```
///
/// `b` owns the share `a` held, and every release of `a` that follows reads a
/// null handle. `a` must own that share, released on every path after the
/// copy.
pub(crate) fn move_unique_clones(
    body: &mut Body,
    tcx: &TyCtxt,
    summaries: &crate::uniqueness::CallSummaries,
) -> usize {
    use crate::uniqueness::{Point, Uniqueness};

    let moves: Vec<(usize, Local, Local, BlockId)> = {
        // Most bodies hold no candidate; the analysis runs for the first one.
        let facts_cell = std::cell::OnceCell::new();
        let facts = || facts_cell.get_or_init(|| crate::uniqueness::analyze(body, tcx, summaries));
        let mut out = Vec::new();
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
            let Some(release) = value_clone_release(name) else {
                continue;
            };
            if !destination.projection.is_empty() {
                continue;
            }
            let [Operand::Copy(src)] = args.as_slice() else {
                continue;
            };
            if !src.projection.is_empty() {
                continue;
            }
            let (src, dst) = (src.local, destination.local);
            let (si, di) = (src.0 as usize, dst.0 as usize);
            if src == dst
                || si <= body.arity as usize
                || si >= body.locals.len()
                || di >= body.locals.len()
                || body.locals[si].region
                || body.locals[di].region
                || body.locals[si].ty != body.locals[di].ty
            {
                continue;
            }
            let point = Point {
                block: block.id,
                stmt: block.stmts.len(),
            };
            if facts().at(point, src) != Uniqueness::Unique
                || facts().live_on_entry(*target, src)
                || !released_on_every_path(
                    body,
                    target.0 as usize,
                    0,
                    &Place::local(src),
                    &[release],
                )
            {
                continue;
            }
            out.push((bi, src, dst, *target));
        }
        out
    };
    let count = moves.len();
    for (bi, src, dst, target) in moves {
        let block = &mut body.blocks[bi];
        let span = block.terminator_span.unwrap_or(block.span);
        let inlined = block.terminator_inlined.clone();
        block.terminator = Terminator::Goto { target };
        block.stmts.push(Statement {
            kind: StatementKind::Assign {
                place: Place::local(dst),
                rvalue: Rvalue::Use(Operand::Copy(Place::local(src))),
            },
            span,
            inlined: inlined.clone(),
        });
        block.stmts.push(Statement {
            kind: StatementKind::Assign {
                place: Place::local(src),
                rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
            },
            span,
            inlined,
        });
    }
    count
}

/// The releases that give back a share of a boxed payload's child field of
/// `kind`, or `None` for a kind a box cannot take over.
fn boxed_child_releases(kind: crate::lower::FieldRcKind) -> Option<&'static [&'static str]> {
    match kind {
        crate::lower::FieldRcKind::Rc => Some(&[
            "gos_rt_rc_release",
            "gos_rt_str_free_typed",
            "gos_rt_str_free",
        ]),
        crate::lower::FieldRcKind::Vec => Some(&["gos_rt_vec_free"]),
        _ => None,
    }
}

/// Whether `local`'s children are given back through its child layout
/// somewhere in `body`.
fn releases_through_layout(body: &Body, local: Local) -> bool {
    body.blocks.iter().flat_map(|block| &block.stmts).any(|stmt| {
        matches!(&stmt.kind, StatementKind::Assign {
            rvalue: Rvalue::CallIntrinsic { name, args },
            ..
        } if *name == "gos_rt_aggr_release_children"
            && matches!(args.first(), Some(Operand::Copy(p))
                if p.local == local && p.projection.is_empty()))
    })
}

/// The aggregate a payload store copies, with the layout a box gives it: a
/// payload stored in its node names its fields by the source's own type, so
/// it has no layout to check against them.
fn payload_store_source(kind: &StatementKind) -> Option<(Option<&String>, &Place)> {
    let StatementKind::Assign {
        rvalue: Rvalue::CallIntrinsic { name, args },
        ..
    } = kind
    else {
        return None;
    };
    match (*name, args.as_slice()) {
        ("gos_rt_enum_box_aggr", [_, Operand::Const(ConstValue::Str(meta)), Operand::Copy(src)]) => {
            Some((Some(meta), src))
        }
        ("gos_enum_init_aggr", [_, _, Operand::Copy(src)]) => Some((None, src)),
        _ => None,
    }
}

/// Whether the child layout `meta` gives a box describes exactly the counted
/// and vector fields in `fields`: the box takes over one share per entry, so
/// the entries and the fields the source gives back must be the same set.
fn box_meta_matches_fields(meta: &[i64], fields: &[(Vec<u32>, crate::lower::FieldRcKind)]) -> bool {
    use gossamer_abi::rc::{
        RC_CHILD_KIND_SHIFT, RC_CHILD_RC, RC_CHILD_VEC, RC_KIND_STRUCT, rc_kind,
    };
    let [kind, 1, 0, count, entries @ ..] = meta else {
        return false;
    };
    if rc_kind(*kind) != RC_KIND_STRUCT || usize::try_from(*count) != Ok(entries.len()) {
        return false;
    }
    let mut rc = 0usize;
    let mut vec = 0usize;
    for entry in entries {
        match entry >> RC_CHILD_KIND_SHIFT {
            RC_CHILD_RC => rc += 1,
            RC_CHILD_VEC => vec += 1,
            _ => return false,
        }
    }
    let field_rc = fields
        .iter()
        .filter(|(_, k)| matches!(k, crate::lower::FieldRcKind::Rc))
        .count();
    rc == field_rc && vec == fields.len() - field_rc
}

/// Lets a variant payload's box take the shares its source holds when the
/// box is the source's last use.
///
/// Boxing a multi-slot payload copies the source aggregate's words into a
/// counted cell and retains every child for the cell, while the source keeps
/// its own shares until its fields are released. When nothing reads the
/// source again, those are two shares changing holders:
///
/// ```text
/// b = gos_rt_enum_box_aggr(n, meta, s)       b = gos_rt_enum_box_aggr_take(n, meta, s)
/// (and `gos_enum_init_aggr`, which writes the payload into its node, alike)
/// ...                                    ->  s.f = 0
/// release(s.f)                               ...
///                                            release(s.f)     // a no-op on null
/// ```
///
/// A release that leaves a count above zero is what buffers an object for
/// the cycle collector, so the pair otherwise feeds it every node a recursive
/// constructor builds. Every child field of the source must be released on
/// every path after the box, so the share it gives up is its own, and the
/// box's child layout must name those same fields.
pub(crate) fn move_boxed_payload_sources(
    body: &mut Body,
    tcx: &TyCtxt,
    summaries: &crate::uniqueness::CallSummaries,
) -> usize {
    use crate::uniqueness::{Point, Uniqueness};

    let moves: Vec<(usize, usize, Local, Vec<Vec<u32>>)> = {
        // Most bodies hold no candidate; the analysis runs for the first one.
        let facts_cell = std::cell::OnceCell::new();
        let facts = || facts_cell.get_or_init(|| crate::uniqueness::analyze(body, tcx, summaries));
        let share_cell = std::cell::OnceCell::new();
        let share = || share_cell.get_or_init(|| crate::ownership::ShareFacts::compute(body));
        let mut out = Vec::new();
        for (bi, block) in body.blocks.iter().enumerate() {
            for (i, stmt) in block.stmts.iter().enumerate() {
                let Some((meta, src)) = payload_store_source(&stmt.kind) else {
                    continue;
                };
                let si = src.local.0 as usize;
                if !src.projection.is_empty()
                    || si <= body.arity as usize
                    || si >= body.locals.len()
                    || body.locals[si].region
                    || share().is_goroutine_shared(src.local)
                {
                    continue;
                }
                let fields = crate::lower::aggregate_rc_field_paths(tcx, body.locals[si].ty);
                if fields.is_empty() {
                    continue;
                }
                // A source whose children are also given back through its
                // layout holds counted slots beyond `fields` (a one-word
                // `Option` of a struct among them). The take would move those
                // too, while the layout's release still gives them back.
                if releases_through_layout(body, src.local) {
                    continue;
                }
                if let Some(meta) = meta {
                    let Some(blob) = tcx.rc_meta(meta) else {
                        continue;
                    };
                    if !box_meta_matches_fields(blob, &fields) {
                        continue;
                    }
                }
                let point = Point {
                    block: block.id,
                    stmt: i,
                };
                if facts().at(point, src.local) == Uniqueness::Borrowed
                    || facts().live_after(point, src.local)
                {
                    continue;
                }
                let owned = fields.iter().all(|(path, kind)| {
                    let place = Place {
                        local: src.local,
                        projection: path.iter().map(|f| Projection::Field(*f)).collect(),
                    };
                    boxed_child_releases(*kind).is_some_and(|releases| {
                        released_on_every_path(body, bi, i + 1, &place, releases)
                    })
                });
                if owned {
                    out.push((
                        bi,
                        i,
                        src.local,
                        fields.into_iter().map(|(path, _)| path).collect(),
                    ));
                }
            }
        }
        out
    };
    let count = moves.len();
    // Later statements of a block first, so each insertion leaves the
    // indices still to be visited where they were found.
    for (bi, i, src, paths) in moves.into_iter().rev() {
        let block = &mut body.blocks[bi];
        let (span, inlined) = (block.stmts[i].span, block.stmts[i].inlined.clone());
        if let StatementKind::Assign {
            rvalue: Rvalue::CallIntrinsic { name, .. },
            ..
        } = &mut block.stmts[i].kind
        {
            *name = if *name == "gos_enum_init_aggr" {
                "gos_enum_init_aggr_take"
            } else {
                "gos_rt_enum_box_aggr_take"
            };
        }
        let zeroes = paths.into_iter().map(|path| Statement {
            kind: StatementKind::Assign {
                place: Place {
                    local: src,
                    projection: path.into_iter().map(Projection::Field).collect(),
                },
                rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
            },
            span,
            inlined: inlined.clone(),
        });
        let after = i + 1;
        block.stmts.splice(after..after, zeroes);
    }
    count
}

/// Moves a boxed variant payload's child shares to the binding that unpacks
/// it when the unpacking is the carrier's last read.
///
/// Unpacking a multi-slot payload copies the box's words into the binding and
/// retains every child for it, while the box keeps its own shares until the
/// carrier is released. When nothing reads the carrier again, those are one
/// set of shares changing holders:
///
/// ```text
/// v = gos_rt_result_payload(c)           v = gos_rt_result_payload(c)
/// retain(v.f)                        ->  t = gos_rt_option_slot_take(c)
/// retain(v.g)                            if t == 0 { retain(v.f); retain(v.g) }
/// ...                                    ...
/// gos_rt_option_slot_release(c)          gos_rt_option_slot_release(c)  // a no-op once taken
/// ```
///
/// The take frees the box when nothing else holds it, leaving each child at
/// the count it had, so a vector the binding then writes is its own and is
/// not copied. A payload in region storage is not a counted box, and the
/// retains still run for it. The binding's counted fields must be exactly the
/// vectors and counted values the retains name, and the carrier must give its
/// box back on every path after the unpacking, so the shares taken are its
/// own.
pub(crate) fn take_boxed_payload_children(
    body: &mut Body,
    tcx: &TyCtxt,
    summaries: &crate::uniqueness::CallSummaries,
) -> usize {
    let Some(i64_ty) = tcx.interned(&TyKind::Int(gossamer_types::IntTy::I64)) else {
        return 0;
    };
    let mut takes = find_boxed_payload_takes(body, tcx, summaries);
    takes.sort_unstable_by_key(|&(block, at, _, _)| (block, at));
    let count = takes.len();
    // Later statements first, so a split leaves the earlier indices in place.
    for (bi, at, retains, carrier) in takes.into_iter().rev() {
        let flag = Local(u32::try_from(body.locals.len()).unwrap_or(u32::MAX));
        body.locals.push(LocalDecl {
            ty: i64_ty,
            debug_name: None,
            mutable: false,
            region: false,
        });
        let retain_id = BlockId(u32::try_from(body.blocks.len()).unwrap_or(u32::MAX));
        let rest_id = BlockId(retain_id.0 + 1);
        let block = &mut body.blocks[bi];
        let rest = block.stmts.split_off(at + retains);
        let retained = block.stmts.split_off(at);
        let (span, inlined) = (retained[0].span, retained[0].inlined.clone());
        block.stmts.push(Statement {
            kind: StatementKind::Assign {
                place: Place::local(flag),
                rvalue: Rvalue::CallIntrinsic {
                    name: "gos_rt_option_slot_take",
                    args: vec![Operand::Copy(Place::local(carrier))],
                },
            },
            span,
            inlined,
        });
        let terminator = std::mem::replace(
            &mut block.terminator,
            Terminator::SwitchInt {
                discriminant: Operand::Copy(Place::local(flag)),
                arms: vec![(0, retain_id)],
                default: rest_id,
            },
        );
        let (block_span, terminator_span, terminator_inlined) = (
            block.span,
            block.terminator_span.take(),
            block.terminator_inlined.take(),
        );
        body.blocks.push(BasicBlock {
            id: retain_id,
            stmts: retained,
            terminator: Terminator::Goto { target: rest_id },
            span: block_span,
            terminator_span: None,
            terminator_inlined: None,
        });
        body.blocks.push(BasicBlock {
            id: rest_id,
            stmts: rest,
            terminator,
            span: block_span,
            terminator_span,
            terminator_inlined,
        });
    }
    count
}

/// The unpackings [`take_boxed_payload_children`] rewrites: the block holding
/// the retains, the index of the first, how many follow, and the carrier. The
/// retains follow the unpacking in its block, or open the one block it jumps
/// to when nothing else jumps there.
fn find_boxed_payload_takes(
    body: &Body,
    tcx: &TyCtxt,
    summaries: &crate::uniqueness::CallSummaries,
) -> Vec<(usize, usize, usize, Local)> {
    use crate::lower::FieldRcKind;
    use crate::uniqueness::{Point, Uniqueness};

    let facts_cell = std::cell::OnceCell::new();
    let facts = || facts_cell.get_or_init(|| crate::uniqueness::analyze(body, tcx, summaries));
    let preds = block_predecessor_counts(body);
    let not_nop = |stmt: &Statement| !matches!(stmt.kind, StatementKind::Nop);
    let mut out = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        for (i, stmt) in block.stmts.iter().enumerate() {
            let StatementKind::Assign {
                place: binding,
                rvalue:
                    Rvalue::CallIntrinsic {
                        name: "gos_rt_result_payload",
                        args,
                    },
            } = &stmt.kind
            else {
                continue;
            };
            let [Operand::Copy(carrier)] = args.as_slice() else {
                continue;
            };
            let ci = carrier.local.0 as usize;
            if !binding.projection.is_empty()
                || !carrier.projection.is_empty()
                || binding.local == carrier.local
                || ci <= body.arity as usize
                || ci >= body.locals.len()
                || body.locals[ci].region
                || body.locals[binding.local.0 as usize].region
            {
                continue;
            }
            let ty = body.locals[binding.local.0 as usize].ty;
            let fields = crate::lower::aggregate_rc_field_paths(tcx, ty);
            if fields.is_empty()
                || !fields
                    .iter()
                    .all(|(_, kind)| matches!(kind, FieldRcKind::Rc | FieldRcKind::Vec))
            {
                continue;
            }
            let paths: Vec<Vec<u32>> = fields.iter().map(|(path, _)| path.clone()).collect();
            if !children_all_listed(tcx, ty, &mut Vec::new(), &paths) {
                continue;
            }
            let (rb, start) = match block.stmts[i + 1..].iter().position(not_nop) {
                Some(offset) => (bi, i + 1 + offset),
                None => match &block.terminator {
                    Terminator::Goto { target }
                        if target.0 as usize != bi
                            && preds.get(target.0 as usize).copied() == Some(1) =>
                    {
                        let ti = target.0 as usize;
                        let Some(first) = body.blocks[ti].stmts.iter().position(not_nop) else {
                            continue;
                        };
                        (ti, first)
                    }
                    _ => continue,
                },
            };
            let Some(retains) = body.blocks[rb].stmts.get(start..start + fields.len()) else {
                continue;
            };
            if !retains_cover_fields(retains, binding.local, &fields) {
                continue;
            }
            let at = Point {
                block: block.id,
                stmt: i,
            };
            let last = Point {
                block: body.blocks[rb].id,
                stmt: start + fields.len() - 1,
            };
            if facts().at(at, carrier.local) == Uniqueness::Borrowed
                || facts().live_after(last, carrier.local)
            {
                continue;
            }
            let gives_back = |stmt: &Statement| slot_release_step(stmt, carrier.local);
            if released_on_every_path_by(body, rb, start + fields.len(), carrier, gives_back) {
                out.push((rb, start, fields.len(), carrier.local));
            }
        }
    }
    out
}

/// Whether `retains` take one share of each field in `fields` of `binding`,
/// each by the retain that counts the field's storage, and nothing else.
fn retains_cover_fields(
    retains: &[Statement],
    binding: Local,
    fields: &[(Vec<u32>, crate::lower::FieldRcKind)],
) -> bool {
    use crate::lower::FieldRcKind;

    let mut seen = vec![false; fields.len()];
    retains.iter().all(|retain| {
        let StatementKind::Assign {
            place: sink,
            rvalue: Rvalue::CallIntrinsic { name, args },
        } = &retain.kind
        else {
            return false;
        };
        let [Operand::Copy(retained)] = args.as_slice() else {
            return false;
        };
        if !sink.projection.is_empty() || retained.local != binding {
            return false;
        }
        let Some(at) = fields.iter().position(|(path, _)| {
            retained.projection.len() == path.len()
                && retained
                    .projection
                    .iter()
                    .zip(path)
                    .all(|(p, f)| matches!(p, Projection::Field(g) if g == f))
        }) else {
            return false;
        };
        let names_kind = match fields[at].1 {
            FieldRcKind::Vec => *name == "gos_rt_vec_retain",
            FieldRcKind::Rc => matches!(
                *name,
                "gos_rt_rc_retain" | "gos_rt_str_retain_typed" | "gos_rt_str_retain"
            ),
            _ => false,
        };
        names_kind && !std::mem::replace(&mut seen[at], true)
    })
}

/// How `stmt` treats the boxed payload `carrier` holds: a slot release gives
/// it back, and any other call on the carrier or write to it ends it.
fn slot_release_step(stmt: &Statement, carrier: Local) -> ShareStep {
    let StatementKind::Assign {
        place: dest,
        rvalue,
    } = &stmt.kind
    else {
        return ShareStep::Untouched;
    };
    if let Rvalue::CallIntrinsic { name, args } = rvalue
        && let Some(Operand::Copy(released)) = args.first()
        && released.local == carrier
    {
        return if released.projection.is_empty()
            && matches!(
                *name,
                "gos_rt_option_slot_release"
                    | "gos_rt_option_slot_release_ok"
                    | "gos_rt_option_slot_release_err"
            ) {
            ShareStep::Released
        } else {
            ShareStep::Ended
        };
    }
    if dest.local == carrier {
        return ShareStep::Ended;
    }
    ShareStep::Untouched
}

/// The releases that give back a share of a pushed element's child field of
/// `kind`, or `None` for a kind a vector's copy cannot take over.
fn pushed_child_releases(kind: crate::lower::FieldRcKind) -> Option<&'static [&'static str]> {
    match kind {
        crate::lower::FieldRcKind::Rc | crate::lower::FieldRcKind::Vec => {
            boxed_child_releases(kind)
        }
        crate::lower::FieldRcKind::Map => Some(&["gos_rt_map_field_release"]),
        crate::lower::FieldRcKind::Set => Some(&["gos_rt_set_field_release"]),
        crate::lower::FieldRcKind::Deque => Some(&["gos_rt_deque_field_release"]),
        crate::lower::FieldRcKind::Heap => Some(&["gos_rt_bheap_field_release"]),
        _ => None,
    }
}

/// Whether `ty` is a struct or tuple of at least two fields, which a push
/// hands over by the address of its slots.
fn pushed_by_address(tcx: &TyCtxt, ty: Ty) -> bool {
    if !tcx.elem_is_addressed_aggregate(ty) {
        return false;
    }
    match tcx.kind_of(ty) {
        TyKind::Tuple(elems) => elems.len() >= 2,
        TyKind::Adt { def, .. } => tcx.struct_field_tys(*def).is_some_and(|f| f.len() >= 2),
        _ => false,
    }
}

/// Whether every heap child of `ty`, reached from `prefix`, is a field the
/// drop pass releases on its own (one of `listed`), so the fields a push
/// moves are all the shares the element holds.
fn children_all_listed(tcx: &TyCtxt, ty: Ty, prefix: &mut Vec<u32>, listed: &[Vec<u32>]) -> bool {
    if listed.iter().any(|path| path == prefix) || tcx.scalar_leaves_only(ty) {
        return true;
    }
    let fields: Vec<Ty> = match tcx.kind_of(ty) {
        TyKind::Tuple(elems) => elems.clone(),
        TyKind::Adt { def, .. } => match tcx.struct_field_tys(*def) {
            Some(fields) => fields.to_vec(),
            None => return false,
        },
        _ => return false,
    };
    fields.into_iter().enumerate().all(|(i, field)| {
        prefix.push(u32::try_from(i).unwrap_or(u32::MAX));
        let covered = children_all_listed(tcx, field, prefix, listed);
        prefix.pop();
        covered
    })
}

/// Whether some release other than a field release in `allowed` names `src`:
/// a release of the whole aggregate gives back children the push would move.
fn released_otherwise(body: &Body, src: Local, allowed: &[(Place, &[&str])]) -> bool {
    body.blocks.iter().flat_map(|b| &b.stmts).any(|stmt| {
        let StatementKind::Assign {
            rvalue: Rvalue::CallIntrinsic { name, args },
            ..
        } = &stmt.kind
        else {
            return false;
        };
        if !(is_rc_release_name(name) || crate::uniqueness::is_release_intrinsic(name)) {
            return false;
        }
        args.iter().any(|arg| {
            matches!(arg, Operand::Copy(p) if p.local == src)
                && !allowed.iter().any(|(place, names)| {
                    matches!(arg, Operand::Copy(p) if p == place) && names.contains(name)
                })
        })
    })
}

/// The paths of a pushed element's child fields, and each field's place with
/// the releases that give its share back.
type PushedChildren = (Vec<Vec<u32>>, Vec<(Place, &'static [&'static str])>);

/// The child fields a push of `src` can hand over, or `None` when the element
/// holds a share no field release accounts for.
fn pushed_child_fields(body: &Body, tcx: &TyCtxt, src: Local) -> Option<PushedChildren> {
    let ty = body.locals[src.0 as usize].ty;
    let fields = crate::lower::aggregate_rc_field_paths(tcx, ty);
    let listed: Vec<Vec<u32>> = fields.iter().map(|(path, _)| path.clone()).collect();
    if fields.is_empty() || !children_all_listed(tcx, ty, &mut Vec::new(), &listed) {
        return None;
    }
    let allowed = fields
        .iter()
        .map(|(path, kind)| {
            let place = Place {
                local: src,
                projection: path.iter().map(|f| Projection::Field(*f)).collect(),
            };
            pushed_child_releases(*kind).map(|names| (place, names))
        })
        .collect::<Option<Vec<_>>>()?;
    (!released_otherwise(body, src, &allowed)).then_some((listed, allowed))
}

/// Lets a vector take the children of an aggregate pushed onto it when the
/// push is the aggregate's last use.
///
/// A push copies the element's words into the vector, which then takes
/// shares of its own of every child: a retain for a counted child and a
/// whole copy for a map, set, deque, or heap, which carry no count. The
/// source keeps its own until its fields are released. When nothing reads
/// the source again, those are the same children changing holders:
///
/// ```text
/// gos_rt_vec_push(v, s)          gos_rt_vec_push_take(v, s)
/// ...                        ->  s.f = 0
/// release(s.f)                   ...
///                                release(s.f)     // a no-op on null
/// ```
///
/// Every child field of the source must be released on every path after the
/// push, so the shares it gives up are its own.
pub(crate) fn move_pushed_aggregate_children(
    body: &mut Body,
    tcx: &TyCtxt,
    summaries: &crate::uniqueness::CallSummaries,
) -> usize {
    use crate::uniqueness::{Point, Uniqueness};

    let preds = block_predecessor_counts(body);
    let moves: Vec<(usize, BlockId, Local, Vec<Vec<u32>>)> = {
        // Most bodies hold no candidate; the analysis runs for the first one.
        let facts_cell = std::cell::OnceCell::new();
        let facts = || facts_cell.get_or_init(|| crate::uniqueness::analyze(body, tcx, summaries));
        let share_cell = std::cell::OnceCell::new();
        let share = || share_cell.get_or_init(|| crate::ownership::ShareFacts::compute(body));
        let mut out = Vec::new();
        for (bi, block) in body.blocks.iter().enumerate() {
            let Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                args,
                target: Some(target),
                ..
            } = &block.terminator
            else {
                continue;
            };
            if !matches!(name.as_str(), "gos_rt_vec_push" | "gos_rt_vec_push_owned") {
                continue;
            }
            let [Operand::Copy(vec), Operand::Copy(src)] = args.as_slice() else {
                continue;
            };
            let si = src.local.0 as usize;
            let ti = target.0 as usize;
            if !src.projection.is_empty()
                || vec.local == src.local
                || si <= body.arity as usize
                || si >= body.locals.len()
                || body.locals[si].region
                || share().is_goroutine_shared(src.local)
                || ti == bi
                || preds.get(ti).copied() != Some(1)
                || !pushed_by_address(tcx, body.locals[si].ty)
            {
                continue;
            }
            let Some((listed, allowed)) = pushed_child_fields(body, tcx, src.local) else {
                continue;
            };
            let point = Point {
                block: block.id,
                stmt: block.stmts.len(),
            };
            if facts().at(point, src.local) == Uniqueness::Borrowed
                || facts().live_on_entry(*target, src.local)
            {
                continue;
            }
            let owned = allowed
                .iter()
                .all(|(place, releases)| released_on_every_path(body, ti, 0, place, releases));
            if owned {
                out.push((bi, *target, src.local, listed));
            }
        }
        out
    };
    let count = moves.len();
    for (bi, target, src, paths) in moves {
        let block = &mut body.blocks[bi];
        let span = block.terminator_span.unwrap_or(block.span);
        let inlined = block.terminator_inlined.clone();
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            ..
        } = &mut block.terminator
        {
            *name = "gos_rt_vec_push_take".to_string();
        }
        let zeroes: Vec<Statement> = paths
            .into_iter()
            .map(|path| Statement {
                kind: StatementKind::Assign {
                    place: Place {
                        local: src,
                        projection: path.into_iter().map(Projection::Field).collect(),
                    },
                    rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                },
                span,
                inlined: inlined.clone(),
            })
            .collect();
        let entry = &mut body.blocks[target.0 as usize].stmts;
        entry.splice(0..0, zeroes);
    }
    count
}

static UNIQUENESS_REPORT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Makes the compiler name, on stderr, each function whose reference-count
/// traffic uniqueness removed, with what it removed.
pub fn enable_uniqueness_report() {
    UNIQUENESS_REPORT.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Prints `report` for `function` when the report is enabled and it removed
/// anything.
pub(crate) fn record_uniqueness(function: &str, report: UniquenessReport) {
    if UNIQUENESS_REPORT.load(std::sync::atomic::Ordering::Relaxed)
        && report != UniquenessReport::default()
    {
        eprintln!(
            "uniqueness: {function}: {} share(s) transferred, {} clone(s) moved",
            report.shares_transferred, report.clones_moved
        );
    }
}

/// Hands a channel the shares of the struct or tuple it is sent when the send
/// is that value's last use:
///
/// ```text
/// gos_rt_chan_send(c, v)               gos_rt_chan_send_take(c, v)
/// ...                              ->  v.f = 0, v.g = 0
/// release(v.f), release(v.g)           release(v.f), release(v.g)   (no-ops)
/// ```
///
/// The send copies the value into the channel; `_take` makes that copy adopt
/// the value's shares instead of taking new ones. `v` must give back each
/// counted field it holds on every path after the send, reading nothing of
/// itself first, so those shares are its own and nothing reads them again.
pub(crate) fn move_sent_aggregates(body: &mut Body, tcx: &TyCtxt) -> usize {
    let mut moves: Vec<(usize, Vec<Place>)> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(callee)),
            args,
            target: Some(_),
            ..
        } = &block.terminator
        else {
            continue;
        };
        let [_, Operand::Copy(sent)] = args.as_slice() else {
            continue;
        };
        if callee != "gos_rt_chan_send" || !sent.projection.is_empty() {
            continue;
        }
        let local = sent.local;
        let index = local.0 as usize;
        if index <= body.arity as usize || index >= body.locals.len() {
            continue;
        }
        let ty = body.locals[index].ty;
        let aggregate = match tcx.kind_of(ty) {
            gossamer_types::TyKind::Tuple(_) => true,
            gossamer_types::TyKind::Adt { def, .. } => {
                !matches!(tcx.def_name(*def), Some("Option" | "Result"))
            }
            _ => false,
        };
        if !aggregate || tcx.aggr_copy_meta(ty).is_none() || body.locals[index].region {
            continue;
        }
        let Some(fields) = released_fields(body, local) else {
            continue;
        };
        let mut paths = Vec::with_capacity(fields.len());
        for place in &fields {
            let path: Option<Vec<u32>> = place
                .projection
                .iter()
                .map(|step| match step {
                    crate::ir::Projection::Field(index) => Some(*index),
                    _ => None,
                })
                .collect();
            match path {
                Some(path) => paths.push(path),
                None => break,
            }
        }
        // The channel's copy takes every share the value holds, so each of
        // its heap children must be a field this frame gives back itself.
        if fields.is_empty()
            || paths.len() != fields.len()
            || !children_all_listed(tcx, ty, &mut Vec::new(), &paths)
            || !sent_value_ends_released(body, bi, local, &fields)
        {
            continue;
        }
        moves.push((bi, fields));
    }
    let count = moves.len();
    for (bi, fields) in moves {
        let span = body.blocks[bi].span;
        let id = BlockId(u32::try_from(body.blocks.len()).unwrap_or(u32::MAX));
        let Terminator::Call {
            callee, target, ..
        } = &mut body.blocks[bi].terminator
        else {
            continue;
        };
        *callee = Operand::Const(ConstValue::Str("gos_rt_chan_send_take".to_string()));
        let Some(after) = *target else {
            continue;
        };
        *target = Some(id);
        let stmts = fields
            .into_iter()
            .map(|place| Statement {
                kind: StatementKind::Assign {
                    place,
                    rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                },
                span,
                inlined: InlineChain::default(),
            })
            .collect();
        body.blocks.push(BasicBlock {
            id,
            stmts,
            terminator: Terminator::Goto { target: after },
            span,
            terminator_span: None,
            terminator_inlined: InlineChain::default(),
        });
    }
    count
}

/// The releases of one counted word, which a field set to null makes do
/// nothing. A carrier's or an aggregate's release reads more than one word.
const PLAIN_FIELD_RELEASES: &[&str] = &[
    "gos_rt_rc_release",
    "gos_rt_vec_free",
    "gos_rt_str_free",
    "gos_rt_str_free_typed",
    "gos_rt_map_free",
    "gos_rt_set_free",
    "gos_rt_deque_free",
    "gos_rt_map_field_release",
    "gos_rt_set_field_release",
    "gos_rt_deque_field_release",
    "gos_rt_bheap_field_release",
];

/// The fields of `local` some release in `body` gives back, which is what
/// the drop passes found the local owns, or `None` when one of them is
/// released in a way a null field does not make a no-op, or the local is
/// released whole.
fn released_fields(body: &Body, local: Local) -> Option<Vec<Place>> {
    let mut fields: Vec<Place> = Vec::new();
    for stmt in body.blocks.iter().flat_map(|b| b.stmts.iter()) {
        if let StatementKind::Assign {
            rvalue: Rvalue::CallIntrinsic { name, args },
            ..
        } = &stmt.kind
            && crate::uniqueness::is_release_intrinsic(name)
            && let Some(Operand::Copy(place)) = args.first()
            && place.local == local
        {
            if place.projection.is_empty() || !PLAIN_FIELD_RELEASES.contains(name) {
                return None;
            }
            if !fields.contains(place) {
                fields.push(place.clone());
            }
        }
    }
    Some(fields)
}

/// Whether every path from the end of block `send` gives back each of
/// `fields` before `local` is read, overwritten whole, or the body returns,
/// with nothing but those releases mentioning `local` on the way.
fn sent_value_ends_released(body: &Body, send: usize, local: Local, fields: &[Place]) -> bool {
    let n = body.blocks.len();
    let full: u64 = if fields.len() >= 64 {
        return false;
    } else {
        (1u64 << fields.len()) - 1
    };
    let release_bit = |stmt: &Statement| -> Option<u64> {
        let StatementKind::Assign {
            rvalue: Rvalue::CallIntrinsic { name, args },
            ..
        } = &stmt.kind
        else {
            return None;
        };
        if !crate::uniqueness::is_release_intrinsic(name) {
            return None;
        }
        let Some(Operand::Copy(place)) = args.first() else {
            return None;
        };
        fields.iter().position(|f| f == place).map(|i| 1u64 << i)
    };
    let whole_assign = |stmt: &Statement| {
        matches!(&stmt.kind, StatementKind::Assign { place, .. }
            if place.local == local && place.projection.is_empty())
    };
    let mut seen: std::collections::HashSet<(usize, u64)> = std::collections::HashSet::new();
    let mut stack: Vec<(usize, u64)> = successor_indices(&body.blocks[send].terminator)
        .into_iter()
        .map(|s| (s, 0))
        .collect();
    while let Some((bi, mut released)) = stack.pop() {
        if bi >= n || !seen.insert((bi, released)) {
            continue;
        }
        let block = &body.blocks[bi];
        let mut settled = false;
        for stmt in &block.stmts {
            if let Some(bit) = release_bit(stmt) {
                released |= bit;
                if released == full {
                    settled = true;
                    break;
                }
            } else if whole_assign(stmt) || stmt_mentions_local(stmt, local) {
                return false;
            }
        }
        if settled {
            continue;
        }
        match &block.terminator {
            Terminator::Unreachable | Terminator::Panic { .. } | Terminator::Resume => {}
            Terminator::Return => return false,
            terminator if terminator_mentions_local(terminator, local) => return false,
            terminator => {
                stack.extend(
                    successor_indices(terminator)
                        .into_iter()
                        .map(|s| (s, released)),
                );
            }
        }
    }
    true
}
