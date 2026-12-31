//! Iterators a function passes on along only some of its paths.

use super::*;

/// One iterator of a function: the variables that name it.
struct Named {
    root: Local,
    names: Vec<Local>,
    /// Variables the iterator is moved into that are freed already.
    freed: Vec<Local>,
}

/// Frees an iterator on each path that neither passes it to a call nor returns
/// it, where another path of the same function does.
///
/// `insert_drops_at_returns` frees the iterators no path passes on. A callee
/// frees the ones passed to it.
pub(crate) fn free_iterators_left_unread(body: &mut Body, tcx: &gossamer_types::TyCtxt) {
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    for iterator in iterators_of(body, tcx) {
        let blocks = body.blocks.len();
        if !(0..blocks).any(|bi| hands_on(body, bi, &iterator)) {
            continue;
        }
        let Some(free) = free_function(body, iterator.root, tcx) else {
            continue;
        };
        let (entry, exit) = holders(body, &iterator);
        // The edges where a path that still has the iterator joins one that
        // has it elsewhere or not at all.
        let mut edges: Vec<(usize, usize, Local)> = Vec::new();
        let mut returns = Vec::new();
        for (bi, block) in body.blocks.iter().enumerate() {
            let Some(held) = held_by(&exit[bi]) else {
                continue;
            };
            if matches!(block.terminator, Terminator::Return) {
                returns.push((bi, held));
            }
            for next in successors_of(&block.terminator) {
                if held_by(&entry[next]).is_none()
                    && !edges.contains(&(bi, next, held))
                    && !read_from(body, next, &iterator)
                {
                    edges.push((bi, next, held));
                }
            }
        }
        for (bi, held) in returns {
            let release = free_of(body, free, held, unit_ty, bi);
            body.blocks[bi].stmts.push(release);
        }
        for (from, to, held) in edges {
            let release = free_of(body, free, held, unit_ty, from);
            let id = BlockId(u32::try_from(body.blocks.len()).expect("block overflow"));
            let target = body.blocks[to].id;
            let mut block = body.blocks[from].clone();
            block.id = id;
            block.stmts = vec![release];
            block.terminator = Terminator::Goto { target };
            body.blocks.push(block);
            retarget(&mut body.blocks[from].terminator, target, id);
        }
    }
}

/// Frees iterators when a panic lands before the call they are passed to, as in
/// `let it = xs.iter(); check(); it.sum()`.
///
/// The call takes a copy of the variable. A release of the variable follows the
/// copy, and then the variable becomes null. The unwind pass reads that release
/// as the point where the variable stops having the iterator. Returns the variables those releases write, for
/// [`remove_marker_releases`].
pub(crate) fn mark_iterators_passed_on(
    body: &mut Body,
    tcx: &gossamer_types::TyCtxt,
) -> Vec<Local> {
    let mut markers = Vec::new();
    let Some(unit_ty) = tcx.unit_interned() else {
        return markers;
    };
    for iterator in iterators_of(body, tcx) {
        let Some(free) = free_function(body, iterator.root, tcx) else {
            continue;
        };
        for bi in 0..body.blocks.len() {
            let Terminator::Call { callee, args, .. } = &body.blocks[bi].terminator else {
                continue;
            };
            if matches!(callee, Operand::Const(ConstValue::Str(name))
                if name.starts_with("gos_rt_lazy_iter_next_"))
            {
                continue;
            }
            let passed: Vec<usize> = (0..args.len())
                .filter(|&at| {
                    matches!(&args[at], Operand::Copy(place)
                        if place.projection.is_empty() && iterator.names.contains(&place.local))
                })
                .collect();
            let [at] = passed[..] else {
                continue;
            };
            let Operand::Copy(held) = args[at].clone() else {
                continue;
            };
            let copy = Local(u32::try_from(body.locals.len()).expect("local overflow"));
            body.locals.push(body.locals[held.local.0 as usize].clone());
            let span = body.blocks[bi].span;
            let assign = |place: Place, rvalue: Rvalue| Statement {
                kind: StatementKind::Assign { place, rvalue },
                span,
                inlined: None,
            };
            let taken = assign(Place::local(copy), Rvalue::Use(Operand::Copy(held.clone())));
            let release = free_of(body, free, held.local, unit_ty, bi);
            if let StatementKind::Assign { place, .. } = &release.kind {
                markers.push(place.local);
            }
            let null = Rvalue::Use(Operand::Const(ConstValue::Int(0)));
            let block = &mut body.blocks[bi];
            block.stmts.extend([taken, release, assign(held, null)]);
            if let Terminator::Call { args, .. } = &mut block.terminator {
                args[at] = Operand::Copy(Place::local(copy));
            }
        }
    }
    markers
}

/// Removes the releases that [`mark_iterators_passed_on`] added. The call frees
/// the iterator, so they must not run.
pub(crate) fn remove_marker_releases(body: &mut Body, markers: &[Local]) {
    if markers.is_empty() {
        return;
    }
    for block in &mut body.blocks {
        block.stmts.retain(|stmt| {
            !matches!(&stmt.kind, StatementKind::Assign { place, .. }
                if markers.contains(&place.local))
        });
    }
}

/// The runtime function that frees the iterator in `local`.
fn free_function(body: &Body, local: Local, tcx: &gossamer_types::TyCtxt) -> Option<&'static str> {
    let gossamer_types::TyKind::Iterator(item) = tcx.kind_of(body.locals[local.0 as usize].ty)
    else {
        return None;
    };
    Some(if lazy_iter_is_pair_state(tcx, *item) {
        "gos_rt_lazy_iter_drop_pair_i64"
    } else {
        "gos_rt_lazy_iter_drop_i64"
    })
}

/// The iterators this function is given or makes with a call, leaving out any
/// that is stored, counted, or assigned more than once.
fn iterators_of(body: &Body, tcx: &gossamer_types::TyCtxt) -> Vec<Named> {
    let is_iterator = |local: Local| {
        matches!(
            tcx.kind_of(body.locals[local.0 as usize].ty),
            gossamer_types::TyKind::Iterator(_)
        ) && !body.locals[local.0 as usize].region
    };
    let mut roots: Vec<Local> = (1..=body.arity).map(Local).collect();
    for block in &body.blocks {
        if let Terminator::Call { destination, .. } = &block.terminator
            && destination.projection.is_empty()
            && destination.local != Local::RETURN
        {
            roots.push(destination.local);
        }
    }
    let freed: Vec<Local> = body
        .blocks
        .iter()
        .flat_map(|block| &block.stmts)
        .filter_map(|stmt| match &stmt.kind {
            StatementKind::Assign {
                rvalue:
                    Rvalue::CallIntrinsic {
                        name: "gos_rt_lazy_iter_drop_i64" | "gos_rt_lazy_iter_drop_pair_i64",
                        args,
                    },
                ..
            } => match args.first() {
                Some(Operand::Copy(place)) => Some(place.local),
                _ => None,
            },
            _ => None,
        })
        .collect();
    roots.retain(|&root| is_iterator(root) && !freed.contains(&root));
    roots
        .into_iter()
        .filter_map(|root| {
            let mut names = vec![root];
            let mut seen = 0;
            while let Some(&name) = names.get(seen) {
                seen += 1;
                for stmt in body.blocks.iter().flat_map(|block| &block.stmts) {
                    match &stmt.kind {
                        StatementKind::Assign {
                            place,
                            rvalue: Rvalue::Use(Operand::Copy(src)),
                        } if place.projection.is_empty()
                            && *src == Place::local(name)
                            && place.local != name =>
                        {
                            if place.local != Local::RETURN
                                && !freed.contains(&place.local)
                                && !names.contains(&place.local)
                            {
                                names.push(place.local);
                            }
                        }
                        StatementKind::Assign {
                            rvalue:
                                Rvalue::CallIntrinsic {
                                    name: "gos_rt_lazy_iter_set_elem_meta",
                                    ..
                                },
                            ..
                        } => {}
                        kind => {
                            let mut mentioned = false;
                            for_each_stmt_place(kind, &mut |place| {
                                mentioned |= place.local == name;
                            });
                            let is_copy_in = matches!(kind, StatementKind::Assign {
                                place,
                                rvalue: Rvalue::Use(Operand::Copy(src)),
                            } if *place == Place::local(name)
                                && src.projection.is_empty()
                                && names.contains(&src.local));
                            if mentioned && !is_copy_in && !clears(kind, name) {
                                return None;
                            }
                        }
                    }
                }
            }
            // Each local has one definition, so it stands for one iterator.
            let single = names.iter().all(|name| {
                let copies = body
                    .blocks
                    .iter()
                    .flat_map(|block| &block.stmts)
                    .filter(|stmt| {
                        !clears(&stmt.kind, *name)
                            && matches!(&stmt.kind, StatementKind::Assign { place, .. }
                                if *place == Place::local(*name))
                    })
                    .count();
                let calls = body
                    .blocks
                    .iter()
                    .filter(|block| {
                        matches!(&block.terminator, Terminator::Call { destination, .. }
                            if destination.local == *name)
                    })
                    .count();
                copies + calls + usize::from((1..=body.arity).contains(&name.0)) == 1
            });
            single.then(|| Named {
                root,
                names,
                freed: freed.clone(),
            })
        })
        .collect()
}

/// Whether `kind` sets `local` to null, which is no iterator.
fn clears(kind: &StatementKind, local: Local) -> bool {
    matches!(kind, StatementKind::Assign {
        place,
        rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
    } if *place == Place::local(local))
}

/// Whether block `bi` passes the iterator to a call that frees it, moves it
/// into a variable that is freed already, or returns it.
fn hands_on(body: &Body, bi: usize, iterator: &Named) -> bool {
    let block = &body.blocks[bi];
    let names = &iterator.names;
    let named = |op: &Operand| {
        matches!(op, Operand::Copy(place)
            if place.projection.is_empty() && names.contains(&place.local))
    };
    let returned = block.stmts.iter().any(|stmt| {
        matches!(&stmt.kind, StatementKind::Assign { place, rvalue: Rvalue::Use(op) }
            if (place.local == Local::RETURN || iterator.freed.contains(&place.local))
                && named(op))
    });
    returned
        || matches!(&block.terminator, Terminator::Call { callee, args, .. }
            if args.iter().any(named)
                && !matches!(callee, Operand::Const(ConstValue::Str(name))
                    if name.starts_with("gos_rt_lazy_iter_next_")))
}

/// The variables that name the iterator on one path to a point, none where it
/// is gone or not made yet.
type Names = std::collections::BTreeSet<Local>;

/// Which variables have the iterator on each path to a point.
type Holders = std::collections::BTreeSet<Names>;

/// A variable that has the iterator on every path to a point, if there is one.
fn held_by(holders: &Holders) -> Option<Local> {
    let first = holders.first()?;
    first
        .iter()
        .copied()
        .find(|name| holders.iter().all(|names| names.contains(name)))
}

/// Which variables have the iterator at the start and at the end of each block.
fn holders(body: &Body, iterator: &Named) -> (Vec<Holders>, Vec<Holders>) {
    let blocks = body.blocks.len();
    let mut entry = vec![Holders::new(); blocks];
    let mut exit = vec![Holders::new(); blocks];
    let given = iterator.root.0 <= body.arity;
    entry[0].insert(given.then_some(iterator.root).into_iter().collect());
    let mut work = vec![0];
    while let Some(bi) = work.pop() {
        let out: Holders = entry[bi]
            .iter()
            .map(|names| names_after(body, bi, iterator, names.clone()))
            .collect();
        for next in successors_of(&body.blocks[bi].terminator) {
            let before = entry[next].len();
            entry[next].extend(out.iter().cloned());
            if entry[next].len() != before {
                work.push(next);
            }
        }
        exit[bi] = out;
    }
    (entry, exit)
}

/// Which variables have the iterator after block `bi`, given those before it.
fn names_after(body: &Body, bi: usize, iterator: &Named, mut names: Names) -> Names {
    let block = &body.blocks[bi];
    if matches!(&block.terminator,
        Terminator::Call { destination, .. } if destination.local == iterator.root)
    {
        return Names::from([iterator.root]);
    }
    if hands_on(body, bi, iterator) {
        return Names::new();
    }
    for stmt in &block.stmts {
        let StatementKind::Assign { place, rvalue } = &stmt.kind else {
            continue;
        };
        if !place.projection.is_empty() || !iterator.names.contains(&place.local) {
            continue;
        }
        if matches!(rvalue, Rvalue::Use(Operand::Copy(src)) if names.contains(&src.local)) {
            names.insert(place.local);
        } else {
            names.remove(&place.local);
        }
    }
    names
}

/// Whether a path from the start of block `from` reads the iterator before it
/// is made again.
fn read_from(body: &Body, from: usize, iterator: &Named) -> bool {
    let mut seen = vec![false; body.blocks.len()];
    let mut work = vec![from];
    while let Some(bi) = work.pop() {
        if std::mem::replace(&mut seen[bi], true) {
            continue;
        }
        let block = &body.blocks[bi];
        let mut read = false;
        for stmt in &block.stmts {
            if iterator.names.iter().any(|&name| clears(&stmt.kind, name)) {
                continue;
            }
            for_each_stmt_place(&stmt.kind, &mut |place| {
                read |= iterator.names.contains(&place.local);
            });
        }
        if let Terminator::Call {
            args, destination, ..
        } = &block.terminator
        {
            read |= args.iter().any(
                |arg| matches!(arg, Operand::Copy(place) if iterator.names.contains(&place.local)),
            );
            if !read && destination.local == iterator.root {
                continue;
            }
        }
        if read {
            return true;
        }
        work.extend(successors_of(&block.terminator));
    }
    false
}

/// The statement in block `bi` that frees the iterator in `local`.
fn free_of(
    body: &mut Body,
    free: &'static str,
    local: Local,
    unit_ty: gossamer_types::Ty,
    bi: usize,
) -> Statement {
    let sink = Local(u32::try_from(body.locals.len()).expect("local overflow"));
    body.locals.push(crate::ir::LocalDecl {
        ty: unit_ty,
        debug_name: None,
        mutable: false,
        region: false,
    });
    Statement {
        kind: StatementKind::Assign {
            place: Place::local(sink),
            rvalue: Rvalue::CallIntrinsic {
                name: free,
                args: vec![Operand::Copy(Place::local(local))],
            },
        },
        span: body.blocks[bi].span,
        inlined: None,
    }
}

/// Points every edge of `terminator` that goes to `from` at `to`.
pub(super) fn retarget(terminator: &mut Terminator, from: BlockId, to: BlockId) {
    let point = |target: &mut BlockId| {
        if *target == from {
            *target = to;
        }
    };
    match terminator {
        Terminator::Goto { target }
        | Terminator::Assert { target, .. }
        | Terminator::Drop { target, .. } => point(target),
        Terminator::SwitchInt { arms, default, .. } => {
            for (_, target) in arms {
                point(target);
            }
            point(default);
        }
        Terminator::Call {
            target: Some(target),
            ..
        } => point(target),
        _ => {}
    }
}
