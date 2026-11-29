//! A `sync::Shared<T>` whose value is wider than a word.
//!
//! The slot a `Shared` guards is one word on every tier. An integer of at
//! most 64 bits is that word; any other value is boxed in a one-element
//! `Vec<T>`, whose handle is one word, and the calls on such a `Shared`
//! become the `__gos_shared_box_*` leaves here, where the guarded type is
//! known:
//!
//! - `Shared::new(v)` is `__gos_shared_box_new(#[v])`;
//! - `s.get()` is `__gos_shared_box_get(s)[0]`, and `s.set(v)` is `__gos_shared_box_set(s, #[v])`;
//! - `s.update(f)` takes the lock, runs `f` on the value, stores what `f`
//!   answers, and gives the lock back; `s.with(f)` does the same without
//!   the store. A `defer` gives the lock back when `f` panics, storing
//!   nothing, so the value stays as it was before the update began.

use gossamer_ast::{Expr as AstExpr, ExprKind as AstExprKind, Ident};
use gossamer_lex::Span;
use gossamer_types::{IntTy, Ty, TyKind};

use crate::tree::{
    HirArrayExpr, HirBlock, HirExpr, HirExprKind, HirLiteral, HirPat, HirPatKind, HirStmt,
    HirStmtKind,
};

use super::Lowerer;

impl Lowerer<'_> {
    /// The lowered call on a `Shared` of a value wider than a word, or `None`
    /// for any other expression.
    pub(super) fn lower_shared_payload(&mut self, expr: &AstExpr) -> Option<HirExpr> {
        let span = expr.span;
        match &expr.kind {
            AstExprKind::Call { callee, args } if args.len() == 1 => {
                let AstExprKind::Path(path) = &callee.kind else {
                    return None;
                };
                let names: Vec<&str> = path
                    .segments
                    .iter()
                    .map(|segment| segment.name.name.as_str())
                    .collect();
                if !matches!(names.as_slice(), [.., "Shared", "new"]) {
                    return None;
                }
                let ty = self.ty_of(expr.id);
                let guarded = self.boxed_shared_payload(ty)?;
                let value = self.lower_expr(&args[0]);
                let boxed = self.shared_boxed(value, guarded, span);
                Some(self.shared_leaf("__gos_shared_box_new", vec![boxed], ty, span))
            }
            AstExprKind::MethodCall {
                receiver,
                name,
                args,
                ..
            } => {
                let receiver_ty = self.ty_of(receiver.id);
                let guarded = self.boxed_shared_payload(receiver_ty)?;
                let ty = self.ty_of(expr.id);
                match (name.name.as_str(), args.as_slice()) {
                    ("get", []) => {
                        let shared = self.lower_expr(receiver);
                        let vec_ty = self.tcx.intern(TyKind::Vec(guarded));
                        let boxed =
                            self.shared_leaf("__gos_shared_box_get", vec![shared], vec_ty, span);
                        Some(self.shared_first(boxed, guarded, span))
                    }
                    ("set", [value]) => {
                        let shared = self.lower_expr(receiver);
                        let value = self.lower_expr(value);
                        let boxed = self.shared_boxed(value, guarded, span);
                        let unit = self.tcx.unit();
                        Some(self.shared_leaf(
                            "__gos_shared_box_set",
                            vec![shared, boxed],
                            unit,
                            span,
                        ))
                    }
                    ("update", [f]) => {
                        Some(self.shared_locked_call(receiver, f, guarded, ty, true))
                    }
                    ("with", [f]) => Some(self.shared_locked_call(receiver, f, guarded, ty, false)),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// The guarded type of a `Shared` the boxed leaves carry: any type but an
    /// integer of at most 64 bits, which is the slot's own word.
    fn boxed_shared_payload(&mut self, ty: Ty) -> Option<Ty> {
        let mut ty = ty;
        while let Some(TyKind::Ref { inner, .. }) = self.tcx.kind(ty) {
            ty = *inner;
        }
        let Some(TyKind::Adt { def, substs }) = self.tcx.kind(ty) else {
            return None;
        };
        if self.tcx.def_name(*def) != Some("sync::Shared") {
            return None;
        }
        let guarded = *substs.types().first()?;
        match self.tcx.kind(guarded)? {
            TyKind::Int(width) if !matches!(width, IntTy::I128 | IntTy::U128) => None,
            TyKind::Var(_) | TyKind::Error => None,
            _ => Some(guarded),
        }
    }

    /// `s.update(f)` (`store`) or `s.with(f)`: the lock is taken, `f` runs on
    /// the value, and the lock is given back - with what `f` answered stored,
    /// for an update - on the normal path, or by the `defer` when `f` panics.
    fn shared_locked_call(
        &mut self,
        receiver: &AstExpr,
        f: &AstExpr,
        guarded: Ty,
        ty: Ty,
        store: bool,
    ) -> HirExpr {
        let span = receiver.span;
        let id = self.fresh().0;
        let handle = format!("__shared_handle_{id}");
        let callback = format!("__shared_callback_{id}");
        let held = format!("__shared_held_{id}");
        let current = format!("__shared_current_{id}");
        let answer = format!("__shared_answer_{id}");
        let bool_ty = self.tcx.bool_ty();
        let unit = self.tcx.unit();
        let vec_ty = self.tcx.intern(TyKind::Vec(guarded));
        let receiver_ty = self.ty_of(receiver.id);
        let callback_ty = self.ty_of(f.id);

        let mut stmts = Vec::new();
        let shared = self.lower_expr(receiver);
        stmts.push(self.shared_let(&handle, false, shared, span));
        let callback_value = self.lower_expr(f);
        stmts.push(self.shared_let(&callback, false, callback_value, span));
        let still_held = self.shared_bool(true, span);
        stmts.push(self.shared_let(&held, true, still_held, span));

        // Given back here, storing nothing, when `f` panics.
        let unlock = {
            let shared = self.conv_path(&handle, receiver_ty, span);
            self.shared_leaf("__gos_shared_box_unlock", vec![shared], unit, span)
        };
        let unlock_stmt = self.shared_expr_stmt(unlock, span);
        let unlock_block = self.shared_block(vec![unlock_stmt], None, unit, span);
        let condition = self.conv_path(&held, bool_ty, span);
        let release = HirExpr {
            id: self.fresh(),
            span,
            ty: unit,
            kind: HirExprKind::If {
                condition: Box::new(condition),
                then_branch: Box::new(unlock_block),
                else_branch: None,
            },
        };
        stmts.push(HirStmt {
            id: self.fresh(),
            span,
            kind: HirStmtKind::Defer(release),
        });

        let locked = {
            let shared = self.conv_path(&handle, receiver_ty, span);
            self.shared_leaf("__gos_shared_box_lock", vec![shared], vec_ty, span)
        };
        stmts.push(self.shared_let(&current, false, locked, span));
        let value = {
            let boxed = self.conv_path(&current, vec_ty, span);
            self.shared_first(boxed, guarded, span)
        };
        let called = HirExpr {
            id: self.fresh(),
            span,
            ty,
            kind: HirExprKind::Call {
                callee: Box::new(self.conv_path(&callback, callback_ty, span)),
                args: vec![value],
            },
        };
        stmts.push(self.shared_let(&answer, false, called, span));

        let unlocking = {
            let shared = self.conv_path(&handle, receiver_ty, span);
            if store {
                let next = self.conv_path(&answer, ty, span);
                let boxed = self.shared_boxed(next, guarded, span);
                self.shared_leaf(
                    "__gos_shared_box_store_unlock",
                    vec![shared, boxed],
                    unit,
                    span,
                )
            } else {
                self.shared_leaf("__gos_shared_box_unlock", vec![shared], unit, span)
            }
        };
        stmts.push(self.shared_expr_stmt(unlocking, span));
        let not_held = {
            let place = self.conv_path(&held, bool_ty, span);
            let no = self.shared_bool(false, span);
            HirExpr {
                id: self.fresh(),
                span,
                ty: unit,
                kind: HirExprKind::Assign {
                    place: Box::new(place),
                    value: Box::new(no),
                },
            }
        };
        stmts.push(self.shared_expr_stmt(not_held, span));
        let tail = self.conv_path(&answer, ty, span);
        self.shared_block(stmts, Some(tail), ty, span)
    }

    /// The runtime leaf `leaf(args)`, answering `ty`.
    fn shared_leaf(&mut self, leaf: &str, args: Vec<HirExpr>, ty: Ty, span: Span) -> HirExpr {
        HirExpr {
            id: self.fresh(),
            span,
            ty,
            kind: HirExprKind::Call {
                callee: Box::new(self.conv_path_of(&[leaf], span)),
                args,
            },
        }
    }

    /// `#[value]`, the one-element vector a value wider than a word is
    /// boxed in.
    fn shared_boxed(&mut self, value: HirExpr, guarded: Ty, span: Span) -> HirExpr {
        HirExpr {
            id: self.fresh(),
            span,
            ty: self.tcx.intern(TyKind::Vec(guarded)),
            kind: HirExprKind::Array(HirArrayExpr::List(vec![value])),
        }
    }

    /// `boxed[0]`, the value a one-element vector holds.
    fn shared_first(&mut self, boxed: HirExpr, guarded: Ty, span: Span) -> HirExpr {
        let index_ty = self.tcx.int_ty(IntTy::I64);
        let index = HirExpr {
            id: self.fresh(),
            span,
            ty: index_ty,
            kind: HirExprKind::Literal(HirLiteral::Int("0".to_string())),
        };
        HirExpr {
            id: self.fresh(),
            span,
            ty: guarded,
            kind: HirExprKind::Index {
                base: Box::new(boxed),
                index: Box::new(index),
            },
        }
    }

    fn shared_bool(&mut self, value: bool, span: Span) -> HirExpr {
        HirExpr {
            id: self.fresh(),
            span,
            ty: self.tcx.bool_ty(),
            kind: HirExprKind::Literal(HirLiteral::Bool(value)),
        }
    }

    fn shared_let(&mut self, name: &str, mutable: bool, value: HirExpr, span: Span) -> HirStmt {
        let ty = value.ty;
        HirStmt {
            id: self.fresh(),
            span,
            kind: HirStmtKind::Let {
                pattern: HirPat {
                    id: self.fresh(),
                    span,
                    ty,
                    kind: HirPatKind::Binding {
                        name: Ident::new(name),
                        mutable,
                    },
                },
                ty,
                init: Some(value),
            },
        }
    }

    fn shared_expr_stmt(&mut self, expr: HirExpr, span: Span) -> HirStmt {
        HirStmt {
            id: self.fresh(),
            span,
            kind: HirStmtKind::Expr {
                expr,
                has_semi: true,
            },
        }
    }

    fn shared_block(
        &mut self,
        stmts: Vec<HirStmt>,
        tail: Option<HirExpr>,
        ty: Ty,
        span: Span,
    ) -> HirExpr {
        HirExpr {
            id: self.fresh(),
            span,
            ty,
            kind: HirExprKind::Block(HirBlock {
                id: self.fresh(),
                span,
                stmts,
                tail: tail.map(Box::new),
                ty,
                is_comptime: false,
            }),
        }
    }
}
