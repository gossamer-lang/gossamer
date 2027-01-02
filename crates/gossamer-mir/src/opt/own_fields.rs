// ---------------------------------------------------------------------------
// Vector fields replaced by a copy of themselves.
// ---------------------------------------------------------------------------

/// Lets a vector field that is replaced by a copy of itself keep its vector
/// when it is the vector's only holder.
///
/// A binding that takes a struct as a value of its own copies each vector
/// field and stores the copy over the field:
///
/// ```text
/// t = gos_rt_vec_clone_field(x.f)        t = gos_rt_vec_own_field(x.f)
/// gos_rt_vec_free(x.f)               ->  gos_rt_vec_free(x.f)
/// x.f = t                                x.f = t
/// ```
///
/// Nothing reads `x.f`'s vector again after the free, so when no one else
/// holds it the copy is the vector itself. `gos_rt_vec_own_field` checks the
/// count at run time and copies only when another holder exists. Returns how
/// many copies it rewrote.
pub(crate) fn own_self_replaced_vec_fields(body: &mut Body) -> usize {
    let mut rewritten = 0;
    for bi in 0..body.blocks.len() {
        let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            args,
            destination,
            target: Some(target),
        } = &body.blocks[bi].terminator
        else {
            continue;
        };
        if name != "gos_rt_vec_clone_field" || !destination.projection.is_empty() {
            continue;
        }
        let [Operand::Copy(source)] = args.as_slice() else {
            continue;
        };
        if source.projection.is_empty() {
            continue;
        }
        let Some(next) = body.blocks.get(target.0 as usize) else {
            continue;
        };
        if !replaces_field_with(&next.stmts, source, destination.local) {
            continue;
        }
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            ..
        } = &mut body.blocks[bi].terminator
        {
            *name = "gos_rt_vec_own_field".to_string();
            rewritten += 1;
        }
    }
    rewritten
}

/// Whether `stmts` free the vector at `field` and then store `copy` over it,
/// with nothing before the store reading `field`'s local or the copy other
/// than the copy's element settling.
fn replaces_field_with(stmts: &[Statement], field: &Place, copy: Local) -> bool {
    let mut freed = false;
    for stmt in stmts {
        match &stmt.kind {
            StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { name, args },
                ..
            } if *name == "gos_rt_vec_free"
                && !freed
                && matches!(args.as_slice(), [Operand::Copy(p)] if p == field) =>
            {
                freed = true;
            }
            StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(value)),
            } if place == field && value.local == copy && value.projection.is_empty() => {
                return freed;
            }
            StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { name, args },
                ..
            } if *name == "gos_rt_vec_settle_narrow"
                && matches!(args.first(), Some(Operand::Copy(p)) if p.local == copy)
                && !stmt_mentions_local(stmt, field.local) => {}
            _ if stmt_mentions_local(stmt, field.local) || stmt_mentions_local(stmt, copy) => {
                return false;
            }
            _ => {}
        }
    }
    false
}

/// Lets a copy of a vector that is only released afterwards keep the vector
/// when the source is its only holder.
///
/// ```text
/// b = gos_rt_vec_clone(a)            b = gos_rt_vec_own_field(a)
/// f(b)                           ->  f(b)
/// gos_rt_vec_free(a)                 gos_rt_vec_free(a)
/// ```
///
/// [`move_unique_clones`] hands over a vector known to be unique while
/// compiling. This covers one whose count only the run can tell, such as a
/// payload matched out of a call's result. Every other holder must own a share
/// for the count to show it, so `a` and the place it was moved out of may not
/// be read into anything that borrows. Returns how many copies it rewrote.
pub(crate) fn own_copies_of_dying_vecs(body: &mut Body, tcx: &TyCtxt) -> usize {
    let mut candidates: Vec<(usize, Local, BlockId)> = Vec::new();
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
        let ("gos_rt_vec_clone", [Operand::Copy(source)]) = (name.as_str(), args.as_slice()) else {
            continue;
        };
        let (src, dst) = (source.local, destination.local);
        let (src_decl, dst_decl) = (&body.locals[src.0 as usize], &body.locals[dst.0 as usize]);
        if source.projection.is_empty()
            && destination.projection.is_empty()
            && src != dst
            && src.0 as usize > body.arity as usize
            && !src_decl.region
            && !dst_decl.region
            && src_decl.ty == dst_decl.ty
            && !tcx.is_scope_bound(src_decl.ty)
            && every_holder_is_counted(body, src)
            && released_on_every_path(
                body,
                target.0 as usize,
                0,
                &Place::local(src),
                &["gos_rt_vec_free"],
            )
        {
            candidates.push((bi, src, *target));
        }
    }
    if candidates.is_empty() {
        return 0;
    }
    let liveness = crate::uniqueness::Liveness::compute(body, tcx);
    candidates.retain(|&(_, src, target)| !liveness.read_on_entry(target, src));
    for &(bi, ..) in &candidates {
        if let Terminator::Call { callee, .. } = &mut body.blocks[bi].terminator {
            *callee = Operand::Const(ConstValue::Str("gos_rt_vec_own_field".to_string()));
        }
    }
    candidates.len()
}

/// Whether every local that can reach `src`'s vector holds a share of it:
/// `src` is only counted, copied, and released, and so is the place it was
/// moved out of, if any.
fn every_holder_is_counted(body: &Body, src: Local) -> bool {
    let counts = |rvalue: &Rvalue| {
        matches!(rvalue, Rvalue::CallIntrinsic { name, .. }
            if matches!(*name, "gos_rt_vec_free" | "gos_rt_vec_retain"))
    };
    let mut origin: Option<Place> = None;
    let mut carrier: Option<Local> = None;
    for block in &body.blocks {
        for (at, stmt) in block.stmts.iter().enumerate() {
            if !stmt_mentions_local(stmt, src) {
                continue;
            }
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                return false;
            };
            if counts(rvalue) {
                continue;
            }
            match rvalue {
                _ if place.local != src || !place.projection.is_empty() => return false,
                Rvalue::Use(Operand::Const(ConstValue::Int(0))) => {}
                Rvalue::Use(Operand::Copy(from))
                    if origin.is_none() && from.local != src && fields_only(from) =>
                {
                    origin = Some(from.clone());
                }
                // `if let Some(mut items) = call()`: the carrier gives its payload up where
                // `src` takes it.
                Rvalue::CallIntrinsic { name, args }
                    if *name == "gos_rt_result_payload" && origin.is_none() && carrier.is_none() =>
                {
                    let [Operand::Copy(from)] = args.as_slice() else {
                        return false;
                    };
                    if !from.projection.is_empty() || !emptied_next(&block.stmts[at + 1..], from.local)
                    {
                        return false;
                    }
                    carrier = Some(from.local);
                }
                _ => return false,
            }
        }
        if let Terminator::Call { callee, args, .. } = &block.terminator {
            let copies = matches!(callee, Operand::Const(ConstValue::Str(name))
                if matches!(name.as_str(), "gos_rt_vec_clone" | "gos_rt_vec_own_field"));
            if !copies
                && args
                    .iter()
                    .any(|arg| matches!(arg, Operand::Copy(p) if p.local == src))
            {
                return false;
            }
        }
    }
    if let Some(carrier) = carrier {
        return origin.is_none()
            && carrier.0 as usize > body.arity as usize
            && carrier_payload_read_once(body, carrier);
    }
    let Some(origin) = origin else {
        return true;
    };
    if origin.local.0 as usize <= body.arity as usize {
        return false;
    }
    let mut moves = 0;
    for block in &body.blocks {
        for stmt in &block.stmts {
            if !reads_overlapping(stmt, origin.local, &origin.projection) {
                continue;
            }
            let is_the_move = matches!(&stmt.kind, StatementKind::Assign { place, .. }
                if place.local == src && place.projection.is_empty());
            if !is_the_move {
                return false;
            }
            moves += 1;
        }
        if matches!(&block.terminator, Terminator::Call { args, .. }
            if args.iter().any(|arg| matches!(arg, Operand::Copy(p) if p.local == origin.local)))
        {
            return false;
        }
    }
    moves == 1
}

/// Whether the next statement of `stmts` that names `carrier` empties it, so it
/// no longer holds the payload read out of it.
fn emptied_next(stmts: &[Statement], carrier: Local) -> bool {
    stmts
        .iter()
        .find(|stmt| stmt_mentions_local(stmt, carrier))
        .is_some_and(|stmt| {
            matches!(&stmt.kind, StatementKind::Assign { place, rvalue: Rvalue::CallIntrinsic { name, args } }
                if place.local == carrier
                    && place.projection.is_empty()
                    && *name == "gos_rt_result_new"
                    && matches!(args.as_slice(), [Operand::Const(_), Operand::Const(ConstValue::Int(0))]))
        })
}

/// Whether one statement reads `carrier`'s payload and everything else that
/// names the carrier sets it, tests its variant, or releases what it still
/// holds.
fn carrier_payload_read_once(body: &Body, carrier: Local) -> bool {
    let mut reads = 0;
    for block in &body.blocks {
        for stmt in &block.stmts {
            if !stmt_mentions_local(stmt, carrier) {
                continue;
            }
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                return false;
            };
            match rvalue {
                _ if place.local == carrier && place.projection.is_empty() => {}
                Rvalue::CallIntrinsic { name, .. } => match *name {
                    "gos_rt_result_payload" => reads += 1,
                    "gos_rt_result_disc" | "gos_rt_result_payload_release" => {}
                    _ => return false,
                },
                _ => return false,
            }
        }
        if let Terminator::Call { args, .. } = &block.terminator
            && args
                .iter()
                .any(|arg| matches!(arg, Operand::Copy(p) if p.local == carrier))
        {
            return false;
        }
    }
    reads == 1
}
