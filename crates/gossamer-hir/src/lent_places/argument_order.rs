//! The parts of an iterator chain run in the order they are written.
//!
//! A chain's methods take their sequence last underneath, so `a().iter()
//! .take(b())` would run `b` ahead of `a`, and a chain made into one loop
//! reads its counts and its sequence where the loop needs them. Neither can be
//! told apart from the written order unless two parts do something, or one
//! writes what another reads. Those chains have each such part bound ahead of
//! the chain, in order; the rest are left as they are.

use std::collections::HashSet;

use gossamer_types::{Ty, TyKind};

use super::Pass;
use crate::fuse::FOR_ITER;
use crate::tree::{
    HirArrayExpr, HirBinaryOp, HirBlock, HirExpr, HirExprKind, HirLiteral, HirPatKind, HirStmt,
    HirStmtKind, HirUnaryOp, for_each_child_expr, for_each_child_expr_mut,
};

/// What running a part does, from nothing to anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Effect {
    /// Reads bindings.
    Reads,
    /// Reads bindings, and can stop the program: arithmetic, an index.
    Checks,
    /// Runs code of its own.
    Acts,
}

/// One part of a chain: what it does, reads, and writes.
struct Part {
    effect: Effect,
    reads: HashSet<String>,
    writes: HashSet<String>,
}

impl Pass<'_> {
    /// Orders every chain in `block`.
    pub(super) fn order_chains(&mut self, block: &mut HirBlock) {
        for stmt in &mut block.stmts {
            match &mut stmt.kind {
                HirStmtKind::Let { init: Some(e), .. }
                | HirStmtKind::Expr { expr: e, .. }
                | HirStmtKind::Defer(e) => self.order_in(e),
                HirStmtKind::Let { init: None, .. } | HirStmtKind::Item(_) => {}
            }
        }
        if let Some(tail) = &mut block.tail {
            self.order_in(tail);
        }
    }

    fn order_in(&mut self, expr: &mut HirExpr) {
        // A `for` loop keeps its iterable as the chain it was written as, so
        // the parts bound ahead of it go ahead of the loop.
        let stmts = if self.is_chain(expr) {
            self.order_chain(expr)
        } else if let Some(iterable) = loop_iterable(expr)
            && self.is_chain(iterable)
        {
            self.order_chain(iterable)
        } else {
            Vec::new()
        };
        if !stmts.is_empty() {
            self.enclose(stmts, expr);
        }
        for_each_child_expr_mut(expr, &mut |child| self.order_in(child));
    }

    /// Binds the parts of `chain` whose order can be told, answering the
    /// bindings in the order they are written.
    fn order_chain(&mut self, chain: &mut HirExpr) -> Vec<HirStmt> {
        let mut parts = Vec::new();
        self.for_each_part(chain, &mut |pass, part| parts.push(pass.part(part)));
        let acting = parts.iter().filter(|p| p.effect == Effect::Acts).count();
        let checked = parts.iter().filter(|p| p.effect == Effect::Checks).count();
        let overwritten: Vec<bool> = parts
            .iter()
            .enumerate()
            .map(|(at, part)| {
                parts
                    .iter()
                    .enumerate()
                    .any(|(other, by)| other != at && !by.writes.is_disjoint(&part.reads))
            })
            .collect();
        let ordered = acting > 1 || (acting == 1 && checked > 0) || overwritten.contains(&true);
        if !ordered {
            return Vec::new();
        }
        let mut stmts = Vec::new();
        let mut at = 0;
        self.for_each_part(chain, &mut |pass, part| {
            if overwritten[at] || parts[at].effect != Effect::Reads {
                stmts.push(pass.hold(part));
            }
            at += 1;
        });
        stmts
    }

    /// Calls `on` with the sequence `chain` starts from and each argument of
    /// its methods, as written. A range is its two ends.
    fn for_each_part(&mut self, chain: &mut HirExpr, on: &mut impl FnMut(&mut Self, &mut HirExpr)) {
        let HirExprKind::MethodCall { receiver, args, .. } = &mut chain.kind else {
            return;
        };
        if self.is_link(receiver) {
            self.for_each_part(receiver, on);
        } else if let HirExprKind::Range { start, end, .. } = &mut receiver.kind {
            for end in [start, end].into_iter().flatten() {
                on(self, end);
            }
        } else {
            on(self, receiver);
        }
        for arg in args {
            on(self, arg);
        }
    }

    /// A method whose arguments the tiers read ahead of its sequence.
    fn is_chain(&self, expr: &HirExpr) -> bool {
        let HirExprKind::MethodCall {
            receiver,
            name,
            args,
            ..
        } = &expr.kind
        else {
            return false;
        };
        !args.is_empty()
            && is_adapter(&name.name)
            && (matches!(receiver.kind, HirExprKind::Range { .. })
                || matches!(
                    self.kind(receiver.ty),
                    TyKind::Iterator(_) | TyKind::Vec(_) | TyKind::Slice(_) | TyKind::Array { .. }
                ))
    }

    /// A method that builds an iterator and runs nothing: the chain goes on
    /// below it.
    fn is_link(&self, expr: &HirExpr) -> bool {
        let HirExprKind::MethodCall {
            receiver,
            name,
            args,
            ..
        } = &expr.kind
        else {
            return false;
        };
        let from = self.kind(receiver.ty);
        if name.name == "iter" && args.is_empty() {
            return matches!(
                from,
                TyKind::Vec(_)
                    | TyKind::Slice(_)
                    | TyKind::Array { .. }
                    | TyKind::HashMap { .. }
                    | TyKind::Iterator(_)
            );
        }
        matches!(self.kind(expr.ty), TyKind::Iterator(_))
            && is_adapter(&name.name)
            && (matches!(from, TyKind::Iterator(_))
                || matches!(receiver.kind, HirExprKind::Range { .. }))
    }

    fn kind(&self, mut ty: Ty) -> &TyKind {
        while let TyKind::Ref { inner, .. } = self.tcx.kind_of(ty) {
            ty = *inner;
        }
        self.tcx.kind_of(ty)
    }

    fn part(&self, expr: &HirExpr) -> Part {
        let mut part = Part {
            effect: Effect::Reads,
            reads: HashSet::new(),
            writes: HashSet::new(),
        };
        part.effect = self.effect(expr, &mut part.reads);
        if part.effect == Effect::Acts {
            self.may_write(expr, &mut part.writes);
            if self.may_run_closure(expr) {
                part.writes
                    .extend(self.written.iter().map(|path| path.root.clone()));
            }
        }
        part
    }

    /// Adds to `out` each binding `expr` writes by name.
    fn may_write(&self, expr: &HirExpr, out: &mut HashSet<String>) {
        let place = match &expr.kind {
            HirExprKind::Assign { place, .. } => Some(place),
            HirExprKind::Unary {
                op: HirUnaryOp::RefMut,
                operand,
            } => Some(operand),
            HirExprKind::MethodCall { receiver, name, .. } if self.writes_receiver(&name.name) => {
                Some(receiver)
            }
            _ => None,
        };
        if let Some(path) = place.and_then(|place| super::PlacePath::of(place)) {
            out.insert(path.root);
        }
        for_each_child_expr(expr, &mut |child| self.may_write(child, out));
    }

    /// What running `expr` does, adding the bindings it reads to `reads`.
    fn effect(&self, expr: &HirExpr, reads: &mut HashSet<String>) -> Effect {
        let own = match &expr.kind {
            // A closure is a value here: its body runs with the chain.
            HirExprKind::Literal(_) | HirExprKind::Closure { .. } => return Effect::Reads,
            HirExprKind::Path { segments, def } => {
                if def.is_some_and(|def| self.statics.contains(&def)) {
                    return Effect::Acts;
                }
                if let (None, [only]) = (def, segments.as_slice()) {
                    reads.insert(only.name.clone());
                }
                return Effect::Reads;
            }
            HirExprKind::Field { .. }
            | HirExprKind::TupleIndex { .. }
            | HirExprKind::Range { .. }
            | HirExprKind::Tuple(_)
            | HirExprKind::Array(HirArrayExpr::List(_)) => Effect::Reads,
            HirExprKind::Index { base, .. } if is_cell(base) => Effect::Reads,
            HirExprKind::Index { .. } | HirExprKind::Cast { .. } => Effect::Checks,
            HirExprKind::Unary { op, operand } => match op {
                HirUnaryOp::RefMut => Effect::Acts,
                HirUnaryOp::Deref | HirUnaryOp::RefShared => Effect::Reads,
                HirUnaryOp::Neg if is_int_literal(operand) => Effect::Reads,
                HirUnaryOp::Neg | HirUnaryOp::Not if self.is_scalar(operand.ty) => Effect::Checks,
                HirUnaryOp::Neg | HirUnaryOp::Not => Effect::Acts,
            },
            HirExprKind::Binary { op, lhs, .. } => match op {
                HirBinaryOp::And | HirBinaryOp::Or => Effect::Reads,
                _ if self.is_scalar(lhs.ty) => Effect::Checks,
                _ => Effect::Acts,
            },
            HirExprKind::MethodCall {
                receiver,
                name,
                bound_trait: None,
                ..
            } => match (name.name.as_str(), self.kind(receiver.ty)) {
                (
                    "len" | "iter",
                    TyKind::Vec(_) | TyKind::Slice(_) | TyKind::Array { .. } | TyKind::String,
                )
                | ("byte_len", TyKind::String) => Effect::Reads,
                ("min" | "max" | "abs" | "pow", _) if self.is_scalar(receiver.ty) => Effect::Checks,
                _ => Effect::Acts,
            },
            _ => Effect::Acts,
        };
        let mut all = own;
        for_each_child_expr(expr, &mut |child| all = all.max(self.effect(child, reads)));
        all
    }

    fn is_scalar(&self, ty: Ty) -> bool {
        matches!(
            self.kind(ty),
            TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char
        )
    }
}

/// The iterable of the block a `for` loop lowers to.
fn loop_iterable(expr: &mut HirExpr) -> Option<&mut HirExpr> {
    let HirExprKind::Block(block) = &mut expr.kind else {
        return None;
    };
    let [first] = block.stmts.as_mut_slice() else {
        return None;
    };
    match &mut first.kind {
        HirStmtKind::Let {
            pattern,
            init: Some(iterable),
            ..
        } if matches!(&pattern.kind, HirPatKind::Binding { name, .. } if name.name == FOR_ITER) => {
            Some(iterable)
        }
        _ => None,
    }
}

/// The iterator methods that take an argument.
fn is_adapter(name: &str) -> bool {
    matches!(
        name,
        "all"
            | "any"
            | "chain"
            | "chunk_by"
            | "chunks"
            | "count"
            | "count_by"
            | "enumerate"
            | "filter"
            | "filter_map"
            | "find"
            | "find_map"
            | "flat_map"
            | "fold"
            | "for_each"
            | "map"
            | "max_by"
            | "max_by_key"
            | "min_by"
            | "min_by_key"
            | "partition"
            | "position"
            | "product_by"
            | "reduce"
            | "rev"
            | "scan"
            | "skip"
            | "skip_while"
            | "step_by"
            | "sum_by"
            | "take"
            | "take_while"
            | "windows"
            | "zip"
    )
}

/// The one-element cell a captured binding lives in, whose index always holds.
fn is_cell(base: &HirExpr) -> bool {
    matches!(&base.kind, HirExprKind::Path { segments, def: None }
        if segments.len() == 1 && segments[0].name.starts_with("__cell_"))
}

fn is_int_literal(expr: &HirExpr) -> bool {
    matches!(expr.kind, HirExprKind::Literal(HirLiteral::Int(_)))
}
