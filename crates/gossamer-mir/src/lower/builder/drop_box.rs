//! The box a `Frozen<T>` value, and an `impl Drop` type's record, is shared
//! through.
//!
//! The box is a counted node whose payload is the record, laid out as a local
//! of the record type is: the value itself when it is a struct or a tuple, and
//! a one-element tuple of it otherwise. Copies take a share of the node; the
//! last release frees it and the record's counted fields with it. A field is
//! read, and a drop type's field written, where it lies in the node, through a
//! reference to the record, so every copy reads the one record.

use gossamer_hir::{HirExpr, HirExprKind, HirLiteral};
use gossamer_lex::Span;
use gossamer_types::{Mutbl, Ty, TyKind};

use crate::ir::{ConstValue, Local, Operand, Place, Projection, Rvalue, Terminator};

use super::Builder;

impl Builder<'_> {
    /// Whether `joined` names one of the drop-box intrinsics the drop-type
    /// rewrite emits.
    pub(crate) fn is_drop_box_call(joined: &str) -> bool {
        matches!(
            joined,
            "__gos_drop_box_new"
                | "__gos_drop_get"
                | "__gos_drop_peek"
                | "__gos_drop_take"
                | "__gos_drop_set"
        )
    }

    /// Lowers a drop-box intrinsic (see [`Self::is_drop_box_call`]). A read
    /// names a path of fields as pairs of a position and a name; an empty path
    /// reads the whole value.
    pub(crate) fn lower_drop_box_call(
        &mut self,
        joined: &str,
        args: &[HirExpr],
        result_ty: Ty,
        span: Span,
    ) -> Option<Local> {
        match (joined, args) {
            ("__gos_drop_box_new", [value]) => {
                self.lower_drop_box_new(value, None, result_ty, span)
            }
            ("__gos_drop_box_new", [value, glue]) => {
                let HirExprKind::Literal(HirLiteral::String(glue)) = &glue.kind else {
                    return None;
                };
                self.lower_drop_box_new(value, Some(glue), result_ty, span)
            }
            ("__gos_drop_get", [boxed, path @ ..]) => {
                self.lower_drop_read(boxed, path, result_ty, span, true)
            }
            ("__gos_drop_peek", [boxed, path @ ..]) => {
                self.lower_drop_read(boxed, path, result_ty, span, false)
            }
            ("__gos_drop_take", [boxed, index]) => {
                self.lower_drop_take(boxed, index, result_ty, span)
            }
            ("__gos_drop_set", [boxed, index, value]) => {
                self.lower_drop_set(boxed, index, value, span)
            }
            _ => None,
        }
    }

    /// The record a box holding a value of `payload` keeps: the value itself
    /// when it is a struct or a tuple, and a one-element tuple of it otherwise,
    /// which the answer's flag says.
    fn box_record_ty(&mut self, payload: Ty) -> (Ty, bool) {
        if self.inline_aggregate_field_tys(payload).is_some() {
            (payload, false)
        } else {
            (self.tcx.intern(TyKind::Tuple(vec![payload])), true)
        }
    }

    /// A counted node holding a copy of `record`, with a share of each of its
    /// counted fields, which the node's last release gives back. `glue` names
    /// the function that runs an `impl Drop` type's `drop` over the box when
    /// its last share goes; a `Frozen` box has none.
    fn lower_drop_box_new(
        &mut self,
        value: &HirExpr,
        glue: Option<&str>,
        box_ty: Ty,
        span: Span,
    ) -> Option<Local> {
        let value_local = self.lower_expr(value)?;
        let (record_ty, wrapped) = self.box_record_ty(self.locals[value_local.0 as usize].ty);
        let record_local = if wrapped {
            let record = self.fresh(record_ty);
            self.emit_assign(
                Place::local(record),
                Rvalue::Aggregate {
                    kind: crate::ir::AggregateKind::Tuple,
                    operands: vec![Operand::Copy(Place::local(value_local))],
                },
                span,
            );
            record
        } else {
            value_local
        };
        let size = i128::from(self.type_slot_bytes(record_ty));
        let meta = self
            .ensure_aggr_struct_meta(record_ty)
            .unwrap_or_else(|| self.childless_box_meta());
        let glue_arg = match glue {
            Some(glue) => {
                let addr_ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
                let addr = self.fresh(addr_ty);
                self.emit_assign(
                    Place::local(addr),
                    Rvalue::CallIntrinsic {
                        name: "gos_fn_addr",
                        args: vec![Operand::Const(ConstValue::Str(glue.to_string()))],
                    },
                    span,
                );
                Operand::Copy(Place::local(addr))
            }
            None => Operand::Const(ConstValue::Int(0)),
        };
        let meta = match glue {
            Some(glue) => self.drop_type_box_meta(&meta, glue),
            None => meta,
        };
        let dest = self.fresh(box_ty);
        let next = self.new_block(span);
        self.terminate(Terminator::Call {
            callee: Operand::Const(ConstValue::Str("gos_rt_drop_box_new".to_string())),
            args: vec![
                Operand::Const(ConstValue::Int(size)),
                Operand::Const(ConstValue::Str(meta)),
                Operand::Copy(Place::local(record_local)),
                glue_arg,
            ],
            destination: Place::local(dest),
            target: Some(next),
        });
        self.set_current(next);
        // The node is this body's alone, so a binding takes it as it is.
        self.fresh_results.insert(dest);
        Some(dest)
    }

    /// The meta of the boxes of the `impl Drop` type whose drop glue is `glue`:
    /// the layout `record_meta` names, under a symbol of the type's own. The
    /// runtime finds a box's glue by its meta, so no two types share one.
    fn drop_type_box_meta(&mut self, record_meta: &str, glue: &str) -> String {
        let symbol = format!("gos_rc_meta_dropbox_{glue}_box");
        if self.tcx.rc_meta(&symbol).is_none()
            && let Some(blob) = self.tcx.rc_meta(record_meta).map(<[i64]>::to_vec)
        {
            self.tcx.register_rc_meta(symbol.clone(), blob);
        }
        symbol
    }

    /// The meta of a box whose record holds no counted field.
    fn childless_box_meta(&mut self) -> String {
        let symbol = "gos_rc_meta_dropbox_childless".to_string();
        if self.tcx.rc_meta(&symbol).is_none() {
            self.tcx.register_rc_meta(
                symbol.clone(),
                vec![
                    gossamer_abi::rc::RC_KIND_STRUCT | gossamer_abi::rc::RC_KIND_ACYCLIC,
                    1,
                    0,
                    0,
                ],
            );
        }
        symbol
    }

    /// A reference to the record the box `boxed` holds, and whether the
    /// record wraps a value that is not a struct or a tuple.
    fn drop_box_record(&mut self, boxed: &HirExpr, span: Span) -> Option<(Local, bool)> {
        let box_local = self.lower_value_through_mut_slot(boxed)?;
        let box_ty = self.peel_ref_ty(self.locals[box_local.0 as usize].ty);
        let payload = match self.tcx.kind_of(box_ty) {
            TyKind::Adt { substs, .. } => substs.types().first().copied()?,
            _ => return None,
        };
        let (record_ty, wrapped) = self.box_record_ty(payload);
        let record_ref_ty = self.tcx.intern(TyKind::Ref {
            mutability: Mutbl::Mut,
            inner: record_ty,
        });
        let record = self.fresh(record_ref_ty);
        self.emit_assign(
            Place::local(record),
            Rvalue::Use(Operand::Copy(Place::local(box_local))),
            span,
        );
        Some((record, wrapped))
    }

    /// The literal integer `index` holds.
    fn drop_box_index(index: &HirExpr) -> Option<u32> {
        match &index.kind {
            HirExprKind::Literal(HirLiteral::Int(text)) => text.parse().ok(),
            _ => None,
        }
    }

    /// The value at `path` (pairs of a position and a name) in the boxed
    /// record: a value of its own when `owned`, read in place otherwise.
    fn lower_drop_read(
        &mut self,
        boxed: &HirExpr,
        path: &[HirExpr],
        value_ty: Ty,
        span: Span,
        owned: bool,
    ) -> Option<Local> {
        let (record, wrapped) = self.drop_box_record(boxed, span)?;
        let mut place = Place::local(record);
        if wrapped {
            place.projection.push(Projection::Field(0));
        }
        for step in path.chunks(2) {
            place
                .projection
                .push(Projection::Field(Self::drop_box_index(step.first()?)?));
        }
        let value = if place.projection.is_empty() {
            self.whole_record(&place, value_ty, span, owned)?
        } else if owned {
            self.owned_copy_of_place(place, value_ty, span)
        } else {
            let value = self.fresh(value_ty);
            self.emit_assign(Place::local(value), Rvalue::Use(Operand::Copy(place)), span);
            value
        };
        if owned {
            self.fresh_results.insert(value);
        } else {
            // A peek reads the record where it lies: the box holds what the
            // words name for as long as the read is used.
            self.lent_slots.push(value);
        }
        Some(value)
    }

    /// The whole struct or tuple a reference to a record names, built a field
    /// at a time: each field a copy of its own when `owned`.
    fn whole_record(&mut self, record: &Place, ty: Ty, span: Span, owned: bool) -> Option<Local> {
        let field_tys = self.inline_aggregate_field_tys(ty)?;
        let operands = field_tys
            .into_iter()
            .enumerate()
            .map(|(index, field_ty)| {
                let mut field = record.clone();
                field
                    .projection
                    .push(Projection::Field(u32::try_from(index).unwrap_or(0)));
                let local = if owned {
                    self.owned_copy_of_place(field, field_ty, span)
                } else {
                    let local = self.fresh(field_ty);
                    self.emit_assign(Place::local(local), Rvalue::Use(Operand::Copy(field)), span);
                    self.lent_slots.push(local);
                    local
                };
                Operand::Copy(Place::local(local))
            })
            .collect();
        let _ = self.ensure_aggr_copy_meta(ty);
        let whole = self.fresh(ty);
        self.emit_assign(
            Place::local(whole),
            Rvalue::Aggregate {
                kind: crate::ir::AggregateKind::Tuple,
                operands,
            },
            span,
        );
        Some(whole)
    }

    /// Field `index` of a drop type's record, taken for a write that stores
    /// it back: the field as it lies.
    fn lower_drop_take(
        &mut self,
        boxed: &HirExpr,
        index: &HirExpr,
        field_ty: Ty,
        span: Span,
    ) -> Option<Local> {
        let index = Self::drop_box_index(index)?;
        let (record, _) = self.drop_box_record(boxed, span)?;
        let mut place = Place::local(record);
        place.projection.push(Projection::Field(index));
        let field = self.fresh(field_ty);
        self.emit_assign(Place::local(field), Rvalue::Use(Operand::Copy(place)), span);
        // The binding takes the field as it is, and stores it back.
        self.fresh_results.insert(field);
        Some(field)
    }

    /// Replaces field `index` of the boxed record with `value`.
    fn lower_drop_set(
        &mut self,
        boxed: &HirExpr,
        index: &HirExpr,
        value: &HirExpr,
        span: Span,
    ) -> Option<Local> {
        let index = Self::drop_box_index(index)?;
        let value = self.lower_expr(value)?;
        let (record, _) = self.drop_box_record(boxed, span)?;
        let mut place = Place::local(record);
        place.projection.push(Projection::Field(index));
        self.emit_assign(place, Rvalue::Use(Operand::Copy(Place::local(value))), span);
        // A box other goroutines hold counts its fields atomically, so what
        // was just stored into it is marked shared, as a value sent to another
        // goroutine is.
        let unit = self.tcx.unit();
        let marked = self.fresh(unit);
        self.emit_assign(
            Place::local(marked),
            Rvalue::CallIntrinsic {
                name: "gos_rt_rc_share_fields_if_shared",
                args: vec![Operand::Copy(Place::local(record))],
            },
            span,
        );
        let out = self.fresh(unit);
        self.emit_assign(
            Place::local(out),
            Rvalue::Use(Operand::Const(ConstValue::Unit)),
            span,
        );
        Some(out)
    }
}
