//! Whole-vector `Simd` operations.
//!
//! A vector is the fixed array it is laid out as, one 64-bit word a lane. An
//! operation reads each operand as one vector of words, narrows it to the
//! lane's own width, and widens its result back to words, so every other
//! read of the array sees the lanes a loop over them would have written.
#![forbid(unsafe_code)]
use super::*;
use std::fmt::Write as _;

use crate::BuildError;
use gossamer_mir::{Operand, Place};
use gossamer_types::{ArrayLen, IntTy, Ty, TyKind};

/// The lanes of one vector: how many, and what each one is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Lanes {
    count: usize,
    /// The width of a lane in bits; 1 for a boolean.
    bits: u32,
    signed: bool,
}

impl Lanes {
    /// The LLVM vector type of the lanes at their own width.
    fn ty(self) -> String {
        format!("<{} x i{}>", self.count, self.bits)
    }

    /// The LLVM vector type of the words the lanes are stored in.
    fn words(self) -> String {
        format!("<{} x i64>", self.count)
    }

    /// The vector constant holding `value` in every lane.
    fn splat(self, value: u32) -> String {
        let lane = format!("i{} {value}", self.bits);
        format!("<{}>", vec![lane; self.count].join(", "))
    }
}

impl Lowerer<'_> {
    /// `dest = op(args)` for the whole-vector intrinsic `gos_simd_<op>`.
    pub(crate) fn lower_whole_vector_op(
        &mut self,
        op: &str,
        args: &[Operand],
        dest: &Place,
    ) -> Result<(), BuildError> {
        let mut values = Vec::with_capacity(args.len());
        for arg in args {
            values.push(self.load_lanes(arg)?);
        }
        let (result, lanes) = match (op, values.as_slice()) {
            ("add" | "sub" | "mul" | "and" | "or" | "xor", [(a, lanes), (b, _)]) => {
                let out = self.fresh();
                let ty = lanes.ty();
                writeln!(self.out, "  {out} = {op} {ty} {a}, {b}").unwrap();
                (out, *lanes)
            }
            ("shl" | "shr", [(a, lanes), (b, _)]) => {
                // A lane shift takes its count modulo the lane width.
                let count = self.fresh();
                let out = self.fresh();
                let ty = lanes.ty();
                let mask = lanes.splat(lanes.bits - 1);
                let shift = match (op, lanes.signed) {
                    ("shl", _) => "shl",
                    (_, true) => "ashr",
                    (_, false) => "lshr",
                };
                writeln!(self.out, "  {count} = and {ty} {b}, {mask}").unwrap();
                writeln!(self.out, "  {out} = {shift} {ty} {a}, {count}").unwrap();
                (out, *lanes)
            }
            ("eq" | "ne" | "lt" | "le" | "gt" | "ge", [(a, lanes), (b, _)]) => {
                let out = self.fresh();
                let ty = lanes.ty();
                let order = if lanes.signed { "s" } else { "u" };
                let predicate = match op {
                    "eq" | "ne" => op.to_string(),
                    _ => format!("{order}{op}"),
                };
                writeln!(self.out, "  {out} = icmp {predicate} {ty} {a}, {b}").unwrap();
                let mask = Lanes {
                    count: lanes.count,
                    bits: 1,
                    signed: false,
                };
                (out, mask)
            }
            ("select", [(mask, mask_lanes), (a, lanes), (b, _)]) if mask_lanes.bits == 1 => {
                let out = self.fresh();
                let (mask_ty, ty) = (mask_lanes.ty(), lanes.ty());
                writeln!(
                    self.out,
                    "  {out} = select {mask_ty} {mask}, {ty} {a}, {ty} {b}"
                )
                .unwrap();
                (out, *lanes)
            }
            _ => {
                return Err(BuildError::InternalLoweringBug(
                    "whole-vector intrinsic with unexpected operands",
                ));
            }
        };
        let words = if lanes.bits == 64 {
            result
        } else {
            let wide = self.fresh();
            let extend = if lanes.signed { "sext" } else { "zext" };
            let (from, to) = (lanes.ty(), lanes.words());
            writeln!(self.out, "  {wide} = {extend} {from} {result} to {to}").unwrap();
            wide
        };
        let address = self.lower_place_address(dest);
        let to = lanes.words();
        writeln!(
            self.out,
            "  store {to} {words}, ptr {address}, align 8{TBAA_DATA}"
        )
        .unwrap();
        Ok(())
    }

    /// The lanes of the vector `operand` holds, read at their own width.
    fn load_lanes(&mut self, operand: &Operand) -> Result<(String, Lanes), BuildError> {
        let Operand::Copy(place) = operand else {
            return Err(BuildError::InternalLoweringBug(
                "whole-vector operand that is not a place",
            ));
        };
        let Some(lanes) = self.lanes_of(self.operand_ty(operand)) else {
            return Err(BuildError::InternalLoweringBug(
                "whole-vector operand that is not a vector of word lanes",
            ));
        };
        let address = self.lower_place_address(place);
        let words = self.fresh();
        let from = lanes.words();
        writeln!(
            self.out,
            "  {words} = load {from}, ptr {address}, align 8{TBAA_DATA}"
        )
        .unwrap();
        if lanes.bits == 64 {
            return Ok((words, lanes));
        }
        let narrow = self.fresh();
        let to = lanes.ty();
        writeln!(self.out, "  {narrow} = trunc {from} {words} to {to}").unwrap();
        Ok((narrow, lanes))
    }

    /// The lanes a `Simd` or fixed-array type of booleans or integers holds.
    fn lanes_of(&self, ty: Ty) -> Option<Lanes> {
        let (elem, len) = match self.tcx.kind(ty)? {
            TyKind::Array { elem, len } => (*elem, *len),
            TyKind::Simd { elem, lanes, .. } => (*elem, *lanes),
            _ => return None,
        };
        let ArrayLen::Concrete(count) = len else {
            return None;
        };
        let (bits, signed) = match self.tcx.kind(elem)? {
            TyKind::Bool => (1, false),
            TyKind::Int(IntTy::I8) => (8, true),
            TyKind::Int(IntTy::U8) => (8, false),
            TyKind::Int(IntTy::I16) => (16, true),
            TyKind::Int(IntTy::U16) => (16, false),
            TyKind::Int(IntTy::I32) => (32, true),
            TyKind::Int(IntTy::U32) => (32, false),
            TyKind::Int(IntTy::I64 | IntTy::Isize) => (64, true),
            TyKind::Int(IntTy::U64 | IntTy::Usize) => (64, false),
            _ => return None,
        };
        Some(Lanes {
            count,
            bits,
            signed,
        })
    }
}
