//! Keeps a closure's captured numbers in the frame that creates it.
//!
//! A closure value points at a block with the function's address and its
//! captures. When every use of that value is a direct call to a body that only
//! reads the block, the block cannot outlive the frame, so a tuple local takes
//! its place and its counts go away. Only captures without counts of their own
//! qualify: a block with a layout descriptor stays on the heap.

use std::collections::HashSet;

use gossamer_types::{IntTy, TyCtxt, TyKind};

use crate::ir::{
    AggregateKind, Body, ConstValue, Local, LocalDecl, Operand, Place, Rvalue, Statement,
    StatementKind, Terminator,
};
use crate::opt::{stmt_mentions_local, term_mentions_local};

const WORD: i128 = 8;

/// The closure bodies that only load from their captures.
pub(crate) fn capture_readers(bodies: &[Body]) -> HashSet<String> {
    bodies
        .iter()
        .filter(|body| body.name.starts_with("__closure") && only_loads_captures(body))
        .map(|body| body.name.clone())
        .collect()
}

/// Whether `body` uses its first parameter as the base of loads and nothing
/// else.
fn only_loads_captures(body: &Body) -> bool {
    let env = Local(1);
    let loads = |args: &[Operand]| matches!(args, [base, offset] if is_local(base, env) && !reads(offset, env));
    body.arity >= 1
        && body.blocks.iter().all(|block| {
            block.stmts.iter().all(|stmt| {
                !stmt_mentions_local(stmt, env)
                    || matches!(
                        &stmt.kind,
                        StatementKind::Assign {
                            place,
                            rvalue: Rvalue::CallIntrinsic { name: "gos_load", args },
                        } if place.local != env && loads(args)
                    )
            }) && (!term_mentions_local(&block.terminator, env)
                || matches!(
                    &block.terminator,
                    Terminator::Call { callee, args, destination, .. }
                        if callee_name(callee) == Some("gos_load")
                            && destination.local != env
                            && loads(args)
                ))
        })
}

/// Moves each closure block of `body` that stays in the frame into a local.
pub(crate) fn keep_closures_in_frame(body: &mut Body, readers: &HashSet<String>, tcx: &mut TyCtxt) {
    let mut found = Vec::new();
    for (block, code) in body.blocks.iter().enumerate() {
        for (at, stmt) in code.stmts.iter().enumerate() {
            if let Some((env, words)) = allocated_block(body, stmt)
                && let Some(names) = names_of_block(body, env, readers)
            {
                found.push((block, at, words, names));
            }
        }
    }
    // Statements are only replaced here, so the positions found stay valid;
    // the slot initializers go in afterwards, last position first.
    for (_, _, _, names) in &found {
        for stmt in body.blocks.iter_mut().flat_map(|block| &mut block.stmts) {
            if counted_name(stmt).is_some_and(|name| names.contains(&name)) {
                stmt.kind = StatementKind::Nop;
            }
        }
    }
    for (block, at, words, _) in found.into_iter().rev() {
        let word = tcx.int_ty(IntTy::I64);
        let ty = tcx.intern(TyKind::Tuple(vec![word; words]));
        let slot = Local(u32::try_from(body.locals.len()).expect("local count fits in u32"));
        body.locals.push(LocalDecl {
            ty,
            debug_name: None,
            mutable: true,
            region: false,
        });
        let stmts = &mut body.blocks[block].stmts;
        let mut fill = stmts[at].clone();
        fill.kind = StatementKind::Assign {
            place: Place::local(slot),
            rvalue: Rvalue::Aggregate {
                kind: AggregateKind::Tuple,
                operands: vec![Operand::Const(ConstValue::Int(0)); words],
            },
        };
        if let StatementKind::Assign { rvalue, .. } = &mut stmts[at].kind {
            *rvalue = Rvalue::Ref {
                mutable: true,
                place: Place::local(slot),
            };
        }
        stmts.insert(at, fill);
    }
}

/// The local `stmt` allocates a closure block into, and the block's words,
/// when none of them is counted.
fn allocated_block(body: &Body, stmt: &Statement) -> Option<(Local, usize)> {
    let StatementKind::Assign {
        place,
        rvalue:
            Rvalue::CallIntrinsic {
                name: "gos_rc_alloc",
                args,
            },
    } = &stmt.kind
    else {
        return None;
    };
    let [size, Operand::Const(ConstValue::Str(layout))] = args.as_slice() else {
        return None;
    };
    let Operand::Const(ConstValue::Int(size)) = super::flat_carriers::constant_operand(body, size)
    else {
        return None;
    };
    if !place.projection.is_empty() || !layout.is_empty() || size <= 0 || size % WORD != 0 {
        return None;
    }
    Some((place.local, usize::try_from(size / WORD).ok()?))
}

/// Every local that points to the block allocated into `env`, or `None` when
/// the block could outlive the frame. Each local has one definition, so a use
/// always reads the block of the current pass through a loop.
fn names_of_block(body: &Body, env: Local, readers: &HashSet<String>) -> Option<HashSet<Local>> {
    let mut names = HashSet::new();
    let mut next = vec![env];
    while let Some(name) = next.pop() {
        if !names.insert(name) {
            continue;
        }
        if name == Local(0) || name.0 <= body.arity {
            return None;
        }
        let mut definitions = 0;
        for block in &body.blocks {
            for stmt in &block.stmts {
                if !stmt_mentions_local(stmt, name) || counted_name(stmt) == Some(name) {
                    continue;
                }
                let StatementKind::Assign { place, rvalue } = &stmt.kind else {
                    return None;
                };
                if place.local == name {
                    if !place.projection.is_empty() {
                        return None;
                    }
                    // Zero marks a name that has no block.
                    if !matches!(rvalue, Rvalue::Use(Operand::Const(ConstValue::Int(0)))) {
                        definitions += 1;
                    }
                    continue;
                }
                match rvalue {
                    Rvalue::Use(from) if is_local(from, name) && place.projection.is_empty() => {
                        next.push(place.local);
                    }
                    Rvalue::CallIntrinsic {
                        name: "gos_store",
                        args,
                    } if is_local(&args[0], name)
                        && !args[1..].iter().any(|arg| reads(arg, name)) => {}
                    _ => return None,
                }
            }
            if term_mentions_local(&block.terminator, name) {
                let Terminator::Call {
                    callee,
                    args,
                    destination,
                    ..
                } = &block.terminator
                else {
                    return None;
                };
                let direct = callee_name(callee).is_some_and(|callee| readers.contains(callee))
                    && args.first().is_some_and(|arg| is_local(arg, name))
                    && !args[1..].iter().any(|arg| reads(arg, name))
                    && destination.local != name;
                if !direct {
                    return None;
                }
            }
        }
        if definitions != 1 {
            return None;
        }
    }
    Some(names)
}

/// The local whose count `stmt` raises or lowers.
fn counted_name(stmt: &Statement) -> Option<Local> {
    match &stmt.kind {
        StatementKind::Assign {
            place,
            rvalue:
                Rvalue::CallIntrinsic {
                    name: "gos_rt_rc_release" | "gos_rt_rc_retain",
                    args,
                },
        } => match args.as_slice() {
            [Operand::Copy(value)] if value.projection.is_empty() && value.local != place.local => {
                Some(value.local)
            }
            _ => None,
        },
        _ => None,
    }
}

fn callee_name(callee: &Operand) -> Option<&str> {
    match callee {
        Operand::Const(ConstValue::Str(name)) => Some(name),
        _ => None,
    }
}

fn is_local(operand: &Operand, local: Local) -> bool {
    matches!(operand, Operand::Copy(place) if place.local == local && place.projection.is_empty())
}

fn reads(operand: &Operand, local: Local) -> bool {
    matches!(operand, Operand::Copy(place) if place.local == local)
}
