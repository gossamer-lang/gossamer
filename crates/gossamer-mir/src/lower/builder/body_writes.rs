//! Where a function body writes each binding, and where it uses one whole, so
//! a copy of a value nothing writes again can share it instead of cloning.

use std::collections::{HashMap, HashSet};

use gossamer_hir::{
    HELD_NAME, HirBlock, HirExpr, HirExprKind, HirPatKind, HirStmtKind, HirUnaryOp,
};

/// The writes and whole uses of one function body, keyed by binding name.
///
/// Names are not resolved, so two bindings with one name share their writes
/// and uses: that only makes a binding look written or used more often than
/// it is.
#[derive(Debug, Default)]
pub(crate) struct BodyWrites {
    /// Source offsets of each name's writes.
    writes: HashMap<String, Vec<u32>>,
    /// Source offsets of each name's uses as a whole value: every mention but
    /// the base of a field or index read.
    whole: HashMap<String, Vec<u32>>,
    /// Names written or used in a closure or a `defer`, which can run at any
    /// later point.
    anytime: HashSet<String>,
    /// `(start, end)` of every loop.
    loops: Vec<(u32, u32)>,
}

impl BodyWrites {
    pub(crate) fn of(block: &HirBlock) -> Self {
        let mut writes = Self::default();
        writes.block(block, false);
        writes
    }

    /// Whether `name` may be written after offset `at`: by a write later in
    /// the body, by one in a loop around `at`, or by a closure or `defer`.
    pub(crate) fn written_after(&self, name: &str, at: u32) -> bool {
        self.anytime.contains(name) || self.reached(self.writes.get(name), at, None)
    }

    /// Whether `name` may be used as a whole value after offset `at`, other
    /// than by the mention starting at `except`.
    pub(crate) fn used_whole_after(&self, name: &str, at: u32, except: u32) -> bool {
        self.anytime.contains(name) || self.reached(self.whole.get(name), at, Some(except))
    }

    /// Whether one of `offsets` runs after `at`: later in the body, or in a
    /// loop around `at`.
    fn reached(&self, offsets: Option<&Vec<u32>>, at: u32, except: Option<u32>) -> bool {
        offsets.is_some_and(|offsets| {
            offsets.iter().filter(|&&o| Some(o) != except).any(|&o| {
                o > at
                    || self
                        .loops
                        .iter()
                        .any(|&(start, end)| start <= at && at < end && start <= o && o < end)
            })
        })
    }

    fn block(&mut self, block: &HirBlock, deferred: bool) {
        let mut deferred = deferred;
        for stmt in &block.stmts {
            match &stmt.kind {
                HirStmtKind::Defer(expr) => self.expr(expr, true),
                HirStmtKind::Let {
                    pattern,
                    init: Some(init),
                    ..
                } => {
                    self.expr(init, deferred);
                    // A value bound ahead of the place it is stored in is
                    // written after that place in the source.
                    deferred |= block
                        .tail
                        .as_ref()
                        .is_some_and(|tail| tail.span.start < init.span.start)
                        && matches!(&pattern.kind, HirPatKind::Binding { name, .. }
                            if name.name.starts_with(HELD_NAME));
                }
                HirStmtKind::Expr { expr, .. } => self.expr(expr, deferred),
                _ => {}
            }
        }
        if let Some(tail) = &block.tail {
            self.expr(tail, deferred);
        }
    }

    fn record_write(&mut self, place: &HirExpr, deferred: bool) {
        let Some(name) = root_name(place) else {
            return;
        };
        if deferred {
            self.anytime.insert(name);
        } else {
            self.writes.entry(name).or_default().push(place.span.start);
        }
    }

    fn expr(&mut self, expr: &HirExpr, deferred: bool) {
        match &expr.kind {
            HirExprKind::Path { .. } => {
                if let Some(name) = root_name(expr) {
                    if deferred {
                        self.anytime.insert(name);
                    } else {
                        self.whole.entry(name).or_default().push(expr.span.start);
                    }
                }
                return;
            }
            // The base of a field or index read is read in place, not used
            // whole; only the index is an expression of its own.
            HirExprKind::Field { receiver, .. } | HirExprKind::TupleIndex { receiver, .. }
                if root_name(receiver).is_some() =>
            {
                if !matches!(receiver.kind, HirExprKind::Path { .. }) {
                    self.expr(receiver, deferred);
                }
                return;
            }
            HirExprKind::Index { base, index } if root_name(base).is_some() => {
                if !matches!(base.kind, HirExprKind::Path { .. }) {
                    self.expr(base, deferred);
                }
                self.expr(index, deferred);
                return;
            }
            HirExprKind::Assign { place, .. } => self.record_write(place, deferred),
            HirExprKind::Unary {
                op: HirUnaryOp::RefMut,
                operand,
            } => self.record_write(operand, deferred),
            HirExprKind::MethodCall { receiver, .. } => self.record_write(receiver, deferred),
            HirExprKind::Loop { .. } | HirExprKind::While { .. } => {
                self.loops.push((expr.span.start, expr.span.end));
            }
            HirExprKind::Closure { body, .. } => {
                self.expr(body, true);
                return;
            }
            // A lifted closure's body lies in another function, so each name
            // it captures may be written whenever the closure runs.
            HirExprKind::LiftedClosure { captures, .. } => {
                for capture in captures {
                    self.record_write(capture, true);
                    self.expr(capture, true);
                }
                return;
            }
            HirExprKind::Block(block) => {
                self.block(block, deferred);
                return;
            }
            // `P { b: g(), a: m }` runs in declared order, so `m` is read
            // before `g()`, though it is written after it.
            HirExprKind::Call { args, .. } if !deferred && runs_out_of_order(args) => {
                for arg in args {
                    self.expr(arg, true);
                }
                return;
            }
            _ => {}
        }
        gossamer_hir::for_each_child_expr(expr, &mut |child| self.expr(child, deferred));
    }
}

/// Whether some of `args` run in another order than the source writes them.
/// A literal has the span of the whole expression, and running it does nothing.
fn runs_out_of_order(args: &[HirExpr]) -> bool {
    !args
        .iter()
        .filter(|arg| !matches!(arg.kind, HirExprKind::Literal(_)))
        .map(|arg| arg.span.start)
        .is_sorted()
}

/// The binding a place is rooted at: `x`, `x.field`, `x[i]`, `*x`.
fn root_name(place: &HirExpr) -> Option<String> {
    match &place.kind {
        HirExprKind::Path {
            segments,
            def: None,
        } => match segments.as_slice() {
            [segment] => Some(segment.name.clone()),
            _ => None,
        },
        HirExprKind::Field { receiver, .. }
        | HirExprKind::TupleIndex { receiver, .. }
        | HirExprKind::Index { base: receiver, .. }
        | HirExprKind::Unary {
            op: HirUnaryOp::Deref,
            operand: receiver,
        } => root_name(receiver),
        _ => None,
    }
}
