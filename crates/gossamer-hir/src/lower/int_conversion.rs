//! Checked conversions between numeric types: `as` and integer `try_into`.
//!
//! A plain `as` whose operand may not fit its target tests the operand first
//! and panics with `cast overflow` when it does not, so a value never changes
//! silently; `as%` keeps the low bits of an integer and saturates a float.
//! The test is written here, in HIR, so every tier runs the same one, and
//! only where the checker cannot show the operand fits.
//!
//! `v.try_into()` from one integer type to another answers `Ok(v as T)` when
//! `v` fits `T` and an error naming `T` when it does not. The range test is
//! written in the source type, against the target's bounds wherever they
//! fall inside the source's, so every tier runs the same comparison and
//! nothing widens past 64 bits.

use gossamer_ast::{Expr as AstExpr, Ident};
use gossamer_lex::Span;
use gossamer_types::{CastCheck, GenericArg, IntTy, Ty, TyKind};

use crate::tree::{
    HirBinaryOp, HirBlock, HirExpr, HirExprKind, HirLiteral, HirPat, HirPatKind, HirStmt,
    HirStmtKind, HirUnaryOp,
};

use super::Lowerer;

/// The binding the converted value is read from.
const SOURCE: &str = "__try_into_source";

/// The shape of a sequence-to-array `try_into`: the source's type, the
/// array's element and type, its length, and where it is written.
struct SeqArray {
    source_ty: Ty,
    elem: Ty,
    array_ty: Ty,
    n: usize,
    span: Span,
}

/// The bindings a sequence-to-array `try_into` reads its source from, builds
/// its array in, and walks the elements with.
const SEQ_SOURCE: &str = "__try_into_seq";
const SEQ_OUT: &str = "__try_into_array";
const SEQ_INDEX: &str = "__try_into_index";

/// The bit width of an integer type; pointer-sized types are 64 bits on
/// every target the toolchain builds.
pub(crate) const fn int_bits(ty: IntTy) -> u32 {
    match ty {
        IntTy::I8 | IntTy::U8 => 8,
        IntTy::I16 | IntTy::U16 => 16,
        IntTy::I32 | IntTy::U32 => 32,
        IntTy::I64 | IntTy::U64 | IntTy::Isize | IntTy::Usize => 64,
        IntTy::I128 | IntTy::U128 => 128,
    }
}

/// The least and greatest values of `ty`, as magnitudes with a sign for the
/// least.
const fn int_bounds(ty: IntTy) -> (bool, u128, u128) {
    let bits = int_bits(ty);
    if ty.is_signed() {
        (true, 1 << (bits - 1), (1 << (bits - 1)) - 1)
    } else {
        (false, 0, u128::MAX >> (128 - bits))
    }
}

/// The binding a checked cast reads its operand from.
const CAST_SOURCE: &str = "__cast_source";

/// The binding a wide sequence index is read from.
const INDEX_SOURCE: &str = "__index_source";

impl Lowerer<'_> {
    /// Lowers `value as T`, with the range test the checker says it needs.
    /// `e as T` on a fieldless enum: `match e { V0 => 0, V1 => 1, .. }`,
    /// each arm the variant's discriminant as a `T`. The checker admitted the
    /// cast only where every discriminant fits `T`.
    fn enum_position_cast(
        &mut self,
        value: &HirExpr,
        target: Ty,
        span: Span,
    ) -> Option<HirExprKind> {
        if !matches!(self.tcx.kind_of(target), gossamer_types::TyKind::Int(_)) {
            return None;
        }
        let variants = self.tcx.enum_cast_variants(value.ty)?;
        let arms = variants
            .into_iter()
            .map(|(name, discriminant)| crate::HirMatchArm {
                pattern: HirPat {
                    id: self.fresh(),
                    span,
                    ty: value.ty,
                    kind: HirPatKind::Variant {
                        name: Ident::new(&name),
                        fields: Vec::new(),
                    },
                },
                guard: None,
                body: self.discriminant_literal(discriminant, target, span),
            })
            .collect();
        Some(HirExprKind::Match {
            scrutinee: Box::new(value.clone()),
            arms,
        })
    }

    /// `value` as an integer literal of type `ty`, negated when below zero.
    fn discriminant_literal(&mut self, value: i128, ty: Ty, span: Span) -> HirExpr {
        let literal = HirExpr {
            id: self.fresh(),
            span,
            ty,
            kind: HirExprKind::Literal(HirLiteral::Int(value.unsigned_abs().to_string())),
        };
        if value >= 0 {
            return literal;
        }
        HirExpr {
            id: self.fresh(),
            span,
            ty,
            kind: HirExprKind::Unary {
                op: crate::HirUnaryOp::Neg,
                operand: Box::new(literal),
            },
        }
    }

    pub(super) fn lower_cast(
        &mut self,
        cast: &AstExpr,
        value: &AstExpr,
        target_node: gossamer_ast::NodeId,
    ) -> HirExprKind {
        let target = self.ty_of(target_node);
        let lowered = self.lower_expr(value);
        if let Some(kind) = self.enum_position_cast(&lowered, target, cast.span) {
            return kind;
        }
        let Some(check) = gossamer_types::cast_check(cast, self.table, self.tcx) else {
            return HirExprKind::Cast {
                value: Box::new(lowered),
                ty: target,
            };
        };
        let span = cast.span;
        let source_ty = lowered.ty;
        let Some(fits) = self.cast_fits(check, source_ty, span) else {
            return HirExprKind::Cast {
                value: Box::new(lowered),
                ty: target,
            };
        };
        let guard = self.cast_overflow_guard(fits, source_ty, target, span);
        let bind = self.conv_let(CAST_SOURCE, lowered, span);
        let converted = HirExpr {
            id: self.fresh(),
            span,
            ty: target,
            kind: HirExprKind::Cast {
                value: Box::new(self.conv_path(CAST_SOURCE, source_ty, span)),
                ty: target,
            },
        };
        HirExprKind::Block(HirBlock {
            id: self.fresh(),
            span,
            stmts: vec![bind, guard],
            tail: Some(Box::new(converted)),
            ty: target,
            is_comptime: false,
        })
    }

    /// The test a value of `source_ty` read from the cast's source binding
    /// passes when `check` holds, or `None` when it tests nothing.
    fn cast_fits(&mut self, check: CastCheck, source_ty: Ty, span: Span) -> Option<HirExpr> {
        self.fits_test(check, CAST_SOURCE, source_ty, span)
    }

    /// The test a value of `source_ty` read from the binding `source` passes
    /// when `check` holds, or `None` when it tests nothing.
    fn fits_test(
        &mut self,
        check: CastCheck,
        source: &'static str,
        source_ty: Ty,
        span: Span,
    ) -> Option<HirExpr> {
        let read = |this: &mut Self| this.conv_path(source, source_ty, span);
        let mut tests = Vec::new();
        match check {
            CastCheck::Int { least, greatest } => {
                for (bound, op) in [(least, HirBinaryOp::Ge), (greatest, HirBinaryOp::Le)] {
                    if let Some(bound) = bound {
                        let bound =
                            self.conv_int_literal(bound < 0, bound.unsigned_abs(), source_ty, span);
                        let lhs = read(self);
                        tests.push(self.conv_compare(op, lhs, bound, span));
                    }
                }
            }
            CastCheck::Float {
                least,
                least_inclusive,
                past,
            } => {
                let bound = self.conv_float_literal(least, source_ty, span);
                let lhs = read(self);
                let op = if least_inclusive {
                    HirBinaryOp::Ge
                } else {
                    HirBinaryOp::Gt
                };
                tests.push(self.conv_compare(op, lhs, bound, span));
                let bound = self.conv_float_literal(past, source_ty, span);
                let lhs = read(self);
                tests.push(self.conv_compare(HirBinaryOp::Lt, lhs, bound, span));
            }
            CastCheck::Char { greatest } => {
                let bound = HirExpr {
                    id: self.fresh(),
                    span,
                    ty: source_ty,
                    kind: HirExprKind::Literal(HirLiteral::Char(
                        char::from_u32(greatest).unwrap_or('\0'),
                    )),
                };
                let lhs = read(self);
                tests.push(self.conv_compare(HirBinaryOp::Le, lhs, bound, span));
            }
        }
        self.conv_all(tests, span)
    }

    /// `if !fits { panic("cast overflow: {value} does not fit T") }`.
    fn cast_overflow_guard(
        &mut self,
        fits: HirExpr,
        source_ty: Ty,
        target: Ty,
        span: Span,
    ) -> HirStmt {
        let string_ty = self.tcx.string_ty();
        let lead = self.conv_text("cast overflow: ".to_string(), span);
        let shown = self.conv_path(CAST_SOURCE, source_ty, span);
        let rendered = self.builtin_call("__debug", vec![shown], string_ty, span);
        let target_name = gossamer_types::render_ty(self.tcx, target);
        let tail = self.conv_text(format!(" does not fit {target_name}"), span);
        let message = self.builtin_call("__concat", vec![lead, rendered, tail], string_ty, span);
        self.panic_unless(fits, message, span)
    }

    /// `if !fits { panic(message) }`.
    fn panic_unless(&mut self, fits: HirExpr, message: HirExpr, span: Span) -> HirStmt {
        let unit = self.tcx.unit();
        let bool_ty = self.tcx.bool_ty();
        let never = self.tcx.never();
        let does_not_fit = HirExpr {
            id: self.fresh(),
            span,
            ty: bool_ty,
            kind: HirExprKind::Unary {
                op: HirUnaryOp::Not,
                operand: Box::new(fits),
            },
        };
        let panic = self.builtin_call("panic", vec![message], never, span);
        let raise = HirExpr {
            id: self.fresh(),
            span,
            ty: unit,
            kind: HirExprKind::Block(HirBlock {
                id: self.fresh(),
                span,
                stmts: vec![HirStmt {
                    id: self.fresh(),
                    span,
                    kind: HirStmtKind::Expr {
                        expr: panic,
                        has_semi: true,
                    },
                }],
                tail: None,
                ty: unit,
                is_comptime: false,
            }),
        };
        HirStmt {
            id: self.fresh(),
            span,
            kind: HirStmtKind::Expr {
                expr: HirExpr {
                    id: self.fresh(),
                    span,
                    ty: unit,
                    kind: HirExprKind::If {
                        condition: Box::new(does_not_fit),
                        then_branch: Box::new(raise),
                        else_branch: None,
                    },
                },
                has_semi: true,
            },
        }
    }

    /// `x.abs()` on an integer: `x` when it is not negative
    /// and `-x` when it is, with the overflow panic for the type's least
    /// value, whose magnitude the type cannot hold. `None` for a float, and
    /// for an `abs` the program declares.
    pub(super) fn lower_integer_abs(&mut self, expr: &AstExpr) -> Option<HirExpr> {
        let span = expr.span;
        let gossamer_ast::ExprKind::MethodCall {
            receiver: operand,
            name,
            args,
            ..
        } = &expr.kind
        else {
            return None;
        };
        if name.name != "abs" || !args.is_empty() || self.table.method_owner(expr.id).is_some() {
            return None;
        }
        let mut ty = self.ty_of(operand.id);
        let mut references = 0;
        while let TyKind::Ref { inner, .. } = *self.tcx.kind_of(ty) {
            ty = inner;
            references += 1;
        }
        let TyKind::Int(int) = *self.tcx.kind_of(ty) else {
            return None;
        };
        let mut value = self.lower_expr(operand);
        for _ in 0..references {
            value = HirExpr {
                id: self.fresh(),
                span,
                ty,
                kind: HirExprKind::Unary {
                    op: HirUnaryOp::Deref,
                    operand: Box::new(value),
                },
            };
        }
        if !int.is_signed() {
            return Some(value);
        }
        let name = format!("__gos_abs_{}", self.fresh().0);
        let bind = self.conv_let(&name, value, span);
        let (_, least, _) = int_bounds(int);
        let least = self.conv_int_literal(true, least, ty, span);
        let zero = self.conv_int_literal(false, 0, ty, span);
        let read = self.conv_path(&name, ty, span);
        let fits = self.conv_compare(HirBinaryOp::Ne, read, least, span);
        let message = self.conv_text(
            "attempt to take an absolute value with overflow".to_string(),
            span,
        );
        let check = self.panic_unless(fits, message, span);
        let read = self.conv_path(&name, ty, span);
        let negated = HirExpr {
            id: self.fresh(),
            span,
            ty,
            kind: HirExprKind::Unary {
                op: HirUnaryOp::Neg,
                operand: Box::new(read),
            },
        };
        let negated = self.prefixed(vec![check], negated, span);
        let read = self.conv_path(&name, ty, span);
        let negative = self.conv_compare(HirBinaryOp::Lt, read, zero, span);
        let read = self.conv_path(&name, ty, span);
        let magnitude = HirExpr {
            id: self.fresh(),
            span,
            ty,
            kind: HirExprKind::If {
                condition: Box::new(negative),
                then_branch: Box::new(negated),
                else_branch: Some(Box::new(read)),
            },
        };
        Some(self.prefixed(vec![bind], magnitude, span))
    }

    /// The index `index` of a sequence, array, slice, or string, as every tier
    /// reads it.
    ///
    /// An index of a type that holds values past `i64` (`u64`, `usize`,
    /// `i128`, `u128`) is tested against the `i64` range in its own type and
    /// converted only when it fits: no sequence is that long, so a value past
    /// the range panics naming the value as written, where a conversion would
    /// wrap it onto an index in range. An index of any narrower integer type
    /// reaches every tier as it is.
    pub(super) fn lower_sequence_index(&mut self, index: &AstExpr) -> HirExpr {
        let lowered = self.lower_expr(index);
        let index_ty = lowered.ty;
        let i64_least = Some(i128::from(i64::MIN));
        let i64_greatest = Some(i128::from(i64::MAX));
        let check = match self.tcx.kind(index_ty) {
            Some(TyKind::Int(IntTy::U64 | IntTy::Usize | IntTy::U128)) => CastCheck::Int {
                least: None,
                greatest: i64_greatest,
            },
            Some(TyKind::Int(IntTy::I128)) => CastCheck::Int {
                least: i64_least,
                greatest: i64_greatest,
            },
            _ => return lowered,
        };
        let span = index.span;
        let Some(fits) = self.fits_test(check, INDEX_SOURCE, index_ty, span) else {
            return lowered;
        };
        let string_ty = self.tcx.string_ty();
        let lead = self.conv_text("index out of bounds: the index is ".to_string(), span);
        let shown = self.conv_path(INDEX_SOURCE, index_ty, span);
        let rendered = self.builtin_call("__debug", vec![shown], string_ty, span);
        let tail = self.conv_text(
            ", past the greatest length a sequence can have".to_string(),
            span,
        );
        let message = self.builtin_call("__concat", vec![lead, rendered, tail], string_ty, span);
        let guard = self.panic_unless(fits, message, span);
        let bind = self.conv_let(INDEX_SOURCE, lowered, span);
        let i64_ty = self.tcx.int_ty(IntTy::I64);
        let converted = HirExpr {
            id: self.fresh(),
            span,
            ty: i64_ty,
            kind: HirExprKind::Cast {
                value: Box::new(self.conv_path(INDEX_SOURCE, index_ty, span)),
                ty: i64_ty,
            },
        };
        HirExpr {
            id: self.fresh(),
            span,
            ty: i64_ty,
            kind: HirExprKind::Block(HirBlock {
                id: self.fresh(),
                span,
                stmts: vec![bind, guard],
                tail: Some(Box::new(converted)),
                ty: i64_ty,
                is_comptime: false,
            }),
        }
    }

    /// The conjunction of `tests`, or `None` when there are none.
    fn conv_all(&mut self, mut tests: Vec<HirExpr>, span: Span) -> Option<HirExpr> {
        let first = tests.pop()?;
        Some(tests.into_iter().fold(first, |acc, test| {
            self.conv_compare(HirBinaryOp::And, test, acc, span)
        }))
    }

    pub(super) fn conv_text(&mut self, text: String, span: Span) -> HirExpr {
        HirExpr {
            id: self.fresh(),
            span,
            ty: self.tcx.string_ty(),
            kind: HirExprKind::Literal(HirLiteral::String(text)),
        }
    }

    /// `let name = value`.
    pub(super) fn conv_let(&mut self, name: &str, value: HirExpr, span: Span) -> HirStmt {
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
                        mutable: false,
                    },
                },
                ty,
                init: Some(value),
            },
        }
    }

    /// The float `value` as a literal of the float type `ty`.
    fn conv_float_literal(&mut self, value: f64, ty: Ty, span: Span) -> HirExpr {
        let literal = HirExpr {
            id: self.fresh(),
            span,
            ty,
            kind: HirExprKind::Literal(HirLiteral::Float(format!("{:?}", value.abs()))),
        };
        if value >= 0.0 {
            return literal;
        }
        HirExpr {
            id: self.fresh(),
            span,
            ty,
            kind: HirExprKind::Unary {
                op: HirUnaryOp::Neg,
                operand: Box::new(literal),
            },
        }
    }

    /// Lowers `receiver.try_into()` whose receiver and target are both
    /// integers to its range check, or `None` for any other conversion.
    pub(super) fn lower_int_try_into(
        &mut self,
        receiver: &AstExpr,
        call: &AstExpr,
    ) -> Option<HirExprKind> {
        let result_ty = self.ty_of(call.id);
        let TyKind::Adt { substs, .. } = self.tcx.kind(result_ty)?.clone() else {
            return None;
        };
        let [GenericArg::Type(ok_ty), GenericArg::Type(err_ty)] = substs.as_slice() else {
            return None;
        };
        let (ok_ty, err_ty) = (*ok_ty, *err_ty);
        let Some(TyKind::Int(target)) = self.tcx.kind(ok_ty).cloned() else {
            return None;
        };
        let source_value = self.lower_expr(receiver);
        let source_ty = source_value.ty;
        let span = call.span;
        let read = |this: &mut Self| this.conv_path(SOURCE, source_ty, span);
        let mut tests = Vec::new();
        let source = match self.tcx.kind(source_ty).cloned() {
            Some(TyKind::Int(source)) => source,
            // A float converts where `as` would not panic: a finite value
            // whose truncation the target holds.
            Some(TyKind::Float(float)) => {
                let check = gossamer_types::float_to_int_check(float, target);
                tests.extend(self.fits_test(check, SOURCE, source_ty, span));
                return Some(self.try_into_answer(
                    (source_value, source_ty),
                    (result_ty, ok_ty, err_ty),
                    target,
                    tests,
                    span,
                ));
            }
            _ => return None,
        };

        let (source_signed, source_least, source_greatest) = int_bounds(source);
        let (target_signed, target_least, target_greatest) = int_bounds(target);
        if source_signed {
            if !target_signed || target_least < source_least {
                let bound = self.conv_int_literal(target_signed, target_least, source_ty, span);
                let lhs = read(self);
                tests.push(self.conv_compare(HirBinaryOp::Ge, lhs, bound, span));
            }
        }
        if target_greatest < source_greatest {
            let bound = self.conv_int_literal(false, target_greatest, source_ty, span);
            let lhs = read(self);
            tests.push(self.conv_compare(HirBinaryOp::Le, lhs, bound, span));
        }

        Some(self.try_into_answer(
            (source_value, source_ty),
            (result_ty, ok_ty, err_ty),
            target,
            tests,
            span,
        ))
    }

    /// Lowers `seq.try_into()` from a sequence to a fixed array `[T; N]`:
    ///
    /// ```text
    /// { let src = seq;
    ///   if src.len() == N {
    ///       let mut out = [src[0]; N]; let mut i = 1;
    ///       while i < N { out[i] = src[i]; i += 1 }
    ///       Ok(out)
    ///   } else { Err(errors::Error::from(..)) } }
    /// ```
    ///
    /// `None` for any other conversion.
    pub(super) fn lower_sequence_try_into(
        &mut self,
        receiver: &AstExpr,
        call: &AstExpr,
    ) -> Option<HirExprKind> {
        let result_ty = self.ty_of(call.id);
        let TyKind::Adt { substs, .. } = self.tcx.kind(result_ty)?.clone() else {
            return None;
        };
        let [GenericArg::Type(ok_ty), GenericArg::Type(err_ty)] = substs.as_slice() else {
            return None;
        };
        let (ok_ty, err_ty) = (*ok_ty, *err_ty);
        let Some(TyKind::Array { elem, len }) = self.tcx.kind(ok_ty).cloned() else {
            return None;
        };
        let n = len.concrete()?;
        let source_value = self.lower_expr(receiver);
        let source_ty = source_value.ty;
        let mut seq_ty = source_ty;
        while let Some(TyKind::Ref { inner, .. }) = self.tcx.kind(seq_ty) {
            seq_ty = *inner;
        }
        if !matches!(
            self.tcx.kind(seq_ty),
            Some(TyKind::Vec(_) | TyKind::Slice(_) | TyKind::Array { .. })
        ) {
            return None;
        }
        let span = call.span;
        let seq = SeqArray {
            source_ty,
            elem,
            array_ty: ok_ty,
            n,
            span,
        };
        let i64_ty = self.tcx.int_ty(IntTy::I64);
        let len_call = self.seq_len(&seq);
        let want = self.conv_int_literal(false, n as u128, i64_ty, span);
        let fits = self.conv_compare(HirBinaryOp::Eq, len_call, want, span);
        let (built, out) = self.seq_array_copy(&seq);
        let ok = self.conv_variant_call("Ok", result_ty, out, span);
        let then = HirExpr {
            id: self.fresh(),
            span,
            ty: result_ty,
            kind: HirExprKind::Block(HirBlock {
                id: self.fresh(),
                span,
                stmts: built,
                tail: Some(Box::new(ok)),
                ty: result_ty,
                is_comptime: false,
            }),
        };
        let error = self.seq_length_error(&seq, err_ty);
        let err = self.conv_variant_call("Err", result_ty, error, span);
        let answer = HirExpr {
            id: self.fresh(),
            span,
            ty: result_ty,
            kind: HirExprKind::If {
                condition: Box::new(fits),
                then_branch: Box::new(then),
                else_branch: Some(Box::new(err)),
            },
        };
        let bind = self.conv_let(SEQ_SOURCE, source_value, span);
        Some(HirExprKind::Block(HirBlock {
            id: self.fresh(),
            span,
            stmts: vec![bind],
            tail: Some(Box::new(answer)),
            ty: result_ty,
            is_comptime: false,
        }))
    }

    /// `src.len()` on the bound source of a sequence-to-array conversion.
    fn seq_len(&mut self, seq: &SeqArray) -> HirExpr {
        let i64_ty = self.tcx.int_ty(IntTy::I64);
        HirExpr {
            id: self.fresh(),
            span: seq.span,
            ty: i64_ty,
            kind: HirExprKind::MethodCall {
                receiver: Box::new(self.conv_path(SEQ_SOURCE, seq.source_ty, seq.span)),
                name: Ident::new("len"),
                args: Vec::new(),
                owner: None,
                bound_trait: None,
            },
        }
    }

    /// `base[index]` read or written as an element of a sequence-to-array
    /// conversion.
    fn seq_elem(&mut self, base: &str, base_ty: Ty, index: HirExpr, seq: &SeqArray) -> HirExpr {
        HirExpr {
            id: self.fresh(),
            span: seq.span,
            ty: seq.elem,
            kind: HirExprKind::Index {
                base: Box::new(self.conv_path(base, base_ty, seq.span)),
                index: Box::new(index),
            },
        }
    }

    /// The statements that build the array from the bound source, and the
    /// array they leave: `let mut out = [src[0]; N]; let mut i = 1;
    /// while i < N { out[i] = src[i]; i += 1 }`, or `[]` for `N == 0`.
    fn seq_array_copy(&mut self, seq: &SeqArray) -> (Vec<HirStmt>, HirExpr) {
        let span = seq.span;
        let i64_ty = self.tcx.int_ty(IntTy::I64);
        let unit_ty = self.tcx.unit();
        if seq.n == 0 {
            let empty = HirExpr {
                id: self.fresh(),
                span,
                ty: seq.array_ty,
                kind: HirExprKind::Array(crate::tree::HirArrayExpr::List(Vec::new())),
            };
            return (Vec::new(), empty);
        }
        let n = seq.n as u128;
        let zero = self.conv_int_literal(false, 0, i64_ty, span);
        let first = self.seq_elem(SEQ_SOURCE, seq.source_ty, zero, seq);
        let count = self.conv_int_literal(false, n, i64_ty, span);
        let repeat = HirExpr {
            id: self.fresh(),
            span,
            ty: seq.array_ty,
            kind: HirExprKind::Array(crate::tree::HirArrayExpr::Repeat {
                value: Box::new(first),
                count: Box::new(count),
            }),
        };
        let mut built = vec![self.conv_let_mut(SEQ_OUT, repeat, span)];
        let one = self.conv_int_literal(false, 1, i64_ty, span);
        built.push(self.conv_let_mut(SEQ_INDEX, one, span));
        let at = self.conv_path(SEQ_INDEX, i64_ty, span);
        let read = self.seq_elem(SEQ_SOURCE, seq.source_ty, at, seq);
        let at = self.conv_path(SEQ_INDEX, i64_ty, span);
        let place = self.seq_elem(SEQ_OUT, seq.array_ty, at, seq);
        let copy = self.conv_assign(place, read, span);
        let at = self.conv_path(SEQ_INDEX, i64_ty, span);
        let one = self.conv_int_literal(false, 1, i64_ty, span);
        let next = HirExpr {
            id: self.fresh(),
            span,
            ty: i64_ty,
            kind: HirExprKind::Binary {
                op: HirBinaryOp::Add,
                lhs: Box::new(at),
                rhs: Box::new(one),
            },
        };
        let place = self.conv_path(SEQ_INDEX, i64_ty, span);
        let advance = self.conv_assign(place, next, span);
        let at = self.conv_path(SEQ_INDEX, i64_ty, span);
        let bound = self.conv_int_literal(false, n, i64_ty, span);
        let more = self.conv_compare(HirBinaryOp::Lt, at, bound, span);
        let body = HirExpr {
            id: self.fresh(),
            span,
            ty: unit_ty,
            kind: HirExprKind::Block(HirBlock {
                id: self.fresh(),
                span,
                stmts: vec![copy, advance],
                tail: None,
                ty: unit_ty,
                is_comptime: false,
            }),
        };
        let walk = HirExpr {
            id: self.fresh(),
            span,
            ty: unit_ty,
            kind: HirExprKind::While {
                condition: Box::new(more),
                body: Box::new(body),
                label: None,
            },
        };
        built.push(HirStmt {
            id: self.fresh(),
            span,
            kind: HirStmtKind::Expr {
                expr: walk,
                has_semi: true,
            },
        });
        let out = self.conv_path(SEQ_OUT, seq.array_ty, span);
        (built, out)
    }

    /// The error a sequence-to-array conversion answers when the lengths
    /// differ, naming both.
    fn seq_length_error(&mut self, seq: &SeqArray, err_ty: Ty) -> HirExpr {
        let span = seq.span;
        let string_ty = self.tcx.string_ty();
        let lead = self.conv_text(format!("expected {} elements, found ", seq.n), span);
        let len = self.seq_len(seq);
        let shown = self.builtin_call("__debug", vec![len], string_ty, span);
        let message = self.builtin_call("__concat", vec![lead, shown], string_ty, span);
        HirExpr {
            id: self.fresh(),
            span,
            ty: err_ty,
            kind: HirExprKind::Call {
                callee: Box::new(self.conv_path_of(&["errors", "Error", "from"], span)),
                args: vec![message],
            },
        }
    }

    /// `let mut name = value`.
    pub(super) fn conv_let_mut(&mut self, name: &str, value: HirExpr, span: Span) -> HirStmt {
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
                        mutable: true,
                    },
                },
                ty,
                init: Some(value),
            },
        }
    }

    /// `place = value;`.
    fn conv_assign(&mut self, place: HirExpr, value: HirExpr, span: Span) -> HirStmt {
        let unit_ty = self.tcx.unit();
        HirStmt {
            id: self.fresh(),
            span,
            kind: HirStmtKind::Expr {
                expr: HirExpr {
                    id: self.fresh(),
                    span,
                    ty: unit_ty,
                    kind: HirExprKind::Assign {
                        place: Box::new(place),
                        value: Box::new(value),
                    },
                },
                has_semi: true,
            },
        }
    }

    /// `Ok(source as T)` when every one of `tests` holds, and otherwise an
    /// error naming `target`, over the source bound once.
    fn try_into_answer(
        &mut self,
        (source_value, source_ty): (HirExpr, Ty),
        (result_ty, ok_ty, err_ty): (Ty, Ty, Ty),
        target: IntTy,
        tests: Vec<HirExpr>,
        span: Span,
    ) -> HirExprKind {
        let read = |this: &mut Self| this.conv_path(SOURCE, source_ty, span);
        let cast = HirExpr {
            id: self.fresh(),
            span,
            ty: ok_ty,
            kind: HirExprKind::Cast {
                value: Box::new(read(self)),
                ty: ok_ty,
            },
        };
        let ok = self.conv_variant_call("Ok", result_ty, cast, span);
        let answer = if let Some(condition) = self.conv_all(tests, span) {
            let message =
                self.conv_text(format!("value out of range for {}", target.as_str()), span);
            let error = HirExpr {
                id: self.fresh(),
                span,
                ty: err_ty,
                kind: HirExprKind::Call {
                    callee: Box::new(self.conv_path_of(&["errors", "Error", "from"], span)),
                    args: vec![message],
                },
            };
            let err = self.conv_variant_call("Err", result_ty, error, span);
            HirExpr {
                id: self.fresh(),
                span,
                ty: result_ty,
                kind: HirExprKind::If {
                    condition: Box::new(condition),
                    then_branch: Box::new(ok),
                    else_branch: Some(Box::new(err)),
                },
            }
        } else {
            ok
        };
        let bind = self.conv_let(SOURCE, source_value, span);
        HirExprKind::Block(HirBlock {
            id: self.fresh(),
            span,
            stmts: vec![bind],
            tail: Some(Box::new(answer)),
            ty: result_ty,
            is_comptime: false,
        })
    }

    pub(super) fn conv_path(&mut self, name: &str, ty: Ty, span: Span) -> HirExpr {
        HirExpr {
            id: self.fresh(),
            span,
            ty,
            kind: HirExprKind::Path {
                segments: vec![Ident::new(name)],
                def: None,
            },
        }
    }

    pub(super) fn conv_path_of(&mut self, segments: &[&str], span: Span) -> HirExpr {
        HirExpr {
            id: self.fresh(),
            span,
            ty: self.error_ty(),
            kind: HirExprKind::Path {
                segments: segments.iter().map(|s| Ident::new(*s)).collect(),
                def: None,
            },
        }
    }

    /// The integer `magnitude` (negated when `negative`) as a literal of
    /// `ty`.
    pub(super) fn conv_int_literal(
        &mut self,
        negative: bool,
        magnitude: u128,
        ty: Ty,
        span: Span,
    ) -> HirExpr {
        let literal = HirExpr {
            id: self.fresh(),
            span,
            ty,
            kind: HirExprKind::Literal(HirLiteral::Int(magnitude.to_string())),
        };
        if !negative {
            return literal;
        }
        HirExpr {
            id: self.fresh(),
            span,
            ty,
            kind: HirExprKind::Unary {
                op: HirUnaryOp::Neg,
                operand: Box::new(literal),
            },
        }
    }

    pub(super) fn conv_compare(
        &mut self,
        op: HirBinaryOp,
        lhs: HirExpr,
        rhs: HirExpr,
        span: Span,
    ) -> HirExpr {
        HirExpr {
            id: self.fresh(),
            span,
            ty: self.tcx.bool_ty(),
            kind: HirExprKind::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            },
        }
    }

    fn conv_variant_call(
        &mut self,
        variant: &str,
        ty: Ty,
        payload: HirExpr,
        span: Span,
    ) -> HirExpr {
        HirExpr {
            id: self.fresh(),
            span,
            ty,
            kind: HirExprKind::Call {
                callee: Box::new(HirExpr {
                    id: self.fresh(),
                    span,
                    ty,
                    kind: HirExprKind::Path {
                        segments: vec![Ident::new(variant)],
                        def: None,
                    },
                }),
                args: vec![payload],
            },
        }
    }
}
