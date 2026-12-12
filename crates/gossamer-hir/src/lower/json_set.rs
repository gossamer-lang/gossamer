//! `json::set` through a `&mut json::Value`.
//!
//! `json::set(value, key, next)` answers the updated document. A program
//! that holds the document behind a `&mut json::Value` (a parameter
//! `doc: &mut json::Value`) writes `json::set(doc, key, next)` to change it
//! in place, as `json::set(&mut place, ..)` changes `place`: the call becomes
//! `{ *doc = json::set(*doc, key, next); *doc }`, which stores the update
//! through the reference and still answers the document.

use gossamer_ast::{Expr as AstExpr, ExprKind as AstExprKind};
use gossamer_types::{Mutbl, Ty, TyKind};

use crate::tree::{HirBlock, HirExpr, HirExprKind, HirStmt, HirStmtKind, HirUnaryOp};

use super::Lowerer;

impl Lowerer<'_> {
    /// The write-back block for `json::set(doc, key, next)` whose `doc` is a
    /// name of type `&mut json::Value`, or `None` for any other expression.
    pub(super) fn lower_json_set_through_ref(&mut self, expr: &AstExpr) -> Option<HirExpr> {
        let AstExprKind::Call { callee, args } = &expr.kind else {
            return None;
        };
        if !callee.is_json_set_callee() || args.len() != 3 {
            return None;
        }
        let AstExprKind::Path(path) = &args[0].kind else {
            return None;
        };
        if path.segments.len() != 1 {
            return None;
        }
        let ref_ty = self.ty_of(args[0].id);
        let Some(TyKind::Ref {
            mutability: Mutbl::Mut,
            inner,
        }) = self.tcx.kind(ref_ty)
        else {
            return None;
        };
        let value_ty: Ty = *inner;
        let span = expr.span;
        let read = |this: &mut Self| {
            let reference = this.lower_expr(&args[0]);
            HirExpr {
                id: this.fresh(),
                span: args[0].span,
                ty: value_ty,
                kind: HirExprKind::Unary {
                    op: HirUnaryOp::Deref,
                    operand: Box::new(reference),
                },
            }
        };
        let current = read(self);
        let key = self.lower_expr(&args[1]);
        let next = self.lower_expr(&args[2]);
        let set_call = HirExpr {
            id: self.fresh(),
            span,
            ty: value_ty,
            kind: HirExprKind::Call {
                callee: Box::new(self.lower_expr(callee)),
                args: vec![current, key, next],
            },
        };
        let place = read(self);
        let unit = self.tcx.unit();
        let store = HirExpr {
            id: self.fresh(),
            span,
            ty: unit,
            kind: HirExprKind::Assign {
                place: Box::new(place),
                value: Box::new(set_call),
            },
        };
        let stmt = HirStmt {
            id: self.fresh(),
            span,
            kind: HirStmtKind::Expr {
                expr: store,
                has_semi: true,
            },
        };
        let tail = read(self);
        Some(HirExpr {
            id: self.fresh(),
            span,
            ty: value_ty,
            kind: HirExprKind::Block(HirBlock {
                id: self.fresh(),
                span,
                stmts: vec![stmt],
                tail: Some(Box::new(tail)),
                ty: value_ty,
                is_comptime: false,
            }),
        })
    }
}
