//! Reads the value `self` names wherever a `&self` method stores it.
//!
//! In a `&self` method, `self` is a reference, and it is the only shared
//! reference a program can write. A place that stores a value (`#[self]`,
//! `Some(self)`, `(self, other)`, `h.x = self`) stores the value `self` refers
//! to, so the reference is read there explicitly. Field access, method calls
//! on it, comparisons, matching, and calls of the program's functions work
//! on the reference itself and are left as they are.

use std::collections::HashSet;

use gossamer_resolve::DefId;
use gossamer_types::{Mutbl, Ty, TyCtxt, TyKind};

use crate::ids::HirIdGenerator;
use crate::tree::{
    HirArrayExpr, HirBlock, HirExpr, HirExprKind, HirItemKind, HirProgram, HirStmtKind, HirUnaryOp,
    for_each_child_expr_mut,
};

/// Rewrites every stored reference in `program` into a read of its value.
pub(crate) fn read_stored_references(
    program: &mut HirProgram,
    tcx: &mut TyCtxt,
    ids: &mut HirIdGenerator,
) {
    let declared = |wanted: fn(&HirItemKind) -> bool| -> HashSet<DefId> {
        let items = program.items.iter().filter(|item| wanted(&item.kind));
        items.filter_map(|item| item.def).collect()
    };
    let functions = declared(|kind| matches!(kind, HirItemKind::Fn(_)));
    let types = declared(|kind| matches!(kind, HirItemKind::Adt(_)));
    let referent = tcx.error_ty();
    let tcx = &*tcx;
    let mut reader = Reader {
        tcx,
        ids,
        functions,
        types,
        referent,
    };
    for item in &mut program.items {
        let methods = match &mut item.kind {
            HirItemKind::Impl(imp) => &mut imp.methods,
            HirItemKind::Trait(t) => &mut t.methods,
            _ => continue,
        };
        for method in methods {
            let receiver = method.params.first().filter(|_| method.has_self);
            let Some(TyKind::Ref {
                mutability: Mutbl::Not,
                inner,
            }) = receiver.map(|p| tcx.kind_of(p.ty))
            else {
                continue;
            };
            reader.referent = *inner;
            if let Some(body) = &mut method.body {
                reader.block(&mut body.block);
                if let Some(tail) = &mut body.block.tail {
                    reader.store_branch(tail);
                }
            }
        }
    }
}

struct Reader<'a> {
    tcx: &'a TyCtxt,
    ids: &'a mut HirIdGenerator,
    functions: HashSet<DefId>,
    types: HashSet<DefId>,
    /// The type of the value `self` refers to in the method being visited.
    referent: Ty,
}

impl Reader<'_> {
    /// Reads the value `self` refers to, when `expr` names it.
    fn store(&mut self, expr: &mut HirExpr) {
        if !matches!(&expr.kind, HirExprKind::Path { segments, .. }
            if matches!(segments.as_slice(), [name] if name.name == "self"))
        {
            return;
        }
        let read = HirExpr {
            id: self.ids.next(),
            span: expr.span,
            ty: self.referent,
            kind: HirExprKind::Placeholder,
        };
        let operand = std::mem::replace(expr, read);
        expr.kind = HirExprKind::Unary {
            op: HirUnaryOp::Deref,
            operand: Box::new(operand),
        };
    }

    fn block(&mut self, block: &mut HirBlock) {
        for stmt in &mut block.stmts {
            match &mut stmt.kind {
                HirStmtKind::Let {
                    init: Some(expr), ..
                } => {
                    self.expr(expr);
                    self.store_branch(expr);
                }
                HirStmtKind::Expr { expr, .. } | HirStmtKind::Defer(expr) => self.expr(expr),
                HirStmtKind::Let { init: None, .. } | HirStmtKind::Item(_) => {}
            }
        }
        if let Some(tail) = &mut block.tail {
            self.expr(tail);
        }
    }

    /// Reads `self` where it is the value of a branch, directly or as the last
    /// expression of the branch's block.
    fn store_branch(&mut self, expr: &mut HirExpr) {
        match &mut expr.kind {
            HirExprKind::Block(HirBlock {
                tail: Some(tail), ..
            }) => self.store_branch(tail),
            _ => self.store(expr),
        }
    }

    /// Whether a call hands its arguments to a function of the program, which
    /// reads a struct or enum parameter through the reference it is given. A
    /// value with `impl Drop` is counted, so it is always passed itself.
    fn calls_program_function(&self, callee: &HirExpr) -> bool {
        let counted = matches!(self.tcx.kind_of(self.referent), TyKind::Adt { def, .. }
            if self.tcx.is_drop_type(*def));
        !counted
            && matches!(&callee.kind, HirExprKind::Path { def: Some(def), .. }
            if self.functions.contains(def))
    }

    /// Whether `ty` is a type the program declares, whose methods read their
    /// parameters through the references they are given.
    fn declared_by_program(&self, ty: Ty) -> bool {
        let ty = match self.tcx.kind_of(ty) {
            TyKind::Ref { inner, .. } => *inner,
            _ => ty,
        };
        matches!(self.tcx.kind_of(ty), TyKind::Adt { def, .. } if self.types.contains(def))
    }

    fn expr(&mut self, expr: &mut HirExpr) {
        if let HirExprKind::Block(block) = &mut expr.kind {
            self.block(block);
            return;
        }
        for_each_child_expr_mut(expr, &mut |child| self.expr(child));
        match &mut expr.kind {
            HirExprKind::Tuple(elems) | HirExprKind::Array(HirArrayExpr::List(elems)) => {
                for elem in elems {
                    self.store(elem);
                }
            }
            HirExprKind::Array(HirArrayExpr::Repeat { value, .. })
            | HirExprKind::Assign { value, .. } => self.store(value),
            HirExprKind::Call { callee, args } if !self.calls_program_function(callee) => {
                for arg in args {
                    self.store(arg);
                }
            }
            HirExprKind::MethodCall { receiver, name, .. } if name.name == "clone" => {
                self.store(receiver);
            }
            HirExprKind::MethodCall { receiver, args, .. }
                if !self.declared_by_program(receiver.ty) =>
            {
                for arg in args {
                    self.store(arg);
                }
            }
            HirExprKind::If {
                then_branch,
                else_branch: Some(else_branch),
                ..
            } => {
                self.store_branch(then_branch);
                self.store_branch(else_branch);
            }
            HirExprKind::Match { arms, .. } => {
                for arm in arms {
                    self.store_branch(&mut arm.body);
                }
            }
            HirExprKind::Break {
                value: Some(value), ..
            }
            | HirExprKind::Return(Some(value))
            | HirExprKind::Closure { body: value, .. } => self.store_branch(value),
            _ => {}
        }
    }
}
