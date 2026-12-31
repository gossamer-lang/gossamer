//! The parts of an iterator chain run in the order they are written.
//!
//! A chain's methods take their sequence last underneath, so `a().iter()
//! .take(b())` would run `b` ahead of `a`, and a chain made into one loop
//! reads its counts and its sequence where the loop needs them. Neither can be
//! told apart from the written order unless two parts do something, or one
//! writes what another reads. Those chains have each such part bound ahead of
//! the chain, in order; the rest are left as they are.
//!
//! The operands of a call, a literal, or an operator are read left to right as
//! well. In `f(m, m.remove(k))` the first argument is `m` before the removal, so
//! a place that a later operand can write is copied where it is read.

use std::collections::HashSet;

use gossamer_types::{Ty, TyKind};

use super::{Pass, PlacePath};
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

    /// Reads each operand in `block` before a later operand can change it.
    pub(super) fn order_operands(&mut self, block: &mut HirBlock) {
        for stmt in &mut block.stmts {
            match &mut stmt.kind {
                HirStmtKind::Let { init: Some(e), .. }
                | HirStmtKind::Expr { expr: e, .. }
                | HirStmtKind::Defer(e) => self.order_operands_in(e),
                HirStmtKind::Let { init: None, .. } | HirStmtKind::Item(_) => {}
            }
        }
        if let Some(tail) = &mut block.tail {
            self.order_operands_in(tail);
        }
    }

    fn order_operands_in(&mut self, expr: &mut HirExpr) {
        let stmts = self.order_update(expr);
        if !stmts.is_empty() {
            self.enclose(stmts, expr);
        }
        for_each_child_expr_mut(expr, &mut |child| self.order_operands_in(child));
        match &mut expr.kind {
            HirExprKind::Call { callee, args } => {
                if prints_its_arguments(callee) {
                    self.read_through_references(args);
                }
                self.read_in_order(args.iter_mut().collect());
            }
            HirExprKind::Tuple(elems) | HirExprKind::Array(HirArrayExpr::List(elems)) => {
                self.read_in_order(elems.iter_mut().collect());
            }
            HirExprKind::MethodCall {
                receiver,
                name,
                args,
                ..
            } => {
                let mut operands: Vec<&mut HirExpr> = Vec::with_capacity(args.len() + 1);
                if !self.writes_receiver(&name.name) && !takes_window(&name.name, args) {
                    operands.push(super::walked_place(receiver));
                }
                operands.extend(args.iter_mut());
                self.read_in_order(operands);
            }
            HirExprKind::Binary { op, lhs, rhs }
                if !matches!(op, HirBinaryOp::And | HirBinaryOp::Or) =>
            {
                self.read_in_order(vec![lhs.as_mut(), rhs.as_mut()]);
            }
            HirExprKind::Range {
                start: Some(start),
                end: Some(end),
                ..
            } => self.read_in_order(vec![start.as_mut(), end.as_mut()]),
            _ => {}
        }
    }

    /// `place = value` runs `value`, then each index in `place`.
    fn order_store(&mut self, place: &mut HirExpr, value: &mut HirExpr) -> Vec<HirStmt> {
        let mut paths = Vec::new();
        let mut indexes = Vec::new();
        indexes_of(place, &mut indexes);
        for index in &indexes {
            paths_in(index, &mut paths);
        }
        let acts =
            |pass: &Self, expr: &HirExpr| pass.effect(expr, &mut HashSet::new()) == Effect::Acts;
        let mut written = Vec::new();
        self.places_written(value, &mut written);
        let rewritten = paths
            .iter()
            .any(|path| written.iter().any(|by| by.overlaps(path)));
        let rewritten = rewritten || self.indexes_write(&indexes, value);
        let is_reference = matches!(self.tcx.kind_of(value.ty), TyKind::Ref { .. });
        let both_act = acts(self, value) && indexes.iter().any(|index| acts(self, index));
        if is_reference || !(rewritten || both_act) {
            return Vec::new();
        }
        vec![self.hold(value)]
    }

    /// Whether running one of `indexes` can write a place `value` reads.
    fn indexes_write(&self, indexes: &[&mut HirExpr], value: &HirExpr) -> bool {
        let mut read = Vec::new();
        paths_in(value, &mut read);
        let mut written = Vec::new();
        for index in indexes {
            self.places_written(index, &mut written);
        }
        read.iter()
            .any(|path| written.iter().any(|by| by.overlaps(path)))
    }

    /// `place op= value` runs `value`, then each index in `place`, then reads,
    /// combines, and writes. The place appears in `expr` twice, as what is read
    /// and as what is written, so an index that does something is bound once.
    fn order_update(&mut self, expr: &mut HirExpr) -> Vec<HirStmt> {
        let HirExprKind::Assign { place, value } = &mut expr.kind else {
            return Vec::new();
        };
        let update = update_operands(value).is_some_and(|(read, _)| read.id == place.id);
        if !update {
            return self.order_store(place, value);
        }
        let Some((read, operand)) = update_operands(value) else {
            return Vec::new();
        };
        let mut paths = Vec::new();
        if !places_read(place, &mut paths) {
            return Vec::new();
        }
        let mut written = Vec::new();
        self.places_written(operand, &mut written);
        let mut indexes = Vec::new();
        indexes_of(place, &mut indexes);
        let acts = indexes
            .iter()
            .any(|index| self.effect(index, &mut HashSet::new()) == Effect::Acts);
        let rewritten = paths
            .iter()
            .any(|path| written.iter().any(|by| by.overlaps(path)))
            || self.indexes_write(&indexes, operand);
        let mut stmts = Vec::new();
        let is_reference = matches!(self.tcx.kind_of(operand.ty), TyKind::Ref { .. });
        let does_something = self.effect(operand, &mut HashSet::new()) == Effect::Acts;
        if !is_reference && (rewritten || (acts && does_something)) {
            stmts.push(self.hold(operand));
        }
        if acts {
            let mut read_indexes = Vec::new();
            indexes_of(read, &mut read_indexes);
            for (index, again) in indexes.into_iter().zip(read_indexes) {
                if matches!(index.kind, HirExprKind::Literal(_)) {
                    continue;
                }
                stmts.push(self.hold(index));
                again.clone_from(index);
            }
        }
        stmts
    }

    /// Reads the value each `&mut` argument refers to where a later argument can
    /// write it: printing shows the value, not the reference.
    fn read_through_references(&mut self, args: &mut [HirExpr]) {
        for at in 0..args.len() {
            let (before, after) = args.split_at_mut(at + 1);
            let arg = &mut before[at];
            let TyKind::Ref { inner, .. } = *self.tcx.kind_of(arg.ty) else {
                continue;
            };
            let Some(path) = PlacePath::of(arg) else {
                continue;
            };
            let mut later = Vec::new();
            for next in &*after {
                self.places_written(next, &mut later);
            }
            if later.iter().any(|written| written.overlaps(&path)) {
                let unset = self.expr(inner, arg, HirExprKind::Placeholder);
                let reference = std::mem::replace(arg, unset);
                arg.kind = HirExprKind::Unary {
                    op: HirUnaryOp::Deref,
                    operand: Box::new(reference),
                };
            }
        }
    }

    /// Copies each of `operands` that is a place a later one can write.
    fn read_in_order(&mut self, operands: Vec<&mut HirExpr>) {
        let mut later: Vec<PlacePath> = Vec::new();
        for operand in operands.into_iter().rev() {
            let mut reads = Vec::new();
            if self.is_copied_when_held(operand) && places_read(operand, &mut reads) {
                let rewritten = reads
                    .iter()
                    .any(|read| later.iter().any(|written| written.overlaps(read)));
                if rewritten {
                    let source = self.hold(operand);
                    self.enclose(vec![source], operand);
                }
                continue;
            }
            // Building a closure runs none of its body.
            if !matches!(operand.kind, HirExprKind::Closure { .. }) {
                self.places_written(operand, &mut later);
            }
        }
    }

    /// Whether binding `operand` to a name copies its value. A `&mut` stays a
    /// reference.
    fn is_copied_when_held(&self, operand: &HirExpr) -> bool {
        !matches!(
            self.tcx.kind_of(operand.ty),
            TyKind::Ref { .. } | TyKind::FnDef { .. } | TyKind::Closure { .. }
        )
    }

    /// Adds to `out` each place running `expr` can write.
    fn places_written(&self, expr: &HirExpr, out: &mut Vec<PlacePath>) {
        self.collect_writes(expr, out);
        if self.may_run_closure(expr) {
            out.extend(self.written.iter().cloned());
        }
    }

    fn collect_writes(&self, expr: &HirExpr, out: &mut Vec<PlacePath>) {
        out.extend(self.written_place(expr).and_then(PlacePath::of));
        for_each_child_expr(expr, &mut |child| self.collect_writes(child, out));
    }

    /// The place `expr` writes, not counting the expressions inside it.
    pub(super) fn written_place<'e>(&self, expr: &'e HirExpr) -> Option<&'e HirExpr> {
        match &expr.kind {
            HirExprKind::Assign { place, .. } => Some(place),
            HirExprKind::Unary {
                op: HirUnaryOp::RefMut,
                operand,
            } => Some(operand),
            HirExprKind::MethodCall {
                receiver,
                name,
                args,
                ..
            } if self.writes_receiver(&name.name) || takes_window(&name.name, args) => {
                Some(receiver)
            }
            _ => None,
        }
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
        if let Some(path) = self.written_place(expr).and_then(PlacePath::of) {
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

/// Whether a call of `method` moves the entries out of an ordered container:
/// `__window(lo, hi, take)`, which `pop_first` and `pop_last` lower to.
fn takes_window(method: &str, args: &[HirExpr]) -> bool {
    method == "__window"
        && !args.last().is_some_and(
            |take| matches!(&take.kind, HirExprKind::Literal(HirLiteral::Int(text)) if text == "0"),
        )
}

/// The two operands of the value an update such as `x += y` stores: the place
/// it reads, and `y`.
fn update_operands(value: &mut HirExpr) -> Option<(&mut HirExpr, &mut HirExpr)> {
    match &mut value.kind {
        HirExprKind::Binary { lhs, rhs, .. } => Some((lhs, rhs)),
        HirExprKind::MethodCall { receiver, args, .. } => match args.as_mut_slice() {
            [operand] => Some((receiver, operand)),
            _ => None,
        },
        HirExprKind::Call { args, .. } => match args.as_mut_slice() {
            [read, operand] => Some((read, operand)),
            _ => None,
        },
        _ => None,
    }
}

/// Adds to `out` the index expressions in `place`, the innermost place first.
fn indexes_of<'e>(place: &'e mut HirExpr, out: &mut Vec<&'e mut HirExpr>) {
    match &mut place.kind {
        HirExprKind::Field { receiver, .. } | HirExprKind::TupleIndex { receiver, .. } => {
            indexes_of(receiver, out);
        }
        HirExprKind::Unary { operand, .. } => indexes_of(operand, out),
        HirExprKind::Index { base, index } => {
            indexes_of(base, out);
            out.push(index);
        }
        _ => {}
    }
}

/// Whether `callee` is a builtin that turns its arguments into text.
fn prints_its_arguments(callee: &HirExpr) -> bool {
    matches!(&callee.kind, HirExprKind::Path { segments, def: None }
    if matches!(segments.as_slice(), [name] if matches!(
        name.name.as_str(),
        "__concat" | "__debug" | "__fmt_prec" | "println" | "print" | "eprintln" | "eprint"
            | "format" | "panic"
    )))
}

/// Adds to `out` the places `expr` reads when it is a place, and whether it is
/// one. `xs[i]` reads both `xs` and `i`.
fn places_read(expr: &HirExpr, out: &mut Vec<PlacePath>) -> bool {
    let Some(path) = PlacePath::of(expr) else {
        return false;
    };
    out.push(path);
    let mut at = expr;
    loop {
        at = match &at.kind {
            HirExprKind::Field { receiver, .. } | HirExprKind::TupleIndex { receiver, .. } => {
                receiver
            }
            HirExprKind::Unary { operand, .. } => operand,
            HirExprKind::Index { base, index } => {
                paths_in(index, out);
                base
            }
            _ => return true,
        };
    }
}

/// Adds to `out` every place named in `expr`.
fn paths_in(expr: &HirExpr, out: &mut Vec<PlacePath>) {
    out.extend(PlacePath::of(expr));
    for_each_child_expr(expr, &mut |child| paths_in(child, out));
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
