/// The release that gives back the share `retain` takes, for the plain strong
/// counts a lent value's pair is made of.
fn lent_share_release(retain: &str) -> Option<&'static str> {
    match retain {
        "gos_rt_rc_retain" => Some("gos_rt_rc_release"),
        "gos_rt_vec_retain" => Some("gos_rt_vec_free"),
        "gos_rt_str_retain" => Some("gos_rt_str_free"),
        "gos_rt_str_retain_typed" => Some("gos_rt_str_free_typed"),
        "gos_rt_result_payload_retain" => Some("gos_rt_result_payload_release"),
        _ => None,
    }
}

/// Whether a value of `ty` is a struct, tuple, or array held in a frame's
/// slots and passed by address: handing one whole to a call can write it.
fn held_in_slots(tcx: &TyCtxt, ty: Ty) -> bool {
    // A counted pointer is one word, whatever it points at.
    if tcx.is_rc_managed(ty) {
        return false;
    }
    match tcx.kind_of(ty) {
        gossamer_types::TyKind::Adt { def, .. } => {
            def.local < u32::MAX - 16 && !tcx.is_inline_enum_ty(ty)
        }
        gossamer_types::TyKind::Tuple(_) | gossamer_types::TyKind::Array { .. } => true,
        _ => false,
    }
}

/// Whether `callee` takes argument `index` as a value it only borrows: a
/// program function, or a function value, whose parameter there is not
/// `&mut`.
fn borrows_argument(
    body: &Body,
    tcx: &TyCtxt,
    callees: &CalleeParams,
    callee: &Operand,
    index: usize,
) -> bool {
    let by_value = |sig: &gossamer_types::FnSig| {
        sig.inputs.get(index).is_some_and(|input| {
            !matches!(
                tcx.kind_of(*input),
                gossamer_types::TyKind::Ref {
                    mutability: gossamer_types::Mutbl::Mut,
                    ..
                }
            )
        })
    };
    match callee {
        Operand::Copy(place) if place.projection.is_empty() => {
            match tcx.kind_of(body.locals[place.local.0 as usize].ty) {
                gossamer_types::TyKind::FnPtr(sig) | gossamer_types::TyKind::FnTrait(sig) => {
                    by_value(sig)
                }
                _ => false,
            }
        }
        _ => callees.param_is_mut(callee, index) == Some(false),
    }
}

/// Which locals the body names whole, with no projection, anywhere but as an
/// argument a callee only borrows.
fn named_whole(body: &Body, tcx: &TyCtxt, callees: &CalleeParams) -> Vec<bool> {
    fn note(whole: &mut [bool], operand: &Operand) {
        if let Operand::Copy(place) = operand
            && place.projection.is_empty()
        {
            whole[place.local.0 as usize] = true;
        }
    }
    let mut whole = vec![false; body.locals.len()];
    for block in &body.blocks {
        for stmt in &block.stmts {
            match &stmt.kind {
                StatementKind::Assign { rvalue, .. } => match rvalue {
                    Rvalue::Use(op)
                    | Rvalue::UnaryOp { operand: op, .. }
                    | Rvalue::Cast { operand: op, .. }
                    | Rvalue::Repeat { value: op, .. } => note(&mut whole, op),
                    Rvalue::BinaryOp { lhs, rhs, .. } => {
                        note(&mut whole, lhs);
                        note(&mut whole, rhs);
                    }
                    Rvalue::Aggregate { operands, .. } => {
                        for op in operands {
                            note(&mut whole, op);
                        }
                    }
                    Rvalue::CallIntrinsic { args, .. } => {
                        for op in args {
                            note(&mut whole, op);
                        }
                    }
                    Rvalue::Ref { .. } | Rvalue::Len(_) | Rvalue::StaticLoad(_) => {}
                },
                StatementKind::StorageLive(_)
                | StatementKind::StorageDead(_)
                | StatementKind::Nop => {}
                _ => {
                    for local in stmt_mentioned_locals(stmt) {
                        whole[local.0 as usize] = true;
                    }
                }
            }
        }
        match &block.terminator {
            Terminator::Call { callee, args, .. } => {
                note(&mut whole, callee);
                for (index, op) in args.iter().enumerate() {
                    if !borrows_argument(body, tcx, callees, callee, index) {
                        note(&mut whole, op);
                    }
                }
            }
            Terminator::SwitchInt { discriminant, .. } => note(&mut whole, discriminant),
            _ => {}
        }
    }
    whole
}

/// Where the counts on one lent value sit: the one retain, and its release
/// at each return.
struct LentShare {
    retain: (usize, usize),
    releases: Vec<(usize, usize)>,
}

/// The accounting call `stmt` makes: its name, the place it names, and the
/// constants that follow the place.
fn accounting_call(stmt: &Statement) -> Option<(&'static str, &Place, &[Operand])> {
    let StatementKind::Assign {
        rvalue: Rvalue::CallIntrinsic { name, args },
        ..
    } = &stmt.kind
    else {
        return None;
    };
    let (Operand::Copy(place), rest) = args.split_first()? else {
        return None;
    };
    rest.iter()
        .all(|arg| matches!(arg, Operand::Const(_)))
        .then_some((name, place, rest))
}

/// The locals that hold, for the whole body, a value read out of a parameter
/// the body never writes: each has one definition, a plain copy of a field
/// path of such a parameter or of another such local, and no other write but
/// the null it starts with.
fn lent_copies(body: &Body, tcx: &TyCtxt, unwritten: &[bool], idom: &[Option<usize>]) -> Vec<bool> {
    let n = body.locals.len();
    // Per local: its copies out of another place, its nulls, and whether
    // anything else writes it or takes its address.
    let mut copies: Vec<Vec<(usize, usize, &Place)>> = vec![Vec::new(); n];
    let mut nulls: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n];
    let mut spoiled = vec![false; n];
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            match &stmt.kind {
                StatementKind::Assign { place, rvalue } => {
                    let at = place.local.0 as usize;
                    match rvalue {
                        Rvalue::Use(Operand::Copy(source)) if place.projection.is_empty() => {
                            copies[at].push((bi, si, source));
                        }
                        Rvalue::Use(Operand::Const(ConstValue::Int(0)))
                            if place.projection.is_empty() =>
                        {
                            nulls[at].push((bi, si));
                        }
                        // An accounting call's answer is a unit local of its own.
                        _ => spoiled[at] = true,
                    }
                    if let Rvalue::Ref { place: target, .. } = rvalue {
                        spoiled[target.local.0 as usize] = true;
                    }
                }
                StatementKind::StorageLive(_)
                | StatementKind::StorageDead(_)
                | StatementKind::Nop => {}
                _ => {
                    for local in stmt_mentioned_locals(stmt) {
                        spoiled[local.0 as usize] = true;
                    }
                }
            }
        }
        match &block.terminator {
            Terminator::Call { destination, .. } => spoiled[destination.local.0 as usize] = true,
            Terminator::Drop { place, .. } => spoiled[place.local.0 as usize] = true,
            _ => {}
        }
    }
    let fields_only = |place: &Place| {
        place
            .projection
            .iter()
            .all(|step| matches!(step, Projection::Field(_)))
    };
    let mut lent = vec![false; n];
    let mut changed = true;
    while changed {
        changed = false;
        for local in (body.arity as usize + 1)..n {
            if lent[local] || spoiled[local] || body.locals[local].region {
                continue;
            }
            let ty = body.locals[local].ty;
            if tcx.is_scope_bound(ty) || held_in_slots(tcx, ty) {
                continue;
            }
            let [(def_block, def_stmt, source)] = copies[local].as_slice() else {
                continue;
            };
            let source_at = source.local.0 as usize;
            let from_lent = if unwritten.get(source_at).copied().unwrap_or(false) {
                !source.projection.is_empty() && fields_only(source)
            } else {
                source.projection.is_empty() && lent[source_at]
            };
            // A null written after the copy would mark the value as handed on.
            let nulls_first = nulls[local].iter().all(|&(bi, si)| {
                if bi == *def_block {
                    si < *def_stmt
                } else {
                    dominates(idom, bi, *def_block)
                }
            });
            if from_lent && nulls_first {
                lent[local] = true;
                changed = true;
            }
        }
    }
    lent
}

/// Whether control can leave `block` and come back to it.
fn block_repeats(body: &Body, block: usize) -> bool {
    let mut seen = vec![false; body.blocks.len()];
    let mut stack = successor_indices(&body.blocks[block].terminator);
    while let Some(next) = stack.pop() {
        if next == block {
            return true;
        }
        if next < seen.len() && !seen[next] {
            seen[next] = true;
            stack.extend(successor_indices(&body.blocks[next].terminator));
        }
    }
    false
}

/// The retain of `source` and the release of `holder` at every return, when
/// those are the only counts the body takes through either: one retain every
/// return passes through, then exactly one release in each returning block,
/// of the same kind.
fn lent_share(
    body: &Body,
    source: &Place,
    holder: &Place,
    idom: &[Option<usize>],
    returns: &[usize],
) -> Option<LentShare> {
    let mut retain: Option<((usize, usize), &'static str, &[Operand])> = None;
    let mut releases: Vec<((usize, usize), &'static str, &[Operand])> = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            let Some((name, place, rest)) = accounting_call(stmt) else {
                continue;
            };
            if place == source && lent_share_release(name).is_some() {
                if retain.is_some() {
                    return None;
                }
                retain = Some(((bi, si), name, rest));
            } else if place == source || place == holder {
                // Any other count on either place, a release included.
                if place == holder && crate::uniqueness::is_release_intrinsic(name) {
                    releases.push(((bi, si), name, rest));
                } else {
                    return None;
                }
            }
        }
    }
    let (retain, retain_name, retain_rest) = retain?;
    let release_name = lent_share_release(retain_name)?;
    // A retain a loop repeats takes a share each time round, which one
    // release at the return does not give back.
    if releases.len() != returns.len() || block_repeats(body, retain.0) {
        return None;
    }
    for &ret in returns {
        let mut here = releases.iter().filter(|((bi, _), _, _)| *bi == ret);
        let ((_, si), name, rest) = here.next()?;
        if here.next().is_some() || *name != release_name || *rest != retain_rest {
            return None;
        }
        let after_retain = if retain.0 == ret {
            retain.1 < *si
        } else {
            dominates(idom, retain.0, ret)
        };
        if !after_retain {
            return None;
        }
    }
    Some(LentShare {
        retain,
        releases: releases.into_iter().map(|(site, _, _)| site).collect(),
    })
}

/// What the body does with one aggregate, as far as lending it goes.
struct AggregateUses<'a> {
    aggregate: Local,
    /// Its one definition: where, and the operands.
    def: Option<(usize, usize, &'a [Operand])>,
    /// Where a field of it is nulled.
    nulls: Vec<(usize, usize)>,
    /// The fields something reads.
    read: Vec<u32>,
}

impl AggregateUses<'_> {
    /// Records each read of the aggregate's fields among `operands`; `None`
    /// for any other mention of it.
    fn note_reads(&mut self, operands: &[&Operand]) -> Option<()> {
        for operand in operands {
            if let Operand::Copy(place) = operand
                && place.local == self.aggregate
            {
                self.read.push(first_field(place)?);
            }
        }
        Some(())
    }
}

/// The field a place below a local starts with, when it runs through fields
/// alone.
fn first_field(place: &Place) -> Option<u32> {
    match place.projection.as_slice() {
        [Projection::Field(field), rest @ ..]
            if rest.iter().all(|step| matches!(step, Projection::Field(_))) =>
        {
            Some(*field)
        }
        _ => None,
    }
}

/// Records what the statement at `at` does with the aggregate; `None` when it
/// is more than defining it, nulling a field, releasing a field, or reading
/// one.
fn lent_aggregate_statement<'a>(
    uses: &mut AggregateUses<'a>,
    at: (usize, usize),
    stmt: &'a Statement,
) -> Option<()> {
    let aggregate = uses.aggregate;
    let StatementKind::Assign { place, rvalue } = &stmt.kind else {
        let passes = matches!(
            stmt.kind,
            StatementKind::StorageLive(_) | StatementKind::StorageDead(_) | StatementKind::Nop
        ) || !stmt_mentions_local(stmt, aggregate);
        return passes.then_some(());
    };
    if place.local == aggregate {
        return match rvalue {
            Rvalue::Aggregate { operands, .. }
                if place.projection.is_empty() && uses.def.is_none() =>
            {
                uses.note_reads(&operands.iter().collect::<Vec<_>>())?;
                uses.def = Some((at.0, at.1, operands));
                Some(())
            }
            Rvalue::Use(Operand::Const(ConstValue::Int(0)))
                if matches!(place.projection.as_slice(), [Projection::Field(_)]) =>
            {
                uses.nulls.push(at);
                Some(())
            }
            _ => None,
        };
    }
    match rvalue {
        Rvalue::CallIntrinsic { args, .. } => {
            let releases_field = accounting_call(stmt).is_some_and(|(name, target, _)| {
                target.local == aggregate
                    && matches!(target.projection.as_slice(), [Projection::Field(_)])
                    && crate::uniqueness::is_release_intrinsic(name)
            });
            let named = args
                .iter()
                .any(|arg| matches!(arg, Operand::Copy(p) if p.local == aggregate));
            (releases_field || !named).then_some(())
        }
        Rvalue::Use(operand) => uses.note_reads(&[operand]),
        Rvalue::BinaryOp { lhs, rhs, .. } => uses.note_reads(&[lhs, rhs]),
        Rvalue::UnaryOp { operand, .. } | Rvalue::Cast { operand, .. } => {
            uses.note_reads(&[operand])
        }
        _ => (!rvalue_mentions_local(rvalue, aggregate)).then_some(()),
    }
}

/// Records what a block's terminator does with the aggregate; `None` when it
/// is more than handing it whole to a callee that only borrows it, or passing
/// one of its fields.
fn lent_aggregate_terminator(
    uses: &mut AggregateUses<'_>,
    body: &Body,
    tcx: &TyCtxt,
    callees: &CalleeParams,
    terminator: &Terminator,
) -> Option<()> {
    let aggregate = uses.aggregate;
    let Terminator::Call {
        callee,
        args,
        destination,
        ..
    } = terminator
    else {
        return (!term_mentions_local(terminator, aggregate)).then_some(());
    };
    if destination.local == aggregate || matches!(callee, Operand::Copy(p) if p.local == aggregate)
    {
        return None;
    }
    for (index, arg) in args.iter().enumerate() {
        let Operand::Copy(place) = arg else {
            continue;
        };
        if place.local != aggregate {
            continue;
        }
        if !place.projection.is_empty() {
            uses.read.push(first_field(place)?);
        } else if !borrows_argument(body, tcx, callees, callee, index) {
            return None;
        }
    }
    Some(())
}

/// The fields of a lent aggregate whose share can go: `(field, source)` for
/// each operand of its one definition that is a bare local.
///
/// An aggregate is lent when the body builds it once and then only hands it
/// whole to callees that borrow it, reads its fields, or releases them.
/// `None` when anything else touches it.
fn lent_aggregate_fields(
    body: &Body,
    tcx: &TyCtxt,
    callees: &CalleeParams,
    aggregate: Local,
    idom: &[Option<usize>],
) -> Option<Vec<(u32, Local)>> {
    let mut uses = AggregateUses {
        aggregate,
        def: None,
        nulls: Vec::new(),
        read: Vec::new(),
    };
    for (bi, block) in body.blocks.iter().enumerate() {
        for (si, stmt) in block.stmts.iter().enumerate() {
            lent_aggregate_statement(&mut uses, (bi, si), stmt)?;
        }
        lent_aggregate_terminator(&mut uses, body, tcx, callees, &block.terminator)?;
    }
    let (def_block, def_stmt, operands) = uses.def?;
    // A null written after the definition would mark a field as handed on.
    let nulls_first = uses.nulls.iter().all(|&(bi, si)| {
        if bi == def_block {
            si < def_stmt
        } else {
            dominates(idom, bi, def_block)
        }
    });
    if !nulls_first {
        return None;
    }
    let fields = operands
        .iter()
        .enumerate()
        .filter_map(|(field, operand)| {
            let field = u32::try_from(field).ok()?;
            match operand {
                Operand::Copy(source)
                    if source.projection.is_empty() && !uses.read.contains(&field) =>
                {
                    Some((field, source.local))
                }
                _ => None,
            }
        })
        .collect();
    Some(fields)
}

/// Whether the body names `local` only where it is defined, retained, and
/// placed in one aggregate.
fn used_only_as_operand(body: &Body, local: Local) -> bool {
    let mut operand_uses = 0;
    for block in &body.blocks {
        for stmt in &block.stmts {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                let passes = matches!(
                    stmt.kind,
                    StatementKind::StorageLive(_)
                        | StatementKind::StorageDead(_)
                        | StatementKind::Nop
                ) || !stmt_mentions_local(stmt, local);
                if !passes {
                    return false;
                }
                continue;
            };
            if place.local == local {
                continue;
            }
            let counts_it =
                accounting_call(stmt).is_some_and(|(_, target, _)| target.local == local);
            match rvalue {
                Rvalue::Aggregate { operands, .. } => {
                    operand_uses += operands
                        .iter()
                        .filter(|op| matches!(op, Operand::Copy(p) if p.local == local))
                        .count();
                }
                _ if counts_it => {}
                _ => {
                    if rvalue_mentions_local(rvalue, local) {
                        return false;
                    }
                }
            }
        }
        if term_mentions_local(&block.terminator, local) {
            return false;
        }
    }
    operand_uses == 1
}

/// What a body's caller holds for the whole call, and where the body returns.
struct Lent {
    /// Struct parameters the body reads field by field and never writes.
    fields: Vec<bool>,
    /// Parameters that are one counted value the body never writes.
    itself: Vec<bool>,
    /// Locals that are only ever a copy of a lent field.
    copies: Vec<bool>,
    idom: Vec<Option<usize>>,
    /// The reachable blocks that return.
    returns: Vec<usize>,
}

impl Lent {
    /// `None` when the body has no parameter to lend or never returns.
    fn of(body: &Body, tcx: &TyCtxt, callees: &CalleeParams) -> Option<Self> {
        let (mut unwritten, _) = unwritten_parameters(body);
        for (flag, decl) in unwritten.iter_mut().zip(&body.locals) {
            // A `&mut` parameter's fields can be replaced by any call it is
            // handed.
            let written_elsewhere = matches!(
                tcx.kind_of(decl.ty),
                gossamer_types::TyKind::Ref {
                    mutability: gossamer_types::Mutbl::Mut,
                    ..
                }
            );
            if written_elsewhere || decl.region {
                *flag = false;
            }
        }
        if !unwritten.iter().any(|flag| *flag) {
            return None;
        }
        // A struct parameter the body names whole may be copied into a second
        // owner or handed to a call that writes it, so only one read field by
        // field lends those fields. A parameter that is one counted value is
        // lent as a whole instead.
        let whole = named_whole(body, tcx, callees);
        let fields: Vec<bool> = unwritten
            .iter()
            .zip(&whole)
            .map(|(unwritten, whole)| *unwritten && !*whole)
            .collect();
        let itself = unwritten
            .iter()
            .zip(&body.locals)
            .map(|(unwritten, decl)| *unwritten && !held_in_slots(tcx, decl.ty))
            .collect();
        let succs: Vec<Vec<usize>> = body
            .blocks
            .iter()
            .map(|block| successor_indices(&block.terminator))
            .collect();
        let idom = immediate_dominators(&succs);
        let returns: Vec<usize> = body
            .blocks
            .iter()
            .enumerate()
            .filter(|(bi, block)| {
                idom[*bi].is_some() && matches!(block.terminator, Terminator::Return)
            })
            .map(|(bi, _)| bi)
            .collect();
        if returns.is_empty() {
            return None;
        }
        let copies = lent_copies(body, tcx, &fields, &idom);
        Some(Self {
            fields,
            itself,
            copies,
            idom,
            returns,
        })
    }

    /// Whether `place` is a field path of a lent parameter, or a lent copy.
    fn names_lent_value(&self, place: &Place) -> bool {
        let at = place.local.0 as usize;
        if self.fields.get(at).copied().unwrap_or(false) {
            !place.projection.is_empty()
                && place
                    .projection
                    .iter()
                    .all(|step| matches!(step, Projection::Field(_)))
        } else {
            place.projection.is_empty() && self.copies.get(at).copied().unwrap_or(false)
        }
    }
}

/// Whether releasing the value at `place` runs no cleanup. A value whose
/// release can run one keeps every count, so the cleanup runs where the
/// program placed it.
fn releases_plainly(body: &Body, tcx: &TyCtxt, place: &Place) -> bool {
    crate::uniqueness::place_ty(tcx, body, place).is_some_and(|ty| !tcx.is_scope_bound(ty))
}

/// The shares the body takes on a lent value under its own name.
fn lent_value_shares(body: &Body, tcx: &TyCtxt, lent: &Lent) -> Vec<LentShare> {
    let mut values: Vec<&Place> = Vec::new();
    for stmt in body.blocks.iter().flat_map(|block| &block.stmts) {
        if let Some((name, place, _)) = accounting_call(stmt)
            && lent_share_release(name).is_some()
            && lent.names_lent_value(place)
            && !values.contains(&place)
        {
            values.push(place);
        }
    }
    values
        .into_iter()
        .filter(|value| releases_plainly(body, tcx, value))
        .filter_map(|value| lent_share(body, value, value, &lent.idom, &lent.returns))
        .collect()
}

/// The shares the body takes on a lent value for the field of an aggregate it
/// only lends: the source is a lent parameter itself, or a lent copy made for
/// that field alone.
fn lent_aggregate_shares(
    body: &Body,
    tcx: &TyCtxt,
    callees: &CalleeParams,
    lent: &Lent,
) -> Vec<LentShare> {
    let mut shares = Vec::new();
    for stmt in body.blocks.iter().flat_map(|block| &block.stmts) {
        let StatementKind::Assign {
            place,
            rvalue: Rvalue::Aggregate { .. },
        } = &stmt.kind
        else {
            continue;
        };
        let aggregate = place.local;
        if !place.projection.is_empty()
            || aggregate.0 <= body.arity
            || body.locals[aggregate.0 as usize].region
        {
            continue;
        }
        let Some(fields) = lent_aggregate_fields(body, tcx, callees, aggregate, &lent.idom) else {
            continue;
        };
        for (field, source) in fields {
            let at = source.0 as usize;
            let held_by_caller = lent.itself.get(at).copied().unwrap_or(false)
                || (lent.copies.get(at).copied().unwrap_or(false)
                    && used_only_as_operand(body, source));
            let source = Place::local(source);
            if !held_by_caller || !releases_plainly(body, tcx, &source) {
                continue;
            }
            let holder = Place {
                local: aggregate,
                projection: vec![Projection::Field(field)],
            };
            shares.extend(lent_share(
                body,
                &source,
                &holder,
                &lent.idom,
                &lent.returns,
            ));
        }
    }
    shares
}

/// Drops the share a frame takes on a value its caller holds for the whole
/// call.
///
/// A parameter the body never writes keeps the caller's value from entry to
/// return, and the caller holds it that long. A retain of a field of such a
/// parameter, or of a local that is only ever a copy of one, paired with one
/// release at every return, therefore counts a share nothing needs: the value
/// cannot go away in between, and whatever else the body does with it keeps
/// its own count. The same holds for the share an aggregate takes on such a
/// value when the body only lends the aggregate to callees that borrow it.
/// Both halves of each pair go.
///
/// A map closure that builds a row from its element takes the first pair on
/// every counted field of the element, once per row; a handler that builds a
/// context for a view takes the second on every request.
pub(crate) fn elide_lent_shares(body: &mut Body, tcx: &TyCtxt, callees: &CalleeParams) {
    let Some(lent) = Lent::of(body, tcx, callees) else {
        return;
    };
    let mut shares = lent_value_shares(body, tcx, &lent);
    shares.extend(lent_aggregate_shares(body, tcx, callees, &lent));
    for share in shares {
        let (bi, si) = share.retain;
        body.blocks[bi].stmts[si].kind = StatementKind::Nop;
        for (bi, si) in share.releases {
            body.blocks[bi].stmts[si].kind = StatementKind::Nop;
        }
    }
}
