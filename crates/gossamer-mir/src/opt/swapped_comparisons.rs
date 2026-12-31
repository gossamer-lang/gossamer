// ---------------------------------------------------------------------------
// `a < b` followed by `b < a` compares the two values once.
// ---------------------------------------------------------------------------

/// The result of `a < b` on text, and the two variables compared.
fn text_less_than(body: &Body, tcx: &TyCtxt, stmt: &Statement) -> Option<(Local, Local, Local)> {
    let StatementKind::Assign {
        place,
        rvalue:
            Rvalue::BinaryOp {
                op: BinOp::Lt,
                lhs: Operand::Copy(lhs),
                rhs: Operand::Copy(rhs),
            },
    } = &stmt.kind
    else {
        return None;
    };
    let is_text = |p: &Place| {
        p.projection.is_empty()
            && matches!(tcx.kind_of(body.locals[p.local.0 as usize].ty), TyKind::String)
    };
    (place.projection.is_empty() && is_text(lhs) && is_text(rhs))
        .then_some((place.local, lhs.local, rhs.local))
}

/// The block a test of `flag` continues in when it is false.
fn when_false(terminator: &Terminator, flag: Local) -> Option<usize> {
    match terminator {
        Terminator::SwitchInt {
            discriminant: Operand::Copy(p),
            arms,
            ..
        } if p.local == flag && p.projection.is_empty() => match arms.as_slice() {
            [(0, target)] => Some(target.0 as usize),
            _ => None,
        },
        _ => None,
    }
}

/// How often each block is entered from another.
fn entry_counts(body: &Body) -> Vec<usize> {
    let mut counts = vec![0; body.blocks.len()];
    for block in &body.blocks {
        for next in successor_indices(&block.terminator) {
            counts[next] += 1;
        }
    }
    counts
}

/// A comparison that is less than zero for the first of two values and is
/// asked again with the values swapped once the first test failed, as
/// `if a < b { -1 } else if b < a { 1 } else { 0 }` does. The sign of the
/// first result already decides the second test: no statement runs between the
/// two, so both read the same values. `sign_ty` is `i32`.
pub(crate) fn compare_swapped_values_once(body: &mut Body, tcx: &TyCtxt, sign_ty: Ty) {
    let is_real = |stmt: &&Statement| !matches!(stmt.kind, StatementKind::Nop);
    let entries = entry_counts(body);
    let mut texts = Vec::new();
    let mut lists = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        if let Some(stmt) = block.stmts.iter().rfind(is_real)
            && let Some((flag, a, b)) = text_less_than(body, tcx, stmt)
            && let Some(next) = when_false(&block.terminator, flag)
            && entries[next] == 1
            && let Some(si) = body.blocks[next]
                .stmts
                .iter()
                .position(|stmt| is_real(&stmt))
            && let Some((_, c, d)) = text_less_than(body, tcx, &body.blocks[next].stmts[si])
            && a == d
            && b == c
        {
            let first = block.stmts.iter().rposition(|stmt| is_real(&stmt)).unwrap_or(0);
            texts.push(((bi, first), (next, si)));
        }
        if let Some((result, test, a, b, tags)) = list_comparison(block)
            && entries[test] == 1
            && let [Statement {
                kind:
                    StatementKind::Assign {
                        place: flag,
                        rvalue:
                            Rvalue::BinaryOp {
                                op: BinOp::Lt,
                                lhs: Operand::Copy(sign),
                                rhs: Operand::Const(ConstValue::Int(0)),
                            },
                    },
                ..
            }] = body.blocks[test]
                .stmts
                .iter()
                .filter(is_real)
                .collect::<Vec<_>>()
                .as_slice()
            && sign.local == result
            && sign.projection.is_empty()
            && flag.projection.is_empty()
            && let Some(next) = when_false(&body.blocks[test].terminator, flag.local)
            && entries[next] == 1
            && !body.blocks[next].stmts.iter().any(|stmt| is_real(&stmt))
            && let Some((again, after, c, d, same_tags)) = list_comparison(&body.blocks[next])
            && tags == same_tags
            && a == d
            && b == c
        {
            lists.push((next, again, after, result));
        }
    }
    for (first, second) in texts {
        share_text_comparison(body, sign_ty, first, second);
    }
    for (next, again, after, result) in lists {
        negate_list_comparison(&mut body.blocks[next], again, after, result);
    }
}

/// Compares two texts once: the statement at `(bi, si)` becomes a test for a
/// negative sign, and the one at `(next, at)` a test for a positive one.
fn share_text_comparison(
    body: &mut Body,
    sign_ty: Ty,
    (bi, si): (usize, usize),
    (next, at): (usize, usize),
) {
    let sign = Local(u32::try_from(body.locals.len()).unwrap_or(u32::MAX));
    body.locals.push(LocalDecl {
        ty: sign_ty,
        debug_name: None,
        mutable: false,
        region: false,
    });
    let first = &mut body.blocks[bi].stmts[si];
    let span = first.span;
    let StatementKind::Assign {
        rvalue: comparison, ..
    } = &mut first.kind
    else {
        return;
    };
    let sign_test = |op| Rvalue::BinaryOp {
        op,
        lhs: Operand::Copy(Place::local(sign)),
        rhs: Operand::Const(ConstValue::Int(0)),
    };
    let Rvalue::BinaryOp { lhs, rhs, .. } = std::mem::replace(comparison, sign_test(BinOp::Lt))
    else {
        return;
    };
    body.blocks[bi].stmts.insert(
        si,
        Statement {
            kind: StatementKind::Assign {
                place: Place::local(sign),
                rvalue: Rvalue::CallIntrinsic {
                    name: "gos_rt_str_compare",
                    args: vec![lhs, rhs],
                },
            },
            span,
            inlined: None,
        },
    );
    if let StatementKind::Assign { rvalue, .. } = &mut body.blocks[next].stmts[at].kind {
        *rvalue = sign_test(BinOp::Gt);
    }
}

/// Ends `block` with `again` as the negated `result`, in place of the swapped
/// comparison that continued at `after`.
fn negate_list_comparison(block: &mut BasicBlock, again: Local, after: usize, result: Local) {
    block.stmts.push(Statement {
        kind: StatementKind::Assign {
            place: Place::local(again),
            rvalue: Rvalue::BinaryOp {
                op: BinOp::WrappingSub,
                lhs: Operand::Const(ConstValue::Int(0)),
                rhs: Operand::Copy(Place::local(result)),
            },
        },
        span: block.span,
        inlined: None,
    });
    block.terminator = Terminator::Goto {
        target: BlockId(u32::try_from(after).unwrap_or(u32::MAX)),
    };
}

/// The comparison of two lists `block` ends with: its result, the block after
/// it, the lists, and the description of their elements.
fn list_comparison(block: &BasicBlock) -> Option<(Local, usize, Local, Local, &str)> {
    let Terminator::Call {
        callee: Operand::Const(ConstValue::Str(name)),
        args,
        destination,
        target: Some(target),
    } = &block.terminator
    else {
        return None;
    };
    let [
        Operand::Copy(a),
        Operand::Copy(b),
        Operand::Const(ConstValue::Str(tags)),
    ] = args.as_slice()
    else {
        return None;
    };
    // A `cmp` the program writes may return anything for the swapped pair and
    // may do more than compare, so each of its calls stays.
    let written = tags.contains(char::from(gossamer_abi::DESC_DECLARED));
    (name == "gos_rt_vec_desc_cmp"
        && !written
        && a.projection.is_empty()
        && b.projection.is_empty()
        && destination.projection.is_empty())
    .then_some((
        destination.local,
        target.0 as usize,
        a.local,
        b.local,
        tags.as_str(),
    ))
}
