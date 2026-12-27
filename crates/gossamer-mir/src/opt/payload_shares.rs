// ---------------------------------------------------------------------------
// A vector matched out of a call's answer is passed on, not copied.
// ---------------------------------------------------------------------------
//
// `match find(key) { Found::Hit(n, items) => keep(items) }` copies `items` for
// the call, since `keep` may store or change what it is handed. When the
// answer is this frame's own and nothing reads that payload again, no program
// can tell the copy from the payload itself:
//
//   v = gos_rt_vec_clone(items)      gos_rt_vec_retain(items)
//                               ->   v = items
//
// The answer, `items`, and `v` each keep the share they release today, so a
// cleanup the elements hold runs where it ran before.

/// The field of a call's answer that is the one value a local is given.
struct PayloadRead<'a> {
    /// The statement that reads it.
    site: (usize, usize),
    field: &'a Place,
    /// The block whose call answers the value the field belongs to.
    answered_in: usize,
}

/// Shares a vector read out of a call's answer with the call it is passed to,
/// where nothing reads that vector afterwards.
pub(crate) fn share_vec_clones_of_dead_payloads(
    body: &mut Body,
    tcx: &TyCtxt,
    user_fns: &HashSet<String>,
) {
    let has_clone = body.blocks.iter().any(|block| {
        matches!(&block.terminator, Terminator::Call { callee: Operand::Const(ConstValue::Str(name)), .. }
            if name == "gos_rt_vec_clone")
    });
    if !has_clone {
        return;
    }
    let share = crate::ownership::ShareFacts::compute(body);
    let walked = crate::ownership::WalkedVecs::of(body);
    let own = |local: Local| {
        let index = local.0 as usize;
        index > body.arity as usize
            && index < body.locals.len()
            && !body.locals[index].region
            && !share.is_goroutine_shared(local)
            && !walked.contains(local)
    };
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
        if name != "gos_rt_vec_clone"
            || !destination.projection.is_empty()
            || !source.projection.is_empty()
            || source.local == destination.local
            || !own(source.local)
            || !matches!(tcx.kind_of(body.locals[source.local.0 as usize].ty), TyKind::Vec(_))
        {
            continue;
        }
        let vec = source.local;
        let Some(read) = payload_read_of(body, vec, user_fns) else {
            continue;
        };
        let after = target.as_u32() as usize;
        if own(read.field.local)
            && payload_only_copied(body, vec, read.site)
            && !vec_local_live_into(body, after, vec)
            && !element_addresses_of(body, tcx, vec)
                .any(|address| vec_local_live_into(body, after, address))
            && !payload_seen_elsewhere(body, &read, bi)
        {
            rewrites.push(VecCloneRewrite {
                block: bi,
                source: vec,
                destination: destination.clone(),
                target: *target,
                span: block.span,
            });
        }
    }
    if rewrites.is_empty() {
        return;
    }
    let unit_ty = tcx.unit_interned().unwrap_or(body.locals[0].ty);
    apply_fresh_vec_clone_rewrites(body, unit_ty, rewrites);
}

/// The field `vec` is read from, when that is its one value and the field
/// belongs to the answer of one of the program's own functions.
fn payload_read_of<'a>(
    body: &'a Body,
    vec: Local,
    user_fns: &HashSet<String>,
) -> Option<PayloadRead<'a>> {
    let Some(SingleWrite::CopyField { site, source }) = single_write_of(body, vec, user_fns) else {
        return None;
    };
    let Some(SingleWrite::Answered { block }) = single_write_of(body, source.local, user_fns) else {
        return None;
    };
    (!source.projection.is_empty()).then_some(PayloadRead {
        site,
        field: source,
        answered_in: block,
    })
}

/// Whether every use of `vec` but its write at `written_at` counts it, copies
/// it whole, or reads its elements without keeping the handle.
fn payload_only_copied(body: &Body, vec: Local, written_at: (usize, usize)) -> bool {
    let names = |op: &Operand| matches!(op, Operand::Copy(p) if p.local == vec);
    let fine_args = |name: &str, args: &[Operand]| {
        args.iter()
            .enumerate()
            .all(|(i, arg)| !names(arg) || (i == 0 && vec_call_keeps_no_handle(name)))
    };
    body.blocks.iter().enumerate().all(|(bi, block)| {
        block.stmts.iter().enumerate().all(|(si, stmt)| {
            if (bi, si) == written_at || !crate::opt::stmt_mentions_local(stmt, vec) {
                return true;
            }
            match &stmt.kind {
                StatementKind::Assign {
                    place,
                    rvalue: Rvalue::CallIntrinsic { name, args },
                } if place.local != vec => {
                    matches!(*name, "gos_rt_vec_retain" | "gos_rt_vec_free") || fine_args(name, args)
                }
                StatementKind::Assign {
                    place,
                    rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                } => place.projection.is_empty(),
                _ => false,
            }
        }) && match &block.terminator {
            Terminator::Call { callee: Operand::Const(ConstValue::Str(name)), args, destination, .. } => {
                destination.local != vec && (name == "gos_rt_vec_clone" || fine_args(name, args))
            }
            other => !crate::opt::term_mentions_local(other, vec),
        }
    })
}

/// Whether the vector `read` takes out of the answer can be reached another
/// way on a path through the copy in `clone_block`: a second read of that
/// field or of the whole answer that the copy follows or comes before, or a
/// store that put another name's vector there.
fn payload_seen_elsewhere(body: &Body, read: &PayloadRead<'_>, clone_block: usize) -> bool {
    let answer = read.field.local;
    let path = &read.field.projection;
    let overlaps = |place: &Place| {
        place.local == answer && place.projection.iter().zip(path).all(|(a, b)| a == b)
    };
    let names = |op: &Operand| matches!(op, Operand::Copy(place) if overlaps(place));
    let mut readers = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            if (bi, si) == read.site {
                continue;
            }
            let reads = match rvalue {
                Rvalue::CallIntrinsic { name, args } => {
                    !matches!(*name, "gos_rt_vec_retain" | "gos_rt_vec_free") && args.iter().any(names)
                }
                Rvalue::Use(op) | Rvalue::UnaryOp { operand: op, .. } | Rvalue::Cast { operand: op, .. } => names(op),
                Rvalue::BinaryOp { lhs, rhs, .. } => names(lhs) || names(rhs),
                Rvalue::Aggregate { operands, .. } => operands.iter().any(names),
                Rvalue::Repeat { value, .. } => names(value),
                Rvalue::Ref { place, .. } | Rvalue::Len(place) => overlaps(place),
                Rvalue::StaticLoad(_) => false,
            };
            let stores = overlaps(place)
                && !matches!(rvalue, Rvalue::Use(Operand::Const(ConstValue::Int(0))));
            if reads || stores {
                readers.push(bi);
            }
        }
        let reads = match &block.terminator {
            Terminator::Call { args, .. } => args.iter().any(names),
            Terminator::SwitchInt { discriminant, .. } => names(discriminant),
            _ => false,
        };
        if reads {
            readers.push(bi);
        }
    }
    if readers.is_empty() {
        return false;
    }
    let from_copy = blocks_of_one_answer(body, clone_block, read.answered_in);
    readers.into_iter().any(|reader| {
        from_copy[reader] || blocks_of_one_answer(body, reader, read.answered_in)[clone_block]
    })
}

/// The blocks control reaches from `start`, itself included, before the call
/// in `answered_in` answers a new value.
fn blocks_of_one_answer(body: &Body, start: usize, answered_in: usize) -> Vec<bool> {
    let mut seen = vec![false; body.blocks.len()];
    let mut queue = vec![start];
    seen[start] = true;
    while let Some(bi) = queue.pop() {
        if bi == answered_in {
            continue;
        }
        for succ in block_successors(&body.blocks[bi].terminator) {
            let next = succ.as_u32() as usize;
            if next < seen.len() && !std::mem::replace(&mut seen[next], true) {
                queue.push(next);
            }
        }
    }
    seen
}
