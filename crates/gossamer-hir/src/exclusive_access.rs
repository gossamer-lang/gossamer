//! Exclusive access to a binding while a call holds `&mut` to one of its
//! elements.
//!
//! While `f(&mut grid[i], ..)` runs, the element is the callee's alone, and
//! nothing else may use `grid` (a method that changes `grid[i]` in place holds
//! it the same way). The checker rejects what a call shows itself: a closure
//! argument that captures `grid`, or another `&mut` into it. This pass covers
//! what only execution shows. A call that is handed a closure (directly, or in
//! a struct, tuple, or collection) and whose binding a closure can reach (one
//! a closure in the same function captures, or one reached through a `&mut`
//! parameter) marks the vector for the length of the call and clears the mark
//! on every exit; in a program with such a call, a closure that captures a
//! vector checks the mark when it runs and stops the program when it is set.
//! A local no closure captures is marked nowhere, and a program with no marked
//! call checks nothing.
//!
//! The call's other arguments, and the indices of its `&mut` places, are read
//! into bindings first, in the order they are written, so the mark starts
//! once they are read, as the access does.

use std::collections::HashSet;

use gossamer_ast::Ident;
use gossamer_lex::Span;
use gossamer_types::{FnSig, IntTy, Ty, TyCtxt, TyKind};

use crate::capture_cells::{is_spawn_of_closure, mut_self_method_names, place_root, scan_free};
use crate::ids::HirIdGenerator;
use crate::tree::{
    HirBlock, HirExpr, HirExprKind, HirFn, HirItem, HirItemKind, HirLiteral, HirPat, HirPatKind,
    HirProgram, HirStmt, HirStmtKind, HirUnaryOp, for_each_child_expr, for_each_child_expr_mut,
};

const BEGIN: &str = "__gos_vec_excl_begin";
const END: &str = "__gos_vec_excl_end";
const CHECK: &str = "__gos_vec_excl_check";

/// Marks every call in `program` that holds an element of a binding a
/// closure can reach, and checks those marks where closures run.
pub(crate) fn guard_exclusive_access(
    program: &mut HirProgram,
    tcx: &mut TyCtxt,
    ids: &mut HirIdGenerator,
) {
    let mut pass = Pass {
        tcx,
        ids,
        mut_self: mut_self_method_names(program),
        temp: 0,
        marked: false,
        roots: HashSet::new(),
    };
    for item in &mut program.items {
        pass.for_each_fn(item, &mut |pass, decl| pass.mark_calls(decl));
    }
    if !pass.marked {
        return;
    }
    for item in &mut program.items {
        pass.for_each_fn(item, &mut |pass, decl| {
            if let Some(body) = &mut decl.body {
                pass.check_closures_in_block(&mut body.block);
            }
        });
    }
}

struct Pass<'a> {
    tcx: &'a mut TyCtxt,
    ids: &'a mut HirIdGenerator,
    /// Methods some `impl` declares with a `&mut self` receiver.
    mut_self: HashSet<String>,
    temp: u32,
    /// Whether some call is marked, so closures need their checks.
    marked: bool,
    /// Locals of the function being marked a closure can reach.
    roots: HashSet<String>,
}

impl Pass<'_> {
    fn for_each_fn(&mut self, item: &mut HirItem, f: &mut impl FnMut(&mut Self, &mut HirFn)) {
        match &mut item.kind {
            HirItemKind::Fn(decl) => f(self, decl),
            HirItemKind::Impl(imp) => imp.methods.iter_mut().for_each(|m| f(self, m)),
            HirItemKind::Trait(tr) => tr.methods.iter_mut().for_each(|m| f(self, m)),
            HirItemKind::Const(_) | HirItemKind::Static(_) | HirItemKind::Adt(_) => {}
        }
    }

    fn mark_calls(&mut self, decl: &mut HirFn) {
        let Some(body) = &mut decl.body else {
            return;
        };
        let mut roots = HashSet::new();
        for param in &decl.params {
            if matches!(self.tcx.kind_of(param.ty), TyKind::Ref { .. })
                && let HirPatKind::Binding { name, .. } = &param.pattern.kind
            {
                roots.insert(name.name.clone());
            }
        }
        if decl.has_self
            && decl.params.first().is_some_and(|param| {
                matches!(&param.pattern.kind, HirPatKind::Binding { name, mutable: true }
                    if name.name == "self")
            })
        {
            roots.insert("self".to_string());
        }
        collect_captured(&body.block, &mut roots);
        self.roots = roots;
        self.visit_block(&mut body.block);
    }

    fn visit_block(&mut self, block: &mut HirBlock) {
        for stmt in &mut block.stmts {
            match &mut stmt.kind {
                HirStmtKind::Let { init: Some(e), .. }
                | HirStmtKind::Expr { expr: e, .. }
                | HirStmtKind::Defer(e) => self.visit_expr(e),
                HirStmtKind::Let { init: None, .. } | HirStmtKind::Item(_) => {}
            }
        }
        if let Some(tail) = &mut block.tail {
            self.visit_expr(tail);
        }
    }

    fn visit_expr(&mut self, expr: &mut HirExpr) {
        if let HirExprKind::Block(block) = &mut expr.kind {
            self.visit_block(block);
            return;
        }
        for_each_child_expr_mut(expr, &mut |child| self.visit_expr(child));
        self.mark_call(expr);
    }

    /// The vector a call holds an element of, when that vector's binding is
    /// one a closure can reach: the base of the first index on the way from
    /// the binding to a `&mut` argument, or to the receiver of a method that
    /// changes it in place.
    fn held_container(&self, expr: &HirExpr) -> Option<HirExpr> {
        let mut places: Vec<&HirExpr> = Vec::new();
        match &expr.kind {
            HirExprKind::Call { args, .. } => places.extend(args.iter().filter_map(mut_place)),
            HirExprKind::MethodCall {
                receiver,
                name,
                args,
                ..
            } => {
                if gossamer_types::is_mutating_method_name(&name.name)
                    || self.mut_self.contains(&name.name)
                {
                    places.push(receiver);
                }
                places.extend(args.iter().filter_map(mut_place));
            }
            _ => return None,
        }
        // Only code the call runs can use the binding during it, and a call
        // runs the program's code only through a closure it is handed:
        // directly, or in a struct, tuple, or collection.
        let mut others: Vec<Ty> = match &expr.kind {
            HirExprKind::Call { args, .. } => args
                .iter()
                .filter(|arg| mut_place(arg).is_none())
                .map(|arg| arg.ty)
                .collect(),
            HirExprKind::MethodCall { args, .. } => args
                .iter()
                .filter(|arg| mut_place(arg).is_none())
                .map(|arg| arg.ty)
                .collect(),
            _ => Vec::new(),
        };
        if let HirExprKind::MethodCall { name, .. } = &expr.kind
            && self.mut_self.contains(&name.name)
        {
            // A program's method may reach a closure through what its
            // receiver holds.
            if let HirExprKind::MethodCall { receiver, .. } = &expr.kind {
                others.push(receiver.ty);
            }
        }
        if !others
            .iter()
            .any(|ty| may_hold_closure(self.tcx, *ty, &mut Vec::new()))
        {
            return None;
        }
        places.into_iter().find_map(|place| {
            let root = place_root(place)?;
            if !self.roots.contains(root) {
                return None;
            }
            first_index_base(place).cloned()
        })
    }

    fn mark_call(&mut self, expr: &mut HirExpr) {
        let Some(container) = self.held_container(expr) else {
            return;
        };
        let span = expr.span;
        let mut stmts = Vec::new();
        match &mut expr.kind {
            HirExprKind::Call { args, .. } => {
                for arg in args.iter_mut() {
                    self.read_first(arg, &mut stmts);
                }
            }
            HirExprKind::MethodCall { receiver, args, .. } => {
                self.read_indices(receiver, &mut stmts);
                for arg in args.iter_mut() {
                    self.read_first(arg, &mut stmts);
                }
            }
            _ => return,
        }
        self.marked = true;
        let i64_ty = self.tcx.int_ty(IntTy::I64);
        let unit = self.tcx.unit();
        let key = self.temp_name("key");
        let begin = self.call(BEGIN, vec![container], i64_ty, span);
        stmts.push(self.let_stmt(&key, i64_ty, begin, span));
        let key_read = self.path(&key, i64_ty, span);
        let end = self.call(END, vec![key_read], unit, span);
        stmts.push(HirStmt {
            id: self.ids.next(),
            span,
            kind: HirStmtKind::Defer(end),
        });
        let ty = expr.ty;
        let call = std::mem::replace(
            expr,
            HirExpr {
                id: self.ids.next(),
                span,
                ty,
                kind: HirExprKind::Placeholder,
            },
        );
        let block = HirBlock {
            id: self.ids.next(),
            span,
            stmts,
            tail: Some(Box::new(call)),
            ty,
            is_comptime: false,
        };
        *expr = self.expr(ty, span, HirExprKind::Block(block));
    }

    /// Reads an argument into a binding before the call, or, for a `&mut`
    /// place, the indices along it, so each is read where it is written.
    fn read_first(&mut self, arg: &mut HirExpr, stmts: &mut Vec<HirStmt>) {
        match &mut arg.kind {
            HirExprKind::Unary {
                op: HirUnaryOp::RefMut | HirUnaryOp::RefShared,
                operand,
            } => self.read_indices(operand, stmts),
            HirExprKind::Path { .. } | HirExprKind::Literal(_) => {}
            _ => self.hoist(arg, stmts),
        }
    }

    /// Reads each index along `place` into a binding, from the root out.
    fn read_indices(&mut self, place: &mut HirExpr, stmts: &mut Vec<HirStmt>) {
        match &mut place.kind {
            HirExprKind::Index { base, index } => {
                self.read_indices(base, stmts);
                if !matches!(
                    index.kind,
                    HirExprKind::Path { .. } | HirExprKind::Literal(_) | HirExprKind::Range { .. }
                ) {
                    self.hoist(index, stmts);
                }
            }
            HirExprKind::Field { receiver, .. } | HirExprKind::TupleIndex { receiver, .. } => {
                self.read_indices(receiver, stmts);
            }
            _ => {}
        }
    }

    fn hoist(&mut self, value: &mut HirExpr, stmts: &mut Vec<HirStmt>) {
        let name = self.temp_name("arg");
        let (ty, span) = (value.ty, value.span);
        let read = self.path(&name, ty, span);
        let value = std::mem::replace(value, read);
        stmts.push(self.let_stmt(&name, ty, value, span));
    }

    fn check_closures_in_block(&mut self, block: &mut HirBlock) {
        for stmt in &mut block.stmts {
            match &mut stmt.kind {
                HirStmtKind::Let { init: Some(e), .. }
                | HirStmtKind::Expr { expr: e, .. }
                | HirStmtKind::Defer(e) => self.check_closures(e),
                HirStmtKind::Let { init: None, .. } | HirStmtKind::Item(_) => {}
            }
        }
        if let Some(tail) = &mut block.tail {
            self.check_closures(tail);
        }
    }

    /// Puts a check of each captured vector at the start of every closure in
    /// `expr` but a spawned one, which runs on a snapshot.
    fn check_closures(&mut self, expr: &mut HirExpr) {
        if is_spawn_of_closure(expr) {
            if let HirExprKind::Call { args, .. } = &mut expr.kind
                && let Some(HirExprKind::Closure { body, .. }) =
                    args.first_mut().map(|a| &mut a.kind)
            {
                self.check_closures(body);
            }
            return;
        }
        if let HirExprKind::Block(block) = &mut expr.kind {
            self.check_closures_in_block(block);
            return;
        }
        for_each_child_expr_mut(expr, &mut |child| self.check_closures(child));
        if !matches!(expr.kind, HirExprKind::Closure { .. }) {
            return;
        }
        let mut captured: Vec<(String, Ty)> = Vec::new();
        scan_free(expr, &HashSet::new(), &mut |found, _| {
            if let HirExprKind::Path { segments, .. } = &found.kind
                && !captured.iter().any(|(name, _)| *name == segments[0].name)
            {
                captured.push((segments[0].name.clone(), found.ty));
            }
        });
        captured
            .retain(|(_, ty)| matches!(self.tcx.kind_of(peel_refs(self.tcx, *ty)), TyKind::Vec(_)));
        if captured.is_empty() {
            return;
        }
        let HirExprKind::Closure { body, .. } = &mut expr.kind else {
            return;
        };
        let span = body.span;
        let unit = self.tcx.unit();
        let string_ty = self.tcx.string_ty();
        let mut stmts = Vec::new();
        for (name, ty) in captured {
            let value = self.path(&name, ty, span);
            let label = self.expr(
                string_ty,
                span,
                HirExprKind::Literal(HirLiteral::String(name)),
            );
            let check = self.call(CHECK, vec![value, label], unit, span);
            stmts.push(HirStmt {
                id: self.ids.next(),
                span,
                kind: HirStmtKind::Expr {
                    expr: check,
                    has_semi: true,
                },
            });
        }
        let ty = body.ty;
        let old = std::mem::replace(
            body.as_mut(),
            HirExpr {
                id: self.ids.next(),
                span,
                ty,
                kind: HirExprKind::Placeholder,
            },
        );
        let block = HirBlock {
            id: self.ids.next(),
            span,
            stmts,
            tail: Some(Box::new(old)),
            ty,
            is_comptime: false,
        };
        **body = self.expr(ty, span, HirExprKind::Block(block));
    }

    fn call(&mut self, name: &str, args: Vec<HirExpr>, output: Ty, span: Span) -> HirExpr {
        let inputs = args.iter().map(|arg| arg.ty).collect();
        let callee_ty = self.tcx.intern(TyKind::FnPtr(FnSig { inputs, output }));
        let callee = self.path(name, callee_ty, span);
        self.expr(
            output,
            span,
            HirExprKind::Call {
                callee: Box::new(callee),
                args,
            },
        )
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

    fn let_stmt(&mut self, name: &str, ty: Ty, init: HirExpr, span: Span) -> HirStmt {
        HirStmt {
            id: self.ids.next(),
            span,
            kind: HirStmtKind::Let {
                pattern: HirPat {
                    id: self.ids.next(),
                    span,
                    ty,
                    kind: HirPatKind::Binding {
                        name: Ident::new(name),
                        mutable: false,
                    },
                },
                ty,
                init: Some(init),
            },
        }
    }

    fn temp_name(&mut self, tag: &str) -> String {
        self.temp += 1;
        format!("__excl_{tag}_{}", self.temp)
    }
}

/// The place under a `&mut` argument.
fn mut_place(arg: &HirExpr) -> Option<&HirExpr> {
    match &arg.kind {
        HirExprKind::Unary {
            op: HirUnaryOp::RefMut,
            operand,
        } => Some(operand),
        _ => None,
    }
}

/// The base of the index nearest the binding along `place`, unless that index
/// is a range: a window is checked apart (see `disjoint_windows`).
fn first_index_base(place: &HirExpr) -> Option<&HirExpr> {
    let mut found = None;
    let mut at = place;
    loop {
        match &at.kind {
            HirExprKind::Index { base, index } => {
                found = (!matches!(index.kind, HirExprKind::Range { .. })).then_some(&**base);
                at = base;
            }
            HirExprKind::Field { receiver, .. } | HirExprKind::TupleIndex { receiver, .. } => {
                at = receiver;
            }
            _ => return found,
        }
    }
}

/// Adds to `roots` every local some closure in `block` captures, a spawned
/// closure's snapshot apart.
fn collect_captured(block: &HirBlock, roots: &mut HashSet<String>) {
    fn visit(expr: &HirExpr, roots: &mut HashSet<String>) {
        if is_spawn_of_closure(expr) {
            return;
        }
        if matches!(expr.kind, HirExprKind::Closure { .. }) {
            scan_free(expr, &HashSet::new(), &mut |found, _| {
                if let HirExprKind::Path { segments, .. } = &found.kind {
                    roots.insert(segments[0].name.clone());
                }
            });
        }
        for_each_child_expr(expr, &mut |child| visit(child, roots));
    }
    for stmt in &block.stmts {
        match &stmt.kind {
            HirStmtKind::Let { init: Some(e), .. }
            | HirStmtKind::Expr { expr: e, .. }
            | HirStmtKind::Defer(e) => visit(e, roots),
            HirStmtKind::Let { init: None, .. } | HirStmtKind::Item(_) => {}
        }
    }
    if let Some(tail) = &block.tail {
        visit(tail, roots);
    }
}

/// Whether a value of `ty` can hold a closure: is one, or holds one in a
/// field, element, payload, or entry.
pub(crate) fn may_hold_closure(tcx: &TyCtxt, ty: Ty, seen: &mut Vec<Ty>) -> bool {
    if seen.contains(&ty) {
        return false;
    }
    seen.push(ty);
    match tcx.kind_of(ty).clone() {
        TyKind::FnPtr(_) | TyKind::FnTrait(_) | TyKind::Var(_) | TyKind::Param { .. } => true,
        TyKind::Ref { inner, .. } | TyKind::Vec(inner) | TyKind::Slice(inner) => {
            may_hold_closure(tcx, inner, seen)
        }
        TyKind::Array { elem, .. } => may_hold_closure(tcx, elem, seen),
        TyKind::Tuple(elems) => elems.iter().any(|t| may_hold_closure(tcx, *t, seen)),
        TyKind::HashMap { key, value, .. } => {
            may_hold_closure(tcx, key, seen) || may_hold_closure(tcx, value, seen)
        }
        TyKind::Adt { def, substs } => {
            substs
                .types()
                .into_iter()
                .any(|t| may_hold_closure(tcx, t, seen))
                || tcx.struct_field_tys(def).is_some_and(|fields| {
                    fields
                        .to_vec()
                        .iter()
                        .any(|t| may_hold_closure(tcx, *t, seen))
                })
                || tcx.enum_variant_tys(def).is_some_and(|variants| {
                    variants
                        .to_vec()
                        .iter()
                        .flatten()
                        .any(|t| may_hold_closure(tcx, *t, seen))
                })
        }
        _ => false,
    }
}

fn peel_refs(tcx: &TyCtxt, mut ty: Ty) -> Ty {
    while let TyKind::Ref { inner, .. } = tcx.kind_of(ty) {
        ty = *inner;
    }
    ty
}
