//! Struct locals that name a value the function cannot change.
//!
//! A struct local that is only read field by field, and is only ever given a
//! whole value from a parameter the function never writes or from the payload
//! an `unwrap` answers, is the same value as its source for as long as the
//! function runs: nothing it calls can write either one. Such a local holds the
//! source's address in place of a copy, so a walk that steps from one value to
//! the next (`node = node.right.unwrap()`) reads each field where it is
//! instead of copying every field at each step.

use std::collections::HashSet;

use gossamer_mir::{
    Body, ConstValue, Local, Operand, Place, Projection, Rvalue, StatementKind, Terminator,
};
use gossamer_types::{TyCtxt, TyKind};

use crate::lower::{is_aggregate, slot_count};

/// The struct locals of `body` that may hold their source's address.
pub(crate) fn node_alias_locals(body: &Body, tcx: &TyCtxt) -> HashSet<Local> {
    if !calls_only_runtime(body) || writes_through_reference(body) {
        return HashSet::new();
    }
    (body.arity as usize + 1..body.locals.len())
        .map(|i| Local(i as u32))
        .filter(|&local| is_struct(tcx, body.local_ty(local)))
        .filter(|&local| only_read_in_place(body, local))
        .collect()
}

/// Whether `ty` is a struct of more than one slot.
fn is_struct(tcx: &TyCtxt, ty: gossamer_types::Ty) -> bool {
    matches!(tcx.kind(ty), Some(TyKind::Adt { .. }))
        && is_aggregate(tcx, ty)
        && slot_count(tcx, ty).is_some_and(|n| n > 1)
}

/// Whether every call `body` makes is to the runtime, which writes no value of
/// the program's it is not handed.
fn calls_only_runtime(body: &Body) -> bool {
    body.blocks.iter().all(|block| match &block.terminator {
        Terminator::Call { callee, .. } => {
            matches!(callee, Operand::Const(ConstValue::Str(name)) if name.starts_with("gos_rt_") || name.starts_with("gos_"))
        }
        _ => true,
    })
}

/// Whether `body` writes through a dereference anywhere.
fn writes_through_reference(body: &Body) -> bool {
    body.blocks
        .iter()
        .flat_map(|block| &block.stmts)
        .any(|stmt| {
            matches!(&stmt.kind, StatementKind::Assign { place, .. }
            if place.projection.iter().any(|step| matches!(step, Projection::Deref)))
        })
}

/// Whether a place reads a field of `local`.
fn reads_field_of(place: &Place, local: Local) -> bool {
    place.local == local && matches!(place.projection.first(), Some(Projection::Field(_)))
}

/// Whether `op` names `local` other than to read one of its fields.
fn names_whole(op: &Operand, local: Local) -> bool {
    matches!(op, Operand::Copy(place) if place.local == local && !reads_field_of(place, local))
}

/// Whether `local` is read only through its fields, and given whole values
/// only from an unwritten parameter or an `unwrap`'s payload.
fn only_read_in_place(body: &Body, local: Local) -> bool {
    let params = 1..=body.arity as usize;
    let param_written = |param: Local| {
        body.blocks.iter().flat_map(|block| &block.stmts).any(|stmt| {
            matches!(&stmt.kind, StatementKind::Assign { place, .. } if place.local == param)
        })
    };
    let mut field_refs: Vec<Local> = Vec::new();
    let mut assigned = false;
    for block in &body.blocks {
        for stmt in &block.stmts {
            let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                continue;
            };
            if place.local == local {
                let Rvalue::Use(Operand::Copy(source)) = rvalue else {
                    return false;
                };
                if !place.projection.is_empty()
                    || !source.projection.is_empty()
                    || !params.contains(&(source.local.0 as usize))
                    || param_written(source.local)
                {
                    return false;
                }
                assigned = true;
                continue;
            }
            match rvalue {
                Rvalue::Ref { place: target, .. } if target.local == local => {
                    if !reads_field_of(target, local) || !place.projection.is_empty() {
                        return false;
                    }
                    field_refs.push(place.local);
                }
                Rvalue::Ref { .. } => {}
                _ if rvalue_mentions(rvalue, local) => return false,
                _ => {}
            }
        }
        match &block.terminator {
            Terminator::Call {
                callee,
                args,
                destination,
                ..
            } => {
                if destination.local == local {
                    let unwrap = matches!(callee, Operand::Const(ConstValue::Str(name))
                        if name == "gos_rt_option_unwrap" || name == "gos_rt_result_unwrap");
                    if !unwrap || !destination.projection.is_empty() {
                        return false;
                    }
                    assigned = true;
                }
                if args.iter().any(|a| names_whole(a, local)) {
                    return false;
                }
            }
            Terminator::SwitchInt { discriminant, .. } if names_whole(discriminant, local) => {
                return false;
            }
            Terminator::Return if local == Local(0) => return false,
            _ => {}
        }
    }
    // A field's address only feeds a read of the `Option` held there.
    assigned
        && field_refs.iter().all(|&r| {
            body.blocks
                .iter()
                .flat_map(|block| &block.stmts)
                .all(|stmt| match &stmt.kind {
                    StatementKind::Assign { place, rvalue } => {
                        if place.local == r {
                            return matches!(rvalue, Rvalue::Ref { .. });
                        }
                        match rvalue {
                            Rvalue::CallIntrinsic { name, args }
                                if args
                                    .iter()
                                    .any(|a| matches!(a, Operand::Copy(p) if p.local == r)) =>
                            {
                                *name == "gos_rt_niche_option_load"
                            }
                            Rvalue::Use(Operand::Copy(p)) => p.local != r,
                            _ => true,
                        }
                    }
                    _ => true,
                })
                && body.blocks.iter().all(|block| {
                    !matches!(&block.terminator, Terminator::Call { args, .. }
                    if args.iter().any(|a| matches!(a, Operand::Copy(p) if p.local == r)))
                })
        })
}

/// Whether `rvalue` names `local` other than to read one of its fields.
fn rvalue_mentions(rvalue: &Rvalue, local: Local) -> bool {
    match rvalue {
        Rvalue::Use(op)
        | Rvalue::UnaryOp { operand: op, .. }
        | Rvalue::Cast { operand: op, .. } => names_whole(op, local),
        Rvalue::Repeat { value, .. } => names_whole(value, local),
        Rvalue::BinaryOp { lhs, rhs, .. } => names_whole(lhs, local) || names_whole(rhs, local),
        Rvalue::Aggregate { operands, .. } => operands.iter().any(|op| names_whole(op, local)),
        Rvalue::CallIntrinsic { args, .. } => args.iter().any(|op| names_whole(op, local)),
        Rvalue::Len(place) | Rvalue::Ref { place, .. } => place.local == local,
        Rvalue::StaticLoad(_) => false,
    }
}
