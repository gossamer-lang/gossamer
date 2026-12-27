// ---------------------------------------------------------------------------
// Both sides of an `if` that store to one element share the store.
// ---------------------------------------------------------------------------
//
// In `if c { xs[k] = a; i += 1 } else { xs[k] = b; j += 1 }` each side holds
// an index check of its own, and a check is control flow, so the backend has
// to keep the branch on `c`. With the store after the sides meet, they hold
// scalar arithmetic only, which it turns into conditional moves.
//
// The index is checked once, before the branch. In range, copies of the two
// sides run and share an unchecked store, and nothing on that path can panic.
// Out of range, the sides run as written, so a panic names the line of the
// side that ran and comes after whatever that side does first.

/// Most blocks followed on either side of a store, and before the branch.
const SHARED_STORE_BLOCKS: usize = 8;

/// Elements read so far, by vector and index local, with the local that holds
/// each one's value.
type KnownReads = HashMap<(Local, Local), Local>;

/// One side of the branch, from its first block to the block both sides
/// reach.
struct StoreSide {
    /// What runs before the store, with repeated element reads replaced by
    /// the value read before the branch.
    before: Vec<Statement>,
    vec: Local,
    index: Local,
    value: Operand,
    checked: bool,
    /// The block that ends in the store.
    store_block: usize,
    /// Each block reached after the store, with the statements run between
    /// the store and it.
    after: Vec<(usize, Vec<Statement>)>,
}

/// The local `operand` copies whole.
fn copied_local(operand: &Operand) -> Option<Local> {
    match operand {
        Operand::Copy(place) if place.projection.is_empty() => Some(place.local),
        _ => None,
    }
}

fn is_plain_scalar(body: &Body, tcx: &TyCtxt, local: Local) -> bool {
    matches!(
        tcx.kind_of(body.local_ty(local)),
        TyKind::Int(_) | TyKind::Bool | TyKind::Char | TyKind::Float(_)
    )
}

/// The local `stmt` assigns, when it is scalar work on whole locals that can
/// neither panic nor touch memory.
fn quiet_scalar_target(body: &Body, tcx: &TyCtxt, stmt: &Statement) -> Option<Local> {
    let StatementKind::Assign { place, rvalue } = &stmt.kind else {
        return None;
    };
    let quiet = |operand: &Operand| match operand {
        Operand::Const(ConstValue::Int(_) | ConstValue::Bool(_)) => true,
        _ => copied_local(operand).is_some_and(|local| is_plain_scalar(body, tcx, local)),
    };
    let allowed = match rvalue {
        Rvalue::Use(operand) => quiet(operand),
        Rvalue::BinaryOp { op, lhs, rhs } => {
            matches!(
                op,
                BinOp::WrappingAdd
                    | BinOp::WrappingSub
                    | BinOp::WrappingMul
                    | BinOp::BitAnd
                    | BinOp::BitOr
                    | BinOp::BitXor
                    | BinOp::Eq
                    | BinOp::Ne
                    | BinOp::Lt
                    | BinOp::Le
                    | BinOp::Gt
                    | BinOp::Ge
            ) && quiet(lhs)
                && quiet(rhs)
        }
        _ => false,
    };
    (allowed && place.projection.is_empty() && is_plain_scalar(body, tcx, place.local))
        .then_some(place.local)
}

/// The element type of the vector `vec` holds or refers to.
fn scalar_element(body: &Body, tcx: &TyCtxt, vec: Local) -> Option<Ty> {
    let mut ty = body.local_ty(vec);
    if let TyKind::Ref { inner, .. } = tcx.kind_of(ty) {
        ty = *inner;
    }
    match tcx.kind_of(ty) {
        TyKind::Vec(element) | TyKind::Slice(element) => Some(*element),
        _ => None,
    }
}

/// Forgets every read that names `written`.
fn forget_reads(known: &mut KnownReads, written: Local) {
    known.retain(|(vec, index), value| {
        *vec != written && *index != written && *value != written
    });
}

/// The vector, index, and destination of a block ending in an element read.
fn element_read(terminator: &Terminator) -> Option<(Local, Local, Local, BlockId)> {
    let Terminator::Call {
        callee: Operand::Const(ConstValue::Str(name)),
        args,
        destination,
        target: Some(target),
    } = terminator
    else {
        return None;
    };
    let ("gos_rt_vec_get_i64" | "gos_rt_vec_get_i64_unchecked", [vec, index]) =
        (name.as_str(), args.as_slice())
    else {
        return None;
    };
    destination
        .projection
        .is_empty()
        .then_some((copied_local(vec)?, copied_local(index)?, destination.local, *target))
}

/// The elements whose values are at hand when block `at` branches, from the
/// blocks that always run just before it.
fn reads_before_branch(
    body: &Body,
    tcx: &TyCtxt,
    preds: &[Vec<usize>],
    at: usize,
) -> KnownReads {
    let mut chain = vec![at];
    while chain.len() < SHARED_STORE_BLOCKS
        && let [pred] = preds[chain[chain.len() - 1]].as_slice()
        && !chain.contains(pred)
    {
        chain.push(*pred);
    }
    let mut known = KnownReads::new();
    for &block in chain.iter().rev() {
        let block = &body.blocks[block];
        for stmt in &block.stmts {
            match quiet_scalar_target(body, tcx, stmt) {
                Some(written) => forget_reads(&mut known, written),
                None => known.clear(),
            }
        }
        match &block.terminator {
            Terminator::Goto { .. } | Terminator::SwitchInt { .. } => {}
            terminator => match element_read(terminator) {
                Some((vec, index, value, _)) => {
                    forget_reads(&mut known, value);
                    if value != vec && value != index {
                        known.insert((vec, index), value);
                    }
                }
                None => known.clear(),
            },
        }
    }
    known
}

/// Reads the side of a branch that starts at block `start`.
fn store_side(
    body: &Body,
    tcx: &TyCtxt,
    preds: &[Vec<usize>],
    mut known: KnownReads,
    start: usize,
) -> Option<StoreSide> {
    let mut before = Vec::new();
    let mut at = start;
    for _ in 0..SHARED_STORE_BLOCKS {
        if preds[at].len() != 1 {
            return None;
        }
        let block = &body.blocks[at];
        for stmt in &block.stmts {
            forget_reads(&mut known, quiet_scalar_target(body, tcx, stmt)?);
            before.push(stmt.clone());
        }
        if let Terminator::Goto { target } = &block.terminator {
            at = target.0 as usize;
            continue;
        }
        if let Some((vec, index, into, target)) = element_read(&block.terminator) {
            let value = *known.get(&(vec, index))?;
            if body.local_ty(value) != body.local_ty(into) || !is_plain_scalar(body, tcx, into) {
                return None;
            }
            if into != value {
                forget_reads(&mut known, into);
                before.push(Statement {
                    kind: StatementKind::Assign {
                        place: Place::local(into),
                        rvalue: Rvalue::Use(Operand::Copy(Place::local(value))),
                    },
                    span: block.terminator_span.unwrap_or(block.span),
                    inlined: block.terminator_inlined.clone(),
                });
            }
            at = target.0 as usize;
            continue;
        }
        return store_and_after(body, tcx, before, at);
    }
    None
}

/// Reads the store block `at` ends in and what follows it.
fn store_and_after(
    body: &Body,
    tcx: &TyCtxt,
    before: Vec<Statement>,
    at: usize,
) -> Option<StoreSide> {
    let Terminator::Call {
        callee: Operand::Const(ConstValue::Str(name)),
        args,
        target: Some(target),
        ..
    } = &body.blocks[at].terminator
    else {
        return None;
    };
    let checked = match name.as_str() {
        "gos_rt_vec_set_i64" => true,
        "gos_rt_vec_set_i64_unchecked" => false,
        _ => return None,
    };
    let [vec, index, value] = args.as_slice() else {
        return None;
    };
    let mut side = StoreSide {
        before,
        vec: copied_local(vec)?,
        index: copied_local(index)?,
        value: value.clone(),
        checked,
        store_block: at,
        after: Vec::new(),
    };
    let mut stmts = Vec::new();
    let mut next = target.0 as usize;
    for _ in 0..SHARED_STORE_BLOCKS {
        side.after.push((next, stmts.clone()));
        let block = &body.blocks[next];
        let Terminator::Goto { target } = &block.terminator else {
            break;
        };
        if !block
            .stmts
            .iter()
            .all(|stmt| quiet_scalar_target(body, tcx, stmt).is_some())
        {
            break;
        }
        stmts.extend(block.stmts.iter().cloned());
        next = target.0 as usize;
    }
    Some(side)
}

/// Moves a store both sides of an `if` make to one element of one vector to
/// the point where the sides meet.
pub(crate) fn share_stores_of_branches(body: &mut Body, tcx: &TyCtxt) {
    let mut preds = block_predecessors(body);
    let mut changed = false;
    for at in 0..body.blocks.len() {
        let Terminator::SwitchInt { arms, default, .. } = &body.blocks[at].terminator else {
            continue;
        };
        let [(_, first)] = arms.as_slice() else {
            continue;
        };
        let (first, second) = (first.0 as usize, default.0 as usize);
        if first == second {
            continue;
        }
        let known = reads_before_branch(body, tcx, &preds, at);
        let Some(one) = store_side(body, tcx, &preds, known.clone(), first) else {
            continue;
        };
        let Some(other) = store_side(body, tcx, &preds, known, second) else {
            continue;
        };
        if share_store(body, tcx, at, &one, &other) {
            changed = true;
            preds = block_predecessors(body);
        }
    }
    if changed {
        dead_block_sweep(body);
    }
}

fn block_predecessors(body: &Body) -> Vec<Vec<usize>> {
    let mut preds = vec![Vec::new(); body.blocks.len()];
    for (at, block) in body.blocks.iter().enumerate() {
        for next in crate::preempt::successors(&block.terminator) {
            preds[next].push(at);
        }
    }
    preds
}

/// Where and how two sides of a branch can share one store.
struct Meeting {
    /// The block both sides go on in after the store.
    block: usize,
    /// What each side runs between its store and `block`.
    one_after: Vec<Statement>,
    other_after: Vec<Statement>,
    /// Where the store's call puts its answer.
    destination: Place,
    bool_ty: Ty,
    value_ty: Ty,
}

/// How `one` and `other`, the sides of the branch ending block `at`, can share
/// a store, or `None` when they write different elements or values of a type
/// the store does not take.
fn meeting(
    body: &Body,
    tcx: &TyCtxt,
    at: usize,
    one: &StoreSide,
    other: &StoreSide,
) -> Option<Meeting> {
    let Terminator::SwitchInt { discriminant, .. } = &body.blocks[at].terminator else {
        return None;
    };
    let bool_ty = copied_local(discriminant)
        .map(|local| body.local_ty(local))
        .filter(|ty| matches!(tcx.kind_of(*ty), TyKind::Bool))?;
    let index_ty = body.local_ty(one.index);
    let same_element = one.vec == other.vec
        && body.local_ty(other.index) == index_ty
        && matches!(tcx.kind_of(index_ty), TyKind::Int(gossamer_types::IntTy::I64))
        && vec_elem_is_unchecked_scalar(body, tcx, one.vec);
    let value_ty = scalar_element(body, tcx, one.vec)?;
    let holds_element = |value: &Operand| match value {
        Operand::Const(_) => true,
        _ => copied_local(value).is_some_and(|local| body.local_ty(local) == value_ty),
    };
    if !same_element || !holds_element(&one.value) || !holds_element(&other.value) {
        return None;
    }
    let (block, one_after, other_after) = one.after.iter().find_map(|(block, stmts)| {
        let (_, theirs) = other.after.iter().find(|(theirs, _)| theirs == block)?;
        Some((*block, stmts.clone(), theirs.clone()))
    })?;
    // The two indexes are one value when neither side writes the local first.
    let writes_index = |side: &StoreSide| {
        side.before.iter().any(|stmt| {
            matches!(&stmt.kind, StatementKind::Assign { place, .. } if place.local == one.index)
        })
    };
    if one.index != other.index || writes_index(one) || writes_index(other) {
        return None;
    }
    let Terminator::Call { destination, .. } = &body.blocks[one.store_block].terminator else {
        return None;
    };
    Some(Meeting {
        block,
        one_after,
        other_after,
        destination: destination.clone(),
        bool_ty,
        value_ty,
    })
}

/// Rewrites the branch ending block `at` so that `one` and `other` meet
/// before their store. Answers whether it did.
fn share_store(
    body: &mut Body,
    tcx: &TyCtxt,
    at: usize,
    one: &StoreSide,
    other: &StoreSide,
) -> bool {
    let Some(Meeting {
        block: meet,
        one_after,
        other_after,
        destination,
        bool_ty,
        value_ty,
    }) = meeting(body, tcx, at, one, other)
    else {
        return false;
    };
    let index_ty = body.local_ty(one.index);
    let checked = one.checked || other.checked;
    // The sides may step the index after their store, so it is kept as it was.
    let index = fresh_local(body, index_ty);
    let value = fresh_local(body, value_ty);
    let base = body.blocks.len();
    let id = |offset: usize| BlockId(u32::try_from(base + offset).expect("block overflow"));
    let span = body.blocks[at].span;
    let copy = |local: Local| Operand::Copy(Place::local(local));
    let assign = |local: Local, rvalue: Rvalue| Statement {
        kind: StatementKind::Assign {
            place: Place::local(local),
            rvalue,
        },
        span,
        inlined: None,
    };
    let block = |offset: usize, stmts: Vec<Statement>, terminator: Terminator| BasicBlock {
        id: id(offset),
        stmts,
        terminator,
        span,
        terminator_span: None,
        terminator_inlined: None,
    };

    let mut new_blocks = Vec::new();
    for (offset, (side, after)) in [(one, one_after), (other, other_after)]
        .into_iter()
        .enumerate()
    {
        let mut stmts = side.before.clone();
        stmts.push(assign(index, Rvalue::Use(copy(side.index))));
        stmts.push(assign(value, Rvalue::Use(side.value.clone())));
        stmts.extend(after);
        new_blocks.push(block(offset, stmts, Terminator::Goto { target: id(2) }));
    }
    let store = Terminator::Call {
        callee: Operand::Const(ConstValue::Str("gos_rt_vec_set_i64_unchecked".to_string())),
        args: vec![copy(one.vec), copy(index), copy(value)],
        destination,
        target: Some(BlockId(u32::try_from(meet).expect("block overflow"))),
    };
    new_blocks.push(block(2, Vec::new(), store));

    let mut branch = body.blocks[at].terminator.clone();
    let as_written = branch.clone();
    if let Terminator::SwitchInt { arms, default, .. } = &mut branch {
        arms[0].1 = id(0);
        *default = id(1);
    }
    if checked {
        let len = fresh_local(body, index_ty);
        let not_negative = fresh_local(body, bool_ty);
        let below_len = fresh_local(body, bool_ty);
        let test = |into: Local, op: BinOp, rhs: Operand| {
            let lhs = copy(one.index);
            assign(into, Rvalue::BinaryOp { op, lhs, rhs })
        };
        let in_range = |on: Local, next: usize| Terminator::SwitchInt {
            discriminant: copy(on),
            arms: vec![(0, id(6))],
            default: id(next),
        };
        let zero = Operand::Const(ConstValue::Int(0));
        new_blocks.push(block(
            3,
            vec![test(not_negative, BinOp::Ge, zero)],
            in_range(not_negative, 4),
        ));
        new_blocks.push(block(
            4,
            vec![test(below_len, BinOp::Lt, copy(len))],
            in_range(below_len, 5),
        ));
        new_blocks.push(block(5, Vec::new(), branch));
        new_blocks.push(block(6, Vec::new(), as_written));
        body.blocks[at].terminator = Terminator::Call {
            callee: Operand::Const(ConstValue::Str("gos_rt_vec_len".to_string())),
            args: vec![copy(one.vec)],
            destination: Place::local(len),
            target: Some(id(3)),
        };
    } else {
        body.blocks[at].terminator = branch;
    }
    body.blocks.extend(new_blocks);
    true
}
