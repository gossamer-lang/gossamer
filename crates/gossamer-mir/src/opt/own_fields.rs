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
