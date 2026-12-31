//! Raises a panic that a runtime helper recorded.
//!
//! A helper that changes a table or builds a list cannot stop half way when the
//! `cmp`, `eq`, or closure it calls panics. It records the panic and finishes,
//! and the compiled code raises it before it does anything else.

use std::collections::HashSet;

use gossamer_types::{ArrayLen, Ty, TyCtxt, TyKind};

use crate::ir::{
    BasicBlock, BinOp, BlockId, Body, ConstValue, Local, LocalDecl, Operand, Place, Rvalue,
    Statement, StatementKind, Terminator,
};

/// Raises the recorded panic, if there is one.
const RAISE: &str = "gos_rt_raise_recorded_panic";

/// Adds a check after each call in `body` that builds a list with a closure, and
/// after each operation that may call a `cmp` or `eq` the program writes.
pub(crate) fn raise_recorded_panics(body: &mut Body, tcx: &TyCtxt, unit: Ty) {
    let mut reach = OwnOrder {
        tcx,
        seen: HashSet::new(),
    };
    let ordered: Vec<bool> = body
        .locals
        .iter()
        .map(|local| {
            reach.seen.clear();
            reach.reaches(local.ty)
        })
        .collect();
    let compares = ordered.contains(&true);
    let records = |name: &str| builds_with_closure(name) || (compares && compares_values(name));
    let mut points: Vec<(usize, usize)> = Vec::new();
    let predecessors = crate::opt::block_predecessor_counts(body);
    for bi in 0..body.blocks.len() {
        for si in 0..body.blocks[bi].stmts.len() {
            if statement_records(&body.blocks[bi].stmts[si], &ordered, &records) {
                points.push((bi, settled(&body.blocks[bi].stmts, si + 1)));
            }
        }
        let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            target: Some(target),
            ..
        } = &body.blocks[bi].terminator
        else {
            continue;
        };
        if !records(name) {
            continue;
        }
        let target = *target;
        let at = if predecessors[target.0 as usize] == 1 {
            target.0 as usize
        } else {
            let edge = push_block(body, bi, Vec::new(), Terminator::Goto { target });
            if let Terminator::Call { target, .. } = &mut body.blocks[bi].terminator {
                *target = Some(edge);
            }
            edge.0 as usize
        };
        points.push((at, settled(&body.blocks[at].stmts, 0)));
    }
    points.sort_unstable();
    points.dedup();
    for (bi, si) in points.into_iter().rev() {
        let rest = body.blocks[bi].stmts.split_off(si);
        let after = std::mem::replace(&mut body.blocks[bi].terminator, Terminator::Return);
        let next = push_block(body, bi, rest, after);
        let destination = Local(u32::try_from(body.locals.len()).expect("local overflow"));
        body.locals.push(LocalDecl {
            ty: unit,
            debug_name: None,
            mutable: false,
            region: false,
        });
        body.blocks[bi].terminator = Terminator::Call {
            callee: Operand::Const(ConstValue::Str(RAISE.to_string())),
            args: Vec::new(),
            destination: Place::local(destination),
            target: Some(next),
        };
    }
}

fn push_block(
    body: &mut Body,
    from: usize,
    stmts: Vec<Statement>,
    terminator: Terminator,
) -> BlockId {
    let id = BlockId(u32::try_from(body.blocks.len()).expect("block overflow"));
    let source = &body.blocks[from];
    let block = BasicBlock {
        id,
        stmts,
        terminator,
        span: source.span,
        terminator_span: source.terminator_span,
        terminator_inlined: source.terminator_inlined.clone(),
    };
    body.blocks.push(block);
    id
}

/// The first statement at or after `from` that does more than count, copy, or
/// free: the counts that follow a call belong to its result, so they run first.
fn settled(stmts: &[Statement], from: usize) -> usize {
    let counts = |stmt: &Statement| match &stmt.kind {
        StatementKind::Assign { place, rvalue } => match rvalue {
            Rvalue::CallIntrinsic { name, .. } => {
                const SETTLING: [&str; 5] = ["retain", "release", "_free", "_mark_", "_set_"];
                SETTLING.iter().any(|part| name.contains(part))
                    && !name.starts_with("gos_rt_map_set")
            }
            Rvalue::Use(_) => place.projection.is_empty(),
            _ => false,
        },
        _ => true,
    };
    from + stmts[from..].iter().take_while(|stmt| counts(stmt)).count()
}

fn statement_records(stmt: &Statement, ordered: &[bool], records: &impl Fn(&str) -> bool) -> bool {
    let StatementKind::Assign { rvalue, .. } = &stmt.kind else {
        return false;
    };
    match rvalue {
        Rvalue::CallIntrinsic { name, .. } => records(name),
        Rvalue::BinaryOp {
            op: BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge,
            lhs,
            rhs,
        } => [lhs, rhs].into_iter().any(
            |operand| matches!(operand, Operand::Copy(place) if ordered[place.local.0 as usize]),
        ),
        _ => false,
    }
}

/// Whether the runtime helper `name` builds a list or a map while it calls the
/// program's closures.
fn builds_with_closure(name: &str) -> bool {
    const BUILDERS: [&str; 11] = [
        "map_",
        "filter_",
        "flat_map_",
        "take_while_",
        "skip_while_",
        "sorted_by_",
        "scan_",
        "partition_",
        "group_by_",
        "count_by_",
        "filter_map_",
    ];
    name.starts_with("gos_rt_lazy_iter_collect_")
        || name
            .strip_prefix("gos_rt_iter_")
            .is_some_and(|rest| BUILDERS.iter().any(|builder| rest.starts_with(builder)))
}

/// Whether the runtime helper `name` compares elements or keys.
fn compares_values(name: &str) -> bool {
    const TABLES: [&str; 4] = [
        "gos_rt_map_",
        "gos_rt_set_",
        "gos_rt_btree_set_",
        "gos_rt_bheap_",
    ];
    // Helpers of a table that never look a key up.
    const PLAIN: [&str; 16] = [
        "_len",
        "_is_empty",
        "_clear",
        "_free",
        "_retain",
        "_clone",
        "_release",
        "_new",
        "_new_i64",
        "_new_typed",
        "_with_capacity",
        "_with_capacity_typed",
        "_mark_shared",
        "_ordered",
        "_ordered_by",
        "_values",
    ];
    const COMPARING: [&str; 10] = [
        "_eq",
        "_cmp",
        "_dedup",
        "_contains",
        "_index_of",
        "_sort",
        "_binary_search",
        "_partition_point",
        "_max",
        "_min",
    ];
    if !name.starts_with("gos_rt_") {
        return false;
    }
    if TABLES.iter().any(|prefix| name.starts_with(prefix)) {
        return !PLAIN.iter().any(|suffix| name.ends_with(suffix)) && !name.contains("_format");
    }
    COMPARING.iter().any(|part| name.contains(part))
}

/// Finds the types whose comparison calls a function the program writes.
struct OwnOrder<'a> {
    tcx: &'a TyCtxt,
    seen: HashSet<Ty>,
}

impl OwnOrder<'_> {
    fn reaches(&mut self, ty: Ty) -> bool {
        if !self.seen.insert(ty) {
            return false;
        }
        let tcx = self.tcx;
        match tcx.kind_of(ty) {
            TyKind::Ref { inner, .. } => self.reaches(*inner),
            TyKind::Nominal { repr, .. } => self.reaches(*repr),
            TyKind::Vec(elem) | TyKind::Slice(elem) | TyKind::Iterator(elem) => self.reaches(*elem),
            TyKind::Array { elem, len } => *len != ArrayLen::Concrete(0) && self.reaches(*elem),
            TyKind::Tuple(elems) => elems.iter().any(|elem| self.reaches(*elem)),
            TyKind::HashMap { key, value, .. } => self.reaches(*key) || self.reaches(*value),
            TyKind::Adt { def, substs } => {
                tcx.has_written_order(*def)
                    || substs.types().iter().any(|arg| self.reaches(*arg))
                    || tcx
                        .struct_field_tys(*def)
                        .is_some_and(|fields| fields.iter().any(|field| self.reaches(*field)))
                    || tcx.enum_variant_tys(*def).is_some_and(|variants| {
                        variants.iter().flatten().any(|field| self.reaches(*field))
                    })
            }
            _ => false,
        }
    }
}
