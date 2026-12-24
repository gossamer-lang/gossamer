//! `fold` and `reduce` of a struct, tuple, or array as the loop they describe.
//!
//! An accumulator passed to a callback by value is copied at each call when it
//! holds a growable collection, so a fold that builds one element by element
//! would copy everything built so far at every step. Written as a loop,
//!
//! ```text
//! { let mut acc = seed; for x in xs { <body, answering into acc> }; acc }
//! ```
//!
//! the accumulator is one local the body writes in place. A `Vec`, map, or set
//! accumulator already crosses to its callback as the one handle it is, so
//! only aggregates take this path, and only with the step written as a closure
//! literal that never leaves early.

use std::collections::HashSet;

use gossamer_ast::Ident;
use gossamer_lex::Span;
use gossamer_types::{Ty, TyCtxt, TyKind};

use crate::callback_params::{clone_call, place_root, shares_storage, walk_bindings};
use crate::capture_cells::HANDLE_COLLECTION_DEFS;
use crate::fuse::FOR_ITER;
use crate::ids::HirIdGenerator;
use crate::lift::collect_free_vars;
use crate::tree::{
    HirBlock, HirExpr, HirExprKind, HirFn, HirItem, HirItemKind, HirLiteral, HirMatchArm, HirParam,
    HirPat, HirPatKind, HirProgram, HirStmt, HirStmtKind, HirUnaryOp, for_each_child_expr,
    for_each_child_expr_mut,
};

/// The element a turn of the loop pulled, before the step's pattern takes it
/// apart.
const ELEMENT: &str = "__fold_elem";

/// The sequence a fold walks when its step may write the original.
const SOURCE: &str = "__fold_source";

/// Rewrites every `fold` and `reduce` over an aggregate accumulator.
pub(crate) fn unroll_aggregate_folds(
    program: &mut HirProgram,
    tcx: &mut TyCtxt,
    ids: &mut HirIdGenerator,
) {
    let mut pass = Pass { tcx, ids };
    for item in &mut program.items {
        pass.visit_item(item);
    }
}

struct Pass<'a> {
    tcx: &'a mut TyCtxt,
    ids: &'a mut HirIdGenerator,
}

impl Pass<'_> {
    fn visit_item(&mut self, item: &mut HirItem) {
        match &mut item.kind {
            HirItemKind::Fn(decl) => self.visit_fn(decl),
            HirItemKind::Impl(imp) => imp.methods.iter_mut().for_each(|m| self.visit_fn(m)),
            HirItemKind::Trait(tr) => tr.methods.iter_mut().for_each(|m| self.visit_fn(m)),
            HirItemKind::Const(_) | HirItemKind::Static(_) | HirItemKind::Adt(_) => {}
        }
    }

    fn visit_fn(&mut self, decl: &mut HirFn) {
        if let Some(body) = &mut decl.body {
            self.visit_block(&mut body.block);
        }
    }

    fn visit_block(&mut self, block: &mut HirBlock) {
        for stmt in &mut block.stmts {
            match &mut stmt.kind {
                HirStmtKind::Let { init, .. } => {
                    if let Some(init) = init {
                        self.visit(init);
                    }
                }
                HirStmtKind::Expr { expr, .. } | HirStmtKind::Defer(expr) => self.visit(expr),
                HirStmtKind::Item(item) => self.visit_item(item),
            }
        }
        if let Some(tail) = &mut block.tail {
            self.visit(tail);
        }
    }

    fn visit(&mut self, expr: &mut HirExpr) {
        if let HirExprKind::Block(block) = &mut expr.kind {
            self.visit_block(block);
            return;
        }
        for_each_child_expr_mut(expr, &mut |child| self.visit(child));
        if let Some(block) = self.unrolled(expr) {
            expr.kind = HirExprKind::Block(block);
        }
    }

    /// The loop `expr` describes, when it is a fold this pass unrolls.
    fn unrolled(&mut self, expr: &HirExpr) -> Option<HirBlock> {
        let HirExprKind::MethodCall {
            receiver,
            name,
            args,
            owner: None,
            ..
        } = &expr.kind
        else {
            return None;
        };
        let (seed, step) = match (name.name.as_str(), args.as_slice()) {
            ("fold", [seed, step]) => (Some(seed), step),
            ("reduce", [step]) => (None, step),
            _ => return None,
        };
        let HirExprKind::Closure { params, body, .. } = &step.kind else {
            return None;
        };
        let [acc, elem] = params.as_slice() else {
            return None;
        };
        let HirPatKind::Binding {
            name: acc_name,
            mutable: true,
        } = &acc.pattern.kind
        else {
            return None;
        };
        if !self.is_growable_aggregate(acc.ty)
            || leaves_early(body)
            || rebinds(body, &acc_name.name)
        {
            return None;
        }
        let span = expr.span;
        let mut stmts = Vec::new();
        let source = self.source(receiver, elem, body, &mut stmts, span)?;
        let source_ty = source.ty;
        stmts.push(self.let_stmt(FOR_ITER, true, source, span));

        let turn = self.turn(acc_name, acc.ty, elem, body, span);
        let looped = self.pull_loop(source_ty, elem.ty, turn, span);
        let result = self.path(&acc_name.name, acc.ty, span);
        let Some(seed) = seed else {
            let first = self.path(ELEMENT, acc.ty, span);
            let start = self.let_stmt(&acc_name.name, true, first, span);
            let answer = self.variant_value("Some", vec![result], expr.ty, span);
            let present = self.block(vec![start, looped], Some(answer), expr.ty, span);
            let present = self.expr(expr.ty, span, HirExprKind::Block(present));
            let missing = self.variant_value("None", Vec::new(), expr.ty, span);
            let tail = self.on_next(source_ty, elem.ty, expr.ty, present, missing, span);
            return Some(self.block(stmts, Some(tail), expr.ty, span));
        };
        let seed = if place_root(seed).is_some() {
            self.expr(seed.ty, span, clone_call(seed.clone()))
        } else {
            seed.clone()
        };
        stmts.push(self.let_stmt(&acc_name.name, true, HirExpr { ty: acc.ty, ..seed }, span));
        stmts.push(looped);
        Some(self.block(stmts, Some(result), expr.ty, span))
    }

    /// Whether `ty` is a struct, tuple, array, or user enum that reaches a
    /// growable collection.
    fn is_growable_aggregate(&self, ty: Ty) -> bool {
        let aggregate = match self.tcx.kind_of(ty) {
            TyKind::Tuple(_) | TyKind::Array { .. } => true,
            TyKind::Adt { def, .. } => {
                def.local < u32::MAX - 16 && !HANDLE_COLLECTION_DEFS.contains(&def.local)
            }
            _ => false,
        };
        aggregate && shares_storage(self.tcx, ty, &mut Vec::new())
    }

    /// The iterator the loop advances over `receiver`, or `None` for a
    /// receiver that is neither a sequence, a map, nor an iterator.
    fn source(
        &mut self,
        receiver: &HirExpr,
        elem: &HirParam,
        body: &HirExpr,
        stmts: &mut Vec<HirStmt>,
        span: Span,
    ) -> Option<HirExpr> {
        let mut ty = receiver.ty;
        while let TyKind::Ref { inner, .. } = self.tcx.kind_of(ty) {
            ty = *inner;
        }
        match self.tcx.kind_of(ty) {
            TyKind::Iterator(_) => return Some(receiver.clone()),
            TyKind::Range(_)
            | TyKind::Vec(_)
            | TyKind::Slice(_)
            | TyKind::Array { .. }
            | TyKind::HashMap { .. } => {}
            _ => return None,
        }
        let mut sequence = receiver.clone();
        // A fold walks the sequence as it was when it began.
        let may_change = match &receiver.kind {
            HirExprKind::Path { def: Some(_), .. } => true,
            _ => place_root(receiver).is_some_and(|root| {
                collect_free_vars(body, &HashSet::<String>::new(), &HashSet::<String>::new())
                    .iter()
                    .any(|name| name == root)
            }),
        };
        if may_change || place_root(receiver).is_none() {
            let value = if may_change {
                self.expr(ty, span, clone_call(sequence))
            } else {
                sequence
            };
            stmts.push(self.let_stmt(SOURCE, false, HirExpr { ty, ..value }, span));
            sequence = self.path(SOURCE, ty, span);
        }
        let iterator = self.tcx.intern(TyKind::Iterator(elem.ty));
        Some(self.expr(
            iterator,
            span,
            HirExprKind::MethodCall {
                receiver: Box::new(sequence),
                name: Ident::new("iter"),
                args: Vec::new(),
                owner: None,
                bound_trait: None,
            },
        ))
    }

    /// One turn of the loop: the step's body, answering into the accumulator.
    fn turn(
        &mut self,
        acc: &Ident,
        acc_ty: Ty,
        elem: &HirParam,
        body: &HirExpr,
        span: Span,
    ) -> HirExpr {
        let element = self.path(ELEMENT, elem.ty, span);
        let take = HirStmt {
            id: self.ids.next(),
            span,
            kind: HirStmtKind::Let {
                pattern: elem.pattern.clone(),
                ty: elem.ty,
                init: Some(element),
            },
        };
        let mut step = body.clone();
        self.answer_into(&mut step, acc, acc_ty);
        let unit = self.tcx.unit();
        let block = self.block(vec![take], Some(step), unit, span);
        self.expr(unit, span, HirExprKind::Block(block))
    }

    /// Makes `expr` store its value in the accumulator instead of answering
    /// it. A step that answers its accumulator has already written it.
    fn answer_into(&mut self, expr: &mut HirExpr, acc: &Ident, acc_ty: Ty) {
        let unit = self.tcx.unit();
        match &mut expr.kind {
            HirExprKind::Path { segments, .. } if matches!(segments.as_slice(), [name] if name.name == acc.name) =>
            {
                expr.kind = HirExprKind::Literal(HirLiteral::Unit);
                expr.ty = unit;
            }
            HirExprKind::Block(HirBlock {
                tail: Some(tail),
                ty,
                ..
            }) => {
                self.answer_into(tail, acc, acc_ty);
                *ty = unit;
                expr.ty = unit;
            }
            HirExprKind::If {
                then_branch,
                else_branch: Some(other),
                ..
            } => {
                self.answer_into(then_branch, acc, acc_ty);
                self.answer_into(other, acc, acc_ty);
                expr.ty = unit;
            }
            HirExprKind::Match { arms, .. } => {
                for arm in arms {
                    self.answer_into(&mut arm.body, acc, acc_ty);
                }
                expr.ty = unit;
            }
            _ if matches!(self.tcx.kind_of(expr.ty), TyKind::Never) => {}
            _ => {
                let span = expr.span;
                let place = self.path(&acc.name, acc_ty, span);
                let kind =
                    std::mem::replace(&mut expr.kind, HirExprKind::Literal(HirLiteral::Unit));
                let value = self.expr(expr.ty, span, kind);
                expr.kind = HirExprKind::Assign {
                    place: Box::new(place),
                    value: Box::new(value),
                };
                expr.ty = unit;
            }
        }
    }

    /// `loop { match (&mut iter).next() { Some(elem) => turn, None => break } }`.
    fn pull_loop(&mut self, source_ty: Ty, elem_ty: Ty, turn: HirExpr, span: Span) -> HirStmt {
        let unit = self.tcx.unit();
        let never = self.tcx.never();
        let stop = self.expr(
            never,
            span,
            HirExprKind::Break {
                value: None,
                label: None,
            },
        );
        let pull = self.on_next(source_ty, elem_ty, unit, turn, stop, span);
        let body = self.block(Vec::new(), Some(pull), unit, span);
        let body = self.expr(unit, span, HirExprKind::Block(body));
        let looped = self.expr(
            unit,
            span,
            HirExprKind::Loop {
                body: Box::new(body),
                label: None,
            },
        );
        HirStmt {
            id: self.ids.next(),
            span,
            kind: HirStmtKind::Expr {
                expr: looped,
                has_semi: true,
            },
        }
    }

    /// `match (&mut iter).next() { Some(elem) => present, None => missing }`.
    fn on_next(
        &mut self,
        source_ty: Ty,
        elem_ty: Ty,
        ty: Ty,
        present: HirExpr,
        missing: HirExpr,
        span: Span,
    ) -> HirExpr {
        let option_ty = self.tcx.intern(TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX - 1),
            substs: gossamer_types::Substs::from_types([elem_ty]),
        });
        let iter = self.path(FOR_ITER, source_ty, span);
        let advanced = self.expr(
            source_ty,
            span,
            HirExprKind::Unary {
                op: HirUnaryOp::RefMut,
                operand: Box::new(iter),
            },
        );
        let next = self.expr(
            option_ty,
            span,
            HirExprKind::MethodCall {
                receiver: Box::new(advanced),
                name: Ident::new("next"),
                args: Vec::new(),
                owner: None,
                bound_trait: None,
            },
        );
        let element = self.binding(ELEMENT, false, elem_ty, span);
        let some = self.variant_pattern("Some", vec![element], option_ty, span);
        let none = self.variant_pattern("None", Vec::new(), option_ty, span);
        let arm = |pattern, body| HirMatchArm {
            pattern,
            guard: None,
            body,
        };
        self.expr(
            ty,
            span,
            HirExprKind::Match {
                scrutinee: Box::new(next),
                arms: vec![arm(some, present), arm(none, missing)],
            },
        )
    }

    fn variant_pattern(&mut self, name: &str, fields: Vec<HirPat>, ty: Ty, span: Span) -> HirPat {
        HirPat {
            id: self.ids.next(),
            span,
            ty,
            kind: HirPatKind::Variant {
                name: Ident::new(name),
                fields,
            },
        }
    }

    fn variant_value(&mut self, name: &str, args: Vec<HirExpr>, ty: Ty, span: Span) -> HirExpr {
        let constructor = self.path(name, ty, span);
        if args.is_empty() {
            return constructor;
        }
        self.expr(
            ty,
            span,
            HirExprKind::Call {
                callee: Box::new(constructor),
                args,
            },
        )
    }

    fn let_stmt(&mut self, name: &str, mutable: bool, init: HirExpr, span: Span) -> HirStmt {
        let ty = init.ty;
        HirStmt {
            id: self.ids.next(),
            span,
            kind: HirStmtKind::Let {
                pattern: self.binding(name, mutable, ty, span),
                ty,
                init: Some(init),
            },
        }
    }

    fn block(
        &mut self,
        stmts: Vec<HirStmt>,
        tail: Option<HirExpr>,
        ty: Ty,
        span: Span,
    ) -> HirBlock {
        HirBlock {
            id: self.ids.next(),
            span,
            stmts,
            tail: tail.map(Box::new),
            ty,
            is_comptime: false,
        }
    }

    fn expr(&mut self, ty: Ty, span: Span, kind: HirExprKind) -> HirExpr {
        HirExpr {
            id: self.ids.next(),
            span,
            ty,
            kind,
        }
    }

    fn path(&mut self, name: &str, ty: Ty, span: Span) -> HirExpr {
        self.expr(
            ty,
            span,
            HirExprKind::Path {
                segments: vec![Ident::new(name)],
                def: None,
            },
        )
    }

    fn binding(&mut self, name: &str, mutable: bool, ty: Ty, span: Span) -> HirPat {
        HirPat {
            id: self.ids.next(),
            span,
            ty,
            kind: HirPatKind::Binding {
                name: Ident::new(name),
                mutable,
            },
        }
    }
}

/// Whether a step's body can end before its last expression: a `return`, or
/// the one a `?` holds, outside any closure of its own.
fn leaves_early(expr: &HirExpr) -> bool {
    match &expr.kind {
        HirExprKind::Return(_) => true,
        HirExprKind::Closure { .. } => false,
        _ => {
            let mut found = false;
            for_each_child_expr(expr, &mut |child| found |= leaves_early(child));
            found
        }
    }
}

/// Whether anything under `expr` binds `name` again.
fn rebinds(expr: &HirExpr, name: &str) -> bool {
    let mut found = false;
    let mut check = |pattern: &HirPat| {
        walk_bindings(pattern, &mut |bound, _, _| found |= bound.name == name);
    };
    match &expr.kind {
        HirExprKind::Block(block) => {
            for stmt in &block.stmts {
                if let HirStmtKind::Let { pattern, .. } = &stmt.kind {
                    check(pattern);
                }
            }
        }
        HirExprKind::Match { arms, .. } => arms.iter().for_each(|arm| check(&arm.pattern)),
        HirExprKind::Closure { params, .. } => params.iter().for_each(|p| check(&p.pattern)),
        HirExprKind::Select { arms } => {
            for arm in arms {
                if let crate::tree::HirSelectOp::Recv { pattern, .. } = &arm.op {
                    check(pattern);
                }
            }
        }
        _ => {}
    }
    for_each_child_expr(expr, &mut |child| found |= rebinds(child, name));
    found
}
