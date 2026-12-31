/// The release that gives back the share `retain` books, for the accounting
/// calls a copy's drop schedule emits per counted part.
fn share_release_of(retain: &str) -> Option<&'static str> {
    Some(match retain {
        "gos_rt_str_retain_typed" => "gos_rt_str_free_typed",
        "gos_rt_rc_retain" => "gos_rt_rc_release",
        "gos_rt_vec_retain" => "gos_rt_vec_free",
        "gos_rt_aggr_retain_children" => "gos_rt_aggr_release_children",
        "gos_rt_option_slot_retain" => "gos_rt_option_slot_release",
        "gos_rt_option_slot_retain_err" => "gos_rt_option_slot_release_err",
        "gos_rt_result_payload_retain" => "gos_rt_result_payload_release",
        _ => return None,
    })
}

/// One counted part a copy books: the call, the field path below the copy's
/// destination, and the constant arguments after the place.
struct BookedShare {
    at: usize,
    release: &'static str,
    path: Vec<Projection>,
    rest: Vec<Operand>,
}

/// Whether one field path is a prefix of the other, so the two name
/// overlapping storage.
fn paths_overlap(a: &[Projection], b: &[Projection]) -> bool {
    a.iter().zip(b).all(|(x, y)| x == y)
}

/// Whether `stmt` names `local` at a path overlapping `path`, or names it in a
/// way no field path describes (a reference, a deref, an index).
fn touches_overlapping(stmt: &Statement, local: Local, path: &[Projection]) -> bool {
    let mut hit = false;
    let mut check = |p: &Place| {
        if p.local != local {
            return;
        }
        if p.projection.iter().any(|x| !matches!(x, Projection::Field(_)))
            || paths_overlap(&p.projection, path)
        {
            hit = true;
        }
    };
    match &stmt.kind {
        StatementKind::Assign { place, rvalue } => {
            check(place);
            for p in rvalue_places(rvalue) {
                check(p);
            }
        }
        _ => {
            if stmt_mentions_local(stmt, local) {
                hit = true;
            }
        }
    }
    hit
}

/// The places an rvalue reads.
fn rvalue_places(rvalue: &Rvalue) -> Vec<&Place> {
    fn op(o: &Operand) -> Option<&Place> {
        match o {
            Operand::Copy(p) => Some(p),
            _ => None,
        }
    }
    match rvalue {
        Rvalue::Use(o)
        | Rvalue::Cast { operand: o, .. }
        | Rvalue::UnaryOp { operand: o, .. }
        | Rvalue::Repeat { value: o, .. } => {
            op(o).into_iter().collect()
        }
        Rvalue::BinaryOp { lhs, rhs, .. } => op(lhs).into_iter().chain(op(rhs)).collect(),
        Rvalue::CallIntrinsic { args, .. } => args.iter().filter_map(op).collect(),
        Rvalue::Aggregate { operands, .. } => operands.iter().filter_map(op).collect(),
        Rvalue::Ref { place, .. } | Rvalue::Len(place) => vec![place],
        Rvalue::StaticLoad(_) => Vec::new(),
    }
}

/// Cancels the shares a copy books when its source is never read again.
///
/// `dst = src` (or `dst = src.f`) copies the words, and the drop schedule gives
/// `dst` a share of each counted part while `src` keeps its own until its
/// release. When, on every path from the copy, the source's next mention of
/// that storage is the release of exactly those parts, the copy is a move: the
/// destination takes the source's shares, so neither the retains nor the
/// releases run and every count outside the pair stays as it was. A value
/// whose release runs a cleanup keeps its accounting.
pub(crate) fn elide_dead_source_copies(body: &mut Body, tcx: &TyCtxt) {
    let n_blocks = body.blocks.len();
    if n_blocks == 0 {
        return;
    }
    let share = crate::ownership::ShareFacts::compute(body);
    let succs: Vec<Vec<usize>> = body
        .blocks
        .iter()
        .map(|b| successor_indices(&b.terminator))
        .collect();
    let referenced: std::collections::HashSet<Local> = body
        .blocks
        .iter()
        .flat_map(|b| &b.stmts)
        .filter_map(|s| match &s.kind {
            StatementKind::Assign {
                rvalue: Rvalue::Ref { place, .. },
                ..
            } => Some(place.local),
            _ => None,
        })
        .collect();
    let mut cancelled: Vec<(usize, usize)> = Vec::new();
    let mut inserted: Vec<(usize, Statement)> = Vec::new();
    let mut claimed: std::collections::HashSet<(usize, usize)> = std::collections::HashSet::new();
    for bi in 0..n_blocks {
        for si in 0..body.blocks[bi].stmts.len() {
            let StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(src)),
            } = &body.blocks[bi].stmts[si].kind
            else {
                continue;
            };
            if !place.projection.is_empty()
                || src.projection.iter().any(|p| !matches!(p, Projection::Field(_)))
                || place.local == src.local
            {
                continue;
            }
            let (dst, source, base) = (place.local, src.local, src.projection.clone());
            if !copy_can_move(body, tcx, &share, &referenced, source, dst) {
                continue;
            }
            let (booked, at) = booked_shares(&body.blocks[bi].stmts, si, dst, &base);
            if booked.is_empty() {
                continue;
            }
            let Some(SourceReleases {
                at: releases,
                compensate,
            }) = source_releases_on_every_path(
                body,
                &succs,
                (bi, at),
                source,
                &base,
                &booked,
            ) else {
                continue;
            };
            let sites: Vec<(usize, usize)> = booked
                .iter()
                .map(|b| (bi, b.at))
                .chain(releases.iter().flatten().copied())
                .collect();
            if sites.iter().any(|s| claimed.contains(s)) {
                continue;
            }
            claimed.extend(sites.iter().copied());
            for &p in &compensate {
                for &(qb, qi) in &releases[0] {
                    inserted.push((p, body.blocks[qb].stmts[qi].clone()));
                }
            }
            cancelled.extend(sites);
        }
    }
    if !cancelled.is_empty() && std::env::var_os("GOS_RC_ELIDE_STATS").is_some() {
        eprintln!(
            "[rc-elide] {}: moved {} share(s) out of dead copy sources",
            body.name,
            cancelled.len() / 2
        );
    }
    for (bi, si) in cancelled {
        body.blocks[bi].stmts[si].kind = StatementKind::Nop;
    }
    for (bi, stmt) in inserted {
        body.blocks[bi].stmts.push(stmt);
    }
}

/// The release statements of `source` that give back exactly the `booked`
/// parts, when every path from `from` meets a block holding all of them before
/// any other mention of the storage below `base`, before leaving the body
/// normally, and before coming back to the copy; with the blocks that join those paths
/// without passing the copy, which must give the parts back themselves. `None`
/// otherwise.
fn source_releases_on_every_path(
    body: &Body,
    succs: &[Vec<usize>],
    (start_block, start_stmt): (usize, usize),
    source: Local,
    base: &[Projection],
    booked: &[BookedShare],
) -> Option<SourceReleases> {
    // The release of each booked part, matched by call, path and constants.
    let matches_release = |stmt: &Statement| -> Option<usize> {
        let StatementKind::Assign {
            rvalue: Rvalue::CallIntrinsic { name, args },
            ..
        } = &stmt.kind
        else {
            return None;
        };
        let Some(Operand::Copy(p)) = args.first() else {
            return None;
        };
        if p.local != source {
            return None;
        }
        booked.iter().position(|b| {
            b.release == *name && b.path == p.projection && b.rest.as_slice() == &args[1..]
        })
    };
    // Scans one block from `from`: answers the release block's positions when
    // the block holds every booked release, `Err(())` when the block touches
    // the storage otherwise, and `Ok(None)` when it does not mention it.
    let scan = |bi: usize, from: usize| -> Result<Option<Vec<(usize, usize)>>, ()> {
        let stmts = &body.blocks[bi].stmts;
        let mut found: Vec<Option<usize>> = vec![None; booked.len()];
        let mut any = false;
        for (si, stmt) in stmts.iter().enumerate().skip(from) {
            if let Some(k) = matches_release(stmt) {
                if found[k].is_some() {
                    return Err(());
                }
                found[k] = Some(si);
                any = true;
                if found.iter().all(Option::is_some) {
                    return Ok(Some(found.into_iter().flatten().map(|s| (bi, s)).collect()));
                }
                continue;
            }
            if touches_overlapping(stmt, source, base) {
                return Err(());
            }
        }
        if any {
            return Err(());
        }
        if term_mentions_local(&body.blocks[bi].terminator, source) {
            return Err(());
        }
        Ok(None)
    };
    let mut releases: Vec<Vec<(usize, usize)>> = Vec::new();
    let mut seen = vec![false; body.blocks.len()];
    let mut stack: Vec<(usize, usize)> = vec![(start_block, start_stmt)];
    while let Some((bi, from)) = stack.pop() {
        match scan(bi, from) {
            Err(()) => return None,
            Ok(Some(found)) => {
                releases.push(found);
                continue;
            }
            Ok(None) => {}
        }
        let next = &succs[bi];
        if next.is_empty() {
            // Leaving the body without the releases keeps the source's
            // share somewhere this pass cannot see, unless the path ends in a
            // panic, where unwinding gives back what each local holds.
            if matches!(
                body.blocks[bi].terminator,
                Terminator::Return | Terminator::Resume
            ) {
                return None;
            }
            continue;
        }
        for &s in next {
            // Coming back to the copy's block reaches the copy again.
            if s == start_block {
                return None;
            }
            if !seen[s] {
                seen[s] = true;
                stack.push((s, 0));
            }
        }
    }
    if releases.is_empty() {
        return None;
    }
    let ends: Vec<usize> = releases.iter().map(|found| found[0].0).collect();
    // One release past another frees a value stored in between, not the one the
    // copy read.
    let past_a_release: Vec<usize> = ends.iter().flat_map(|&b| succs[b].clone()).collect();
    let reached = reachable_avoiding(succs, &past_a_release, &[start_block]);
    if ends.iter().any(|&b| reached[b]) {
        return None;
    }
    let compensate = if ends.contains(&start_block) {
        Vec::new()
    } else {
        compensating_predecessors(body, succs, start_block, &ends, source, base)?
    };
    Some(SourceReleases {
        at: releases,
        compensate,
    })
}

/// Where a moved source's releases are, each block's together, and the blocks
/// that must give its parts back themselves.
struct SourceReleases {
    at: Vec<Vec<(usize, usize)>>,
    compensate: Vec<usize>,
}

/// The blocks that must give the source's parts back themselves: those outside
/// the copy's paths that lead into one. A path that never made the copy still
/// owes the source's own share, and it can only pay before it joins a path
/// that handed the share over. `None` when such a block has another successor,
/// or could still read the parts once they are given back.
fn compensating_predecessors(
    body: &Body,
    succs: &[Vec<usize>],
    start_block: usize,
    release_blocks: &[usize],
    source: Local,
    base: &[Projection],
) -> Option<Vec<usize>> {
    let on_copy = reachable_avoiding(succs, &succs[start_block], release_blocks);
    let off_copy = reachable_avoiding(succs, &[0], &[start_block]);
    let joined = |b: usize| on_copy[b] || release_blocks.contains(&b);
    let outside = |b: usize| off_copy[b] && !joined(b) && b != start_block;
    let mut compensate = Vec::new();
    let mut joins_early = false;
    for (p, next) in succs.iter().enumerate() {
        if !outside(p) || !next.iter().any(|&b| joined(b)) {
            continue;
        }
        if next.len() != 1 || term_mentions_local(&body.blocks[p].terminator, source) {
            return None;
        }
        joins_early |= !release_blocks.contains(&next[0]);
        compensate.push(p);
    }
    // Between an early join and the release, a path may still use what it read
    // out of the parts without a share of its own.
    let reads = |b: usize| {
        let block = &body.blocks[b];
        block.stmts.iter().any(|stmt| reads_overlapping(stmt, source, base))
            || matches!(&block.terminator, Terminator::Call { args, .. }
                if args.iter().any(|arg| matches!(arg, Operand::Copy(p) if p.local == source)))
    };
    if joins_early && (0..succs.len()).any(|b| outside(b) && reads(b)) {
        return None;
    }
    Some(compensate)
}

/// Whether `stmt` reads the storage of `local` below `base` other than to
/// release it.
fn reads_overlapping(stmt: &Statement, local: Local, base: &[Projection]) -> bool {
    let StatementKind::Assign { rvalue, .. } = &stmt.kind else {
        return stmt_mentions_local(stmt, local);
    };
    let releases = matches!(rvalue, Rvalue::CallIntrinsic { name, .. }
        if name.ends_with("_release") || name.ends_with("_free") || name.ends_with("_free_typed"));
    !releases
        && rvalue_places(rvalue).iter().any(|p| {
            p.local == local
                && (p.projection.iter().any(|x| !matches!(x, Projection::Field(_)))
                    || paths_overlap(&p.projection, base))
        })
}

/// The blocks reachable from `from` on paths that never enter one of `avoided`.
fn reachable_avoiding(succs: &[Vec<usize>], from: &[usize], avoided: &[usize]) -> Vec<bool> {
    let mut seen = vec![false; succs.len()];
    let mut stack: Vec<usize> = from.iter().copied().filter(|b| !avoided.contains(b)).collect();
    for &b in &stack {
        seen[b] = true;
    }
    while let Some(b) = stack.pop() {
        for &s in &succs[b] {
            if !avoided.contains(&s) && !seen[s] {
                seen[s] = true;
                stack.push(s);
            }
        }
    }
    seen
}

/// The shares the drop schedule books for the copy at `si` into `dst`, read
/// from the run of accounting calls right after it, and the position past
/// them. `base` is the field path the copy read from its source.
fn booked_shares(
    stmts: &[Statement],
    si: usize,
    dst: Local,
    base: &[Projection],
) -> (Vec<BookedShare>, usize) {
    let mut booked: Vec<BookedShare> = Vec::new();
    let mut at = si + 1;
    while let Some(next) = next_live_stmt(stmts, at) {
        let StatementKind::Assign {
            rvalue: Rvalue::CallIntrinsic { name, args },
            ..
        } = &stmts[next].kind
        else {
            break;
        };
        let Some(release) = share_release_of(name) else {
            break;
        };
        let Some(Operand::Copy(p)) = args.first() else {
            break;
        };
        if p.local != dst || p.projection.iter().any(|x| !matches!(x, Projection::Field(_))) {
            break;
        }
        let mut path = base.to_vec();
        path.extend(p.projection.iter().cloned());
        booked.push(BookedShare {
            at: next,
            release,
            path,
            rest: args[1..].to_vec(),
        });
        at = next + 1;
    }
    (booked, at)
}

/// Whether a copy from `source` into `dst` may hand the source's shares over:
/// neither is a region local, shared with another goroutine, or a value whose
/// release runs a cleanup, and nothing takes the source's address.
fn copy_can_move(
    body: &Body,
    tcx: &TyCtxt,
    share: &crate::ownership::ShareFacts,
    referenced: &std::collections::HashSet<Local>,
    source: Local,
    dst: Local,
) -> bool {
    let (source_decl, dst_decl) = (&body.locals[source.0 as usize], &body.locals[dst.0 as usize]);
    !(source_decl.region
        || dst_decl.region
        || share.is_goroutine_shared(source)
        || share.is_goroutine_shared(dst)
        || referenced.contains(&source)
        || source.0 as usize <= body.arity as usize
        // The release of a value that runs a cleanup stays where the
        // program placed it.
        || tcx.is_scope_bound(source_decl.ty)
        || tcx.is_scope_bound(dst_decl.ty))
}
