//! Places lent while a closure that writes them can run.
//!
//! An argument, a receiver, or a `match` scrutinee is a value of its own, and
//! the tiers save the copy where nothing writes the place it is read from. A
//! closure writes the bindings it captures from wherever it is called, which
//! the code around that call does not show. So a place some closure writes,
//! lent to code that may run one, is read into a value of its own first.
//!
//! The test is on what the function shows: which places its closures write,
//! and whether the code running while the place is lent mentions a value that
//! can hold a closure. A function whose closures write nothing it lends is
//! left as it is.

mod argument_order;

use std::collections::HashSet;

use gossamer_ast::Ident;
use gossamer_resolve::DefId;
use gossamer_types::{Ty, TyCtxt, TyKind};

use crate::capture_cells::{is_spawn_of_closure, mut_self_method_names, scan_free};
use crate::exclusive_access::may_hold_closure;
use crate::ids::HirIdGenerator;
use crate::tree::{
    HirBlock, HirExpr, HirExprKind, HirFn, HirItemKind, HirPat, HirPatKind, HirProgram, HirStmt,
    HirStmtKind, HirUnaryOp, for_each_child_expr, for_each_child_expr_in_block,
    for_each_child_expr_mut,
};

/// Reads each place a closure writes into a value of its own where `program`
/// lends it to code that may run one.
pub(crate) fn settle_lent_places(program: &mut HirProgram, tcx: &TyCtxt, ids: &mut HirIdGenerator) {
    let mut pass = Pass {
        tcx,
        ids,
        mut_self: mut_self_method_names(program),
        statics: static_defs(program),
        written: Vec::new(),
        next: 0,
    };
    for item in &mut program.items {
        match &mut item.kind {
            HirItemKind::Fn(decl) => pass.visit_fn(decl),
            HirItemKind::Impl(imp) => imp.methods.iter_mut().for_each(|m| pass.visit_fn(m)),
            HirItemKind::Trait(tr) => tr.methods.iter_mut().for_each(|m| pass.visit_fn(m)),
            HirItemKind::Const(_) | HirItemKind::Static(_) | HirItemKind::Adt(_) => {}
        }
    }
}

/// The definitions `program` declares as statics.
fn static_defs(program: &HirProgram) -> HashSet<DefId> {
    program
        .items
        .iter()
        .filter(|item| matches!(item.kind, HirItemKind::Static(_)))
        .filter_map(|item| item.def)
        .collect()
}

/// A place as the binding it is rooted at and the fields below it, up to the
/// first index.
#[derive(Debug, PartialEq, Eq)]
struct PlacePath {
    root: String,
    fields: Vec<String>,
}

impl PlacePath {
    fn of(place: &HirExpr) -> Option<Self> {
        match &place.kind {
            HirExprKind::Path {
                segments,
                def: None,
            } => match segments.as_slice() {
                [only] => Some(Self {
                    root: only.name.clone(),
                    fields: Vec::new(),
                }),
                _ => None,
            },
            HirExprKind::Field { receiver, name } => {
                Some(Self::of(receiver)?.below(receiver, name.name.clone()))
            }
            HirExprKind::TupleIndex { receiver, index } => {
                Some(Self::of(receiver)?.below(receiver, index.to_string()))
            }
            HirExprKind::Index { base, .. } => Self::of(base),
            HirExprKind::Unary {
                op: HirUnaryOp::Deref,
                operand,
            } => Self::of(operand),
            _ => None,
        }
    }

    /// This path with `field` of `receiver` added, unless `receiver` lies
    /// below an index: one element's field is not told from another's.
    fn below(mut self, receiver: &HirExpr, field: String) -> Self {
        if !passes_an_index(receiver) {
            self.fields.push(field);
        }
        self
    }

    /// Whether writing one of the two places can change the other.
    fn overlaps(&self, other: &Self) -> bool {
        self.root == other.root && self.fields.iter().zip(&other.fields).all(|(a, b)| a == b)
    }
}

fn passes_an_index(place: &HirExpr) -> bool {
    match &place.kind {
        HirExprKind::Index { .. } => true,
        HirExprKind::Field { receiver, .. } | HirExprKind::TupleIndex { receiver, .. } => {
            passes_an_index(receiver)
        }
        HirExprKind::Unary { operand, .. } => passes_an_index(operand),
        _ => false,
    }
}

struct Pass<'a> {
    tcx: &'a TyCtxt,
    ids: &'a mut HirIdGenerator,
    /// Methods some `impl` declares with a `&mut self` receiver.
    mut_self: HashSet<String>,
    /// The program's statics, which any call may write.
    statics: HashSet<DefId>,
    /// Places the closures of the function being visited write.
    written: Vec<PlacePath>,
    next: u32,
}

impl Pass<'_> {
    fn visit_fn(&mut self, decl: &mut HirFn) {
        let Some(body) = &mut decl.body else {
            return;
        };
        let mut written = Vec::new();
        for_each_child_expr_in_block(&body.block, &mut |e| self.closure_writes(e, &mut written));
        self.written = written;
        self.order_chains(&mut body.block);
        if self.written.is_empty() {
            return;
        }
        for stmt in &mut body.block.stmts {
            match &mut stmt.kind {
                HirStmtKind::Let { init: Some(e), .. }
                | HirStmtKind::Expr { expr: e, .. }
                | HirStmtKind::Defer(e) => self.visit_expr(e),
                HirStmtKind::Let { init: None, .. } | HirStmtKind::Item(_) => {}
            }
        }
        if let Some(tail) = &mut body.block.tail {
            self.visit_expr(tail);
        }
    }

    /// Adds to `out` the captured places each closure in `expr` writes. A
    /// spawned closure writes none.
    fn closure_writes(&self, expr: &HirExpr, out: &mut Vec<PlacePath>) {
        if is_spawn_of_closure(expr) {
            return;
        }
        if let HirExprKind::Closure { body, .. } = &expr.kind {
            let mut free = HashSet::new();
            scan_free(expr, &HashSet::new(), &mut |found, _| {
                if let HirExprKind::Path { segments, .. } = &found.kind {
                    free.insert(segments[0].name.clone());
                }
            });
            self.writes(body, &free, out);
            return;
        }
        for_each_child_expr(expr, &mut |child| self.closure_writes(child, out));
    }

    /// Adds to `out` every place rooted at one of `free` that `expr` writes.
    fn writes(&self, expr: &HirExpr, free: &HashSet<String>, out: &mut Vec<PlacePath>) {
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
        if let Some(path) = place.and_then(|place| PlacePath::of(place))
            && free.contains(&path.root)
            && !out.contains(&path)
        {
            out.push(path);
        }
        for_each_child_expr(expr, &mut |child| self.writes(child, free, out));
    }

    fn writes_receiver(&self, method: &str) -> bool {
        gossamer_types::is_mutating_method_name(method) || self.mut_self.contains(method)
    }

    fn visit_expr(&mut self, expr: &mut HirExpr) {
        for_each_child_expr_mut(expr, &mut |child| self.visit_expr(child));
        match &mut expr.kind {
            HirExprKind::Call { callee, args }
                if self.may_run_closure(callee) || args.iter().any(|a| self.may_run_closure(a)) =>
            {
                for arg in args {
                    self.settle(arg);
                }
            }
            HirExprKind::MethodCall {
                receiver,
                name,
                args,
                ..
            } => {
                let runs = args.iter().any(|a| self.may_run_closure(a))
                    || may_hold_closure(self.tcx, receiver.ty, &mut Vec::new());
                if runs {
                    if !self.writes_receiver(&name.name) {
                        self.settle(walked_place(receiver));
                    }
                    for arg in args {
                        self.settle(arg);
                    }
                }
            }
            HirExprKind::Match { scrutinee, arms } => {
                let runs = arms.iter().any(|arm| {
                    self.may_run_closure(&arm.body)
                        || arm.guard.as_ref().is_some_and(|g| self.may_run_closure(g))
                });
                if runs {
                    self.settle(scrutinee);
                }
            }
            HirExprKind::Binary { lhs, rhs, .. } if self.may_run_closure(rhs) => {
                self.settle(lhs);
            }
            _ => {}
        }
    }

    /// Whether running `expr` can run a closure: it mentions a value that is
    /// one or can hold one. A function named by its declaration is none.
    fn may_run_closure(&self, expr: &HirExpr) -> bool {
        if matches!(expr.kind, HirExprKind::Path { def: Some(_), .. }) {
            return false;
        }
        if may_hold_closure(self.tcx, expr.ty, &mut Vec::new()) {
            return true;
        }
        let mut found = false;
        for_each_child_expr(expr, &mut |child| {
            found = found || self.may_run_closure(child);
        });
        found
    }

    /// Reads `place` into a value of its own when a closure writes it and a
    /// reader could see the write: a scalar and a `String` are values already.
    fn settle(&mut self, place: &mut HirExpr) {
        let container = match self.tcx.kind_of(place.ty) {
            TyKind::Vec(_)
            | TyKind::Slice(_)
            | TyKind::Array { .. }
            | TyKind::HashMap { .. }
            | TyKind::Tuple(_) => true,
            TyKind::Adt { def, .. } => {
                !self.tcx.is_managed_handle(place.ty) && !self.tcx.is_drop_type(*def)
            }
            _ => false,
        };
        if !container {
            return;
        }
        let Some(path) = PlacePath::of(place) else {
            return;
        };
        if !self.written.iter().any(|written| written.overlaps(&path)) {
            return;
        }
        let source = self.hold(place);
        self.enclose(vec![source], place);
    }

    /// Moves `value` into a binding of its own, leaving a read of the binding
    /// in its place, and answers the binding's statement.
    fn hold(&mut self, value: &mut HirExpr) -> HirStmt {
        let (ty, span) = (value.ty, value.span);
        let name = format!("__held_{}", self.next);
        self.next += 1;
        let read = self.expr(
            ty,
            value,
            HirExprKind::Path {
                segments: vec![Ident::new(&name)],
                def: None,
            },
        );
        let init = std::mem::replace(value, read);
        HirStmt {
            id: self.ids.next(),
            span,
            kind: HirStmtKind::Let {
                pattern: HirPat {
                    id: self.ids.next(),
                    span,
                    ty,
                    kind: HirPatKind::Binding {
                        name: Ident::new(&name),
                        mutable: false,
                    },
                },
                ty,
                init: Some(init),
            },
        }
    }

    /// Makes `expr` a block that runs `stmts` before it.
    fn enclose(&mut self, stmts: Vec<HirStmt>, expr: &mut HirExpr) {
        let (ty, span) = (expr.ty, expr.span);
        let unset = self.expr(ty, expr, HirExprKind::Placeholder);
        let tail = std::mem::replace(expr, unset);
        let block = HirBlock {
            id: self.ids.next(),
            span,
            stmts,
            tail: Some(Box::new(tail)),
            ty,
            is_comptime: false,
        };
        expr.kind = HirExprKind::Block(block);
    }

    fn expr(&mut self, ty: Ty, at: &HirExpr, kind: HirExprKind) -> HirExpr {
        HirExpr {
            id: self.ids.next(),
            span: at.span,
            ty,
            kind,
        }
    }
}

/// The place a sequence method walks: its receiver, or what an iterator the
/// receiver makes walks (`xs` of `xs.iter().enumerate()`).
fn walked_place(receiver: &mut HirExpr) -> &mut HirExpr {
    let mut depth = 0;
    let mut at = &*receiver;
    while let HirExprKind::MethodCall {
        receiver: inner,
        name,
        args,
        ..
    } = &at.kind
        && args.is_empty()
        && matches!(name.name.as_str(), "iter" | "enumerate" | "rev")
    {
        depth += 1;
        at = inner;
    }
    (0..depth).fold(receiver, |place, _| match &mut place.kind {
        HirExprKind::MethodCall { receiver, .. } => receiver,
        _ => unreachable!("counted as a method call above"),
    })
}
