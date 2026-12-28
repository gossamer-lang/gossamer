//! Lowering `&mut` borrows whose uses name the element or entry they lie in:
//! the variable of a `for` loop over `&mut xs`, and a reference to a place
//! below a map entry.

use gossamer_ast::{
    Expr as AstExpr, ExprKind as AstExprKind, Pattern as AstPat, Stmt as AstStmt,
    StmtKind as AstStmtKind, UnaryOp,
};
use gossamer_lex::Span;
use gossamer_types::{IntTy, Mutbl, Ty, TyKind};

use crate::tree::{
    HirBlock, HirExpr, HirExprKind, HirLiteral, HirMatchArm, HirPat, HirPatKind, HirStmt,
    HirStmtKind, HirUnaryOp,
};

use super::Lowerer;

impl Lowerer<'_> {
    /// Opens the map entry `place` lies in for the rest of the enclosing
    /// block, answering the statements that open it and the place inside it.
    /// The entry's value is stored back by a `defer`, so every way out of the
    /// block keeps what was written. `None` when no map entry is on the path.
    pub(super) fn lend_entry_place(
        &mut self,
        place: &AstExpr,
        span: Span,
    ) -> Option<(Vec<HirStmt>, HirExpr)> {
        let (entry, map, key, steps) = self.split_map_place(place)?;
        let value_ty = self.ty_of(entry.id);
        let tag = self.fresh().0;
        let key_name = format!("__gos_lent_key_{tag}");
        let slot_name = format!("__gos_lent_{tag}");
        let (mut stmts, map_place) = match self.lend_entry_place(map, span) {
            Some(outer) => outer,
            None => (Vec::new(), self.lower_expr(map)),
        };
        let key = self.lower_expr(key);
        let key_ty = key.ty;
        stmts.push(self.entry_let_stmt(span, &key_name, key_ty, false, key));
        let read_key = self.entry_path(span, &key_name, key_ty);
        let value = self.map_index_read(map_place.clone(), read_key, value_ty, span);
        stmts.push(self.entry_let_stmt(span, &slot_name, value_ty, true, value));
        let stored_key = self.entry_path(span, &key_name, key_ty);
        let stored = self.entry_path(span, &slot_name, value_ty);
        let unit = self.unit();
        let store = self.method_call(map_place, "insert", vec![stored_key, stored], unit, span);
        stmts.push(HirStmt {
            id: self.fresh(),
            span,
            kind: HirStmtKind::Defer(store),
        });
        let slot = self.entry_path(span, &slot_name, value_ty);
        let target = self.project_place_steps(slot, &steps, &mut stmts, span);
        Some((stmts, target))
    }

    /// `&mut place` with the map entry `place` lies in lent for the enclosing
    /// block, when `expr` is one.
    pub(super) fn lend_entry_reference(
        &mut self,
        expr: &AstExpr,
    ) -> Option<(Vec<HirStmt>, HirExpr)> {
        let AstExprKind::Unary {
            op: UnaryOp::RefMut,
            operand,
        } = &expr.kind
        else {
            return None;
        };
        let (stmts, target) = self.lend_entry_place(operand, expr.span)?;
        let ty = self.ty_of(expr.id);
        Some((stmts, self.reference_to(target, ty, expr.span)))
    }

    /// `let r = &mut m[k]`, or a place below the entry: the entry is lent for
    /// the rest of the block, and the binding names the place inside it.
    pub(super) fn lower_entry_reference_let(&mut self, stmt: &AstStmt) -> Option<Vec<HirStmt>> {
        let AstStmtKind::Let {
            pattern,
            init: Some(init),
            ..
        } = &stmt.kind
        else {
            return None;
        };
        let (mut stmts, reference) = self.lend_entry_reference(init)?;
        let ty = reference.ty;
        let pattern = self.lower_pat_with_ty(pattern, ty);
        stmts.push(HirStmt {
            id: self.fresh(),
            span: stmt.span,
            kind: HirStmtKind::Let {
                pattern,
                ty,
                init: Some(reference),
            },
        });
        Some(stmts)
    }

    /// Lowers `for pattern in &mut xs`, over a sequence, as a walk of its
    /// indexes whose body borrows `xs[i]`: each use of the loop's binding is
    /// then the element's own place, as it is under `let x = &mut xs[i]`.
    pub(super) fn lower_for_mut_elements(
        &mut self,
        pattern: &AstPat,
        iter: &AstExpr,
        body: &AstExpr,
        label: Option<String>,
        span: Span,
    ) -> Option<HirExprKind> {
        let iter_ty = self.ty_of(iter.id);
        let TyKind::Ref {
            mutability: Mutbl::Mut,
            inner,
        } = *self.tcx.kind_of(iter_ty)
        else {
            return None;
        };
        let elem_ty = match self.tcx.kind_of(inner) {
            TyKind::Vec(elem) | TyKind::Slice(elem) | TyKind::Array { elem, .. } => *elem,
            _ => return None,
        };
        let (mut stmts, source) = self.lend_loop_source(iter, iter_ty, span);
        let index_ty = self.tcx.int_ty(IntTy::I64);
        let tag = self.fresh().0;
        let index_name = format!("__gos_for_index_{tag}");
        let length = self.method_call(source.clone(), "len", Vec::new(), index_ty, span);
        let start = HirExpr {
            id: self.fresh(),
            span,
            ty: index_ty,
            kind: HirExprKind::Literal(HirLiteral::Int("0".to_string())),
        };
        let range_ty = self.tcx.intern(TyKind::Range(index_ty));
        let range = HirExpr {
            id: self.fresh(),
            span,
            ty: range_ty,
            kind: HirExprKind::Range {
                start: Some(Box::new(start)),
                end: Some(Box::new(length)),
                inclusive: false,
            },
        };
        let index_pat = HirPat {
            id: self.fresh(),
            span,
            ty: index_ty,
            kind: HirPatKind::Binding {
                name: gossamer_ast::Ident::new(index_name.clone()),
                mutable: false,
            },
        };
        let index = self.entry_path(span, &index_name, index_ty);
        let element = HirExpr {
            id: self.fresh(),
            span,
            ty: elem_ty,
            kind: HirExprKind::Index {
                base: Box::new(source),
                index: Box::new(index),
            },
        };
        let pat = self.lower_pat(pattern);
        let written = self.lower_discarded(body);
        let mut binds = Vec::new();
        let turn = self.bind_lent_element(pat, element, written, &mut binds, span);
        let turn = self.prefixed(binds, turn, span);
        let walk = self.lower_for_range(index_pat, range, turn, label, span);
        if stmts.is_empty() {
            return Some(walk);
        }
        let unit = self.unit();
        stmts.push(HirStmt {
            id: self.fresh(),
            span,
            kind: HirStmtKind::Expr {
                expr: HirExpr {
                    id: self.fresh(),
                    span,
                    ty: unit,
                    kind: walk,
                },
                has_semi: true,
            },
        });
        Some(HirExprKind::Block(HirBlock {
            id: self.fresh(),
            span,
            stmts,
            tail: None,
            ty: unit,
            is_comptime: false,
        }))
    }

    /// The sequence a `for` over `&mut` walks, as a place its body can index,
    /// and the statements that evaluate it once.
    fn lend_loop_source(
        &mut self,
        iter: &AstExpr,
        iter_ty: Ty,
        span: Span,
    ) -> (Vec<HirStmt>, HirExpr) {
        let lent = self.lend_entry_reference(iter);
        let (mut stmts, reference) = match lent {
            Some((stmts, reference)) => (stmts, reference),
            None => (Vec::new(), self.lower_expr(iter)),
        };
        match reference.kind {
            HirExprKind::Path { .. } => (stmts, reference),
            HirExprKind::Unary {
                op: HirUnaryOp::RefMut,
                operand,
            } if matches!(operand.kind, HirExprKind::Path { .. }) => (stmts, *operand),
            _ => {
                let name = format!("__gos_for_lent_{}", self.fresh().0);
                stmts.push(self.entry_let_stmt(span, &name, iter_ty, false, reference));
                (stmts, self.entry_path(span, &name, iter_ty))
            }
        }
    }

    /// Binds the names of `pattern` to `element` and the parts of it they
    /// name, appending each binding to `binds`, and answers `body` under them.
    /// A name the checker gave a reference borrows its part; any other reads
    /// it.
    fn bind_lent_element(
        &mut self,
        pattern: HirPat,
        element: HirExpr,
        body: HirExpr,
        binds: &mut Vec<HirStmt>,
        span: Span,
    ) -> HirExpr {
        let (ty, part_ty) = (pattern.ty, element.ty);
        match pattern.kind {
            HirPatKind::Wildcard => body,
            HirPatKind::Binding { .. } => {
                let borrows = matches!(self.tcx.kind_of(ty), TyKind::Ref { .. })
                    && !matches!(self.tcx.kind_of(part_ty), TyKind::Ref { .. });
                let init = if borrows {
                    self.reference_to(element, ty, span)
                } else {
                    element
                };
                binds.push(HirStmt {
                    id: self.fresh(),
                    span,
                    kind: HirStmtKind::Let {
                        pattern,
                        ty,
                        init: Some(init),
                    },
                });
                body
            }
            HirPatKind::Tuple(parts) if self.tuple_part_tys(part_ty).len() == parts.len() => {
                let part_tys = self.tuple_part_tys(part_ty);
                let mut body = body;
                for (index, (part, ty)) in parts.into_iter().zip(part_tys).enumerate() {
                    let place = HirExpr {
                        id: self.fresh(),
                        span,
                        ty,
                        kind: HirExprKind::TupleIndex {
                            receiver: Box::new(element.clone()),
                            index: u32::try_from(index).unwrap_or(u32::MAX),
                        },
                    };
                    body = self.bind_lent_element(part, place, body, binds, span);
                }
                body
            }
            kind => {
                let reference_ty = self.tcx.intern(TyKind::Ref {
                    mutability: Mutbl::Mut,
                    inner: part_ty,
                });
                let scrutinee = self.reference_to(element, reference_ty, span);
                HirExpr {
                    id: self.fresh(),
                    span,
                    ty: body.ty,
                    kind: HirExprKind::Match {
                        scrutinee: Box::new(scrutinee),
                        arms: vec![HirMatchArm {
                            pattern: HirPat { kind, ..pattern },
                            guard: None,
                            body,
                        }],
                    },
                }
            }
        }
    }

    /// The part types of a tuple, or none for any other type.
    fn tuple_part_tys(&self, ty: Ty) -> Vec<Ty> {
        match self.tcx.kind_of(ty) {
            TyKind::Tuple(parts) => parts.clone(),
            _ => Vec::new(),
        }
    }

    /// `&mut place`, of reference type `ty`.
    fn reference_to(&mut self, place: HirExpr, ty: Ty, span: Span) -> HirExpr {
        HirExpr {
            id: self.fresh(),
            span,
            ty,
            kind: HirExprKind::Unary {
                op: HirUnaryOp::RefMut,
                operand: Box::new(place),
            },
        }
    }
}
