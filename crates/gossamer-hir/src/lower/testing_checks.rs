//! `testing::check_eq` and `testing::check_ok`, rewritten so every tier
//! compares and renders their operands by type before an internal leaf
//! records the outcome in the test tally.

use gossamer_ast::{Expr as AstExpr, Ident};
use gossamer_lex::Span;
use gossamer_types::Ty;

use crate::tree::{
    HirBinaryOp, HirBlock, HirExpr, HirExprKind, HirMatchArm, HirPat, HirPatKind, HirStmt,
    HirStmtKind,
};

use super::Lowerer;

impl Lowerer<'_> {
    /// The rewrite of a lowered call to `testing::check_eq` or
    /// `testing::check_ok`, or `None` for any other call.
    pub(super) fn desugar_testing_check(
        &mut self,
        callee: &HirExpr,
        args: &mut Vec<HirExpr>,
        expr: &AstExpr,
    ) -> Option<HirExprKind> {
        let HirExprKind::Path {
            segments,
            def: None,
        } = &callee.kind
        else {
            return None;
        };
        let names: Vec<&str> = segments.iter().map(|s| s.name.as_str()).collect();
        let name = match names.as_slice() {
            ["testing", name] | ["std", "testing", name] => *name,
            _ => return None,
        };
        let result_ty = self.ty_of(expr.id);
        match (name, args.len()) {
            ("check_eq", 3) => Some(self.desugar_check_eq(args, result_ty, expr.span)),
            ("check_ok", 2) => self.desugar_check_ok(args, result_ty, expr.span),
            _ => None,
        }
    }

    /// `check_eq(left, right, message)`: each operand is bound once, then
    /// compared and rendered with `{:?}`, for
    /// `__gos_testing_check_eq(equal, message, left_text, right_text)`.
    fn desugar_check_eq(
        &mut self,
        args: &mut Vec<HirExpr>,
        result_ty: Ty,
        span: Span,
    ) -> HirExprKind {
        let message = args.remove(2);
        let right = args.remove(1);
        let left = args.remove(0);
        let (left_ty, right_ty) = (left.ty, right.ty);
        let string_ty = self.tcx.string_ty();
        let bool_ty = self.tcx.bool_ty();
        let equal = HirExpr {
            id: self.fresh(),
            span,
            ty: bool_ty,
            kind: HirExprKind::Binary {
                op: HirBinaryOp::Eq,
                lhs: Box::new(self.entry_path(span, "__gos_check_left", left_ty)),
                rhs: Box::new(self.entry_path(span, "__gos_check_right", right_ty)),
            },
        };
        let left_value = self.entry_path(span, "__gos_check_left", left_ty);
        let right_value = self.entry_path(span, "__gos_check_right", right_ty);
        let left_text = self.builtin_call("__debug", vec![left_value], string_ty, span);
        let right_text = self.builtin_call("__debug", vec![right_value], string_ty, span);
        let outcome = self.builtin_call(
            "__gos_testing_check_eq",
            vec![equal, message, left_text, right_text],
            result_ty,
            span,
        );
        let inner = self.bind_once(right, "__gos_check_right", outcome);
        self.bind_once(left, "__gos_check_left", inner).kind
    }

    /// `check_ok(result, message)`: an `Ok` is recorded and passed through,
    /// and an `Err` is recorded with its `{}` text and answers the `Err`
    /// `__gos_testing_check_ok_failed` builds.
    fn desugar_check_ok(
        &mut self,
        args: &mut Vec<HirExpr>,
        result_ty: Ty,
        span: Span,
    ) -> Option<HirExprKind> {
        let checked_ty = args[0].ty;
        let gossamer_types::TyKind::Adt { def, substs } = self.tcx.kind_of(checked_ty).clone()
        else {
            return None;
        };
        if def.local != u32::MAX {
            return None;
        }
        let (ok_ty, err_ty) = (*substs.types().first()?, *substs.types().get(1)?);
        let message = args.remove(1);
        let checked = args.remove(0);
        let ok_arm = HirMatchArm {
            pattern: self.variant_binding(checked_ty, "Ok", "__gos_check_value", ok_ty, span),
            guard: None,
            body: self.check_ok_passed(ok_ty, result_ty, span),
        };
        let string_ty = self.tcx.string_ty();
        let error = self.entry_path(span, "__gos_check_err", err_ty);
        let error_text = self.builtin_call("__concat", vec![error], string_ty, span);
        let message_value = self.entry_path(span, "__gos_check_message", string_ty);
        let err_arm = HirMatchArm {
            pattern: self.variant_binding(checked_ty, "Err", "__gos_check_err", err_ty, span),
            guard: None,
            body: self.builtin_call(
                "__gos_testing_check_ok_failed",
                vec![message_value, error_text],
                result_ty,
                span,
            ),
        };
        let outcome = HirExpr {
            id: self.fresh(),
            span,
            ty: result_ty,
            kind: HirExprKind::Match {
                scrutinee: Box::new(self.entry_path(span, "__gos_check_result", checked_ty)),
                arms: vec![ok_arm, err_arm],
            },
        };
        let inner = self.bind_once(message, "__gos_check_message", outcome);
        Some(self.bind_once(checked, "__gos_check_result", inner).kind)
    }

    /// `{ __gos_testing_check_ok_passed(); Ok(__gos_check_value) }`.
    fn check_ok_passed(&mut self, ok_ty: Ty, result_ty: Ty, span: Span) -> HirExpr {
        let unit_ty = self.tcx.unit();
        let passed = self.builtin_call("__gos_testing_check_ok_passed", Vec::new(), unit_ty, span);
        let value = self.entry_path(span, "__gos_check_value", ok_ty);
        let rewrapped = self.builtin_call("Ok", vec![value], result_ty, span);
        HirExpr {
            id: self.fresh(),
            span,
            ty: result_ty,
            kind: HirExprKind::Block(HirBlock {
                id: self.fresh(),
                span,
                ty: result_ty,
                stmts: vec![HirStmt {
                    id: self.fresh(),
                    span,
                    kind: HirStmtKind::Expr {
                        expr: passed,
                        has_semi: true,
                    },
                }],
                tail: Some(Box::new(rewrapped)),
                is_comptime: false,
            }),
        }
    }

    /// The pattern `variant(name)` over a value of `carrier_ty`.
    fn variant_binding(
        &mut self,
        carrier_ty: Ty,
        variant: &str,
        name: &str,
        ty: Ty,
        span: Span,
    ) -> HirPat {
        let binding = HirPat {
            id: self.fresh(),
            span,
            ty,
            kind: HirPatKind::Binding {
                name: Ident::new(name),
                mutable: false,
            },
        };
        HirPat {
            id: self.fresh(),
            span,
            ty: carrier_ty,
            kind: HirPatKind::Variant {
                name: Ident::new(variant),
                fields: vec![binding],
            },
        }
    }

    /// `body` with `value` bound to `name`, evaluated once before it.
    pub(super) fn bind_once(&mut self, value: HirExpr, name: &str, body: HirExpr) -> HirExpr {
        let span = value.span;
        HirExpr {
            id: self.fresh(),
            span,
            ty: body.ty,
            kind: HirExprKind::Match {
                arms: vec![HirMatchArm {
                    pattern: HirPat {
                        id: self.fresh(),
                        span,
                        ty: value.ty,
                        kind: HirPatKind::Binding {
                            name: Ident::new(name),
                            mutable: false,
                        },
                    },
                    guard: None,
                    body,
                }],
                scrutinee: Box::new(value),
            },
        }
    }
}
