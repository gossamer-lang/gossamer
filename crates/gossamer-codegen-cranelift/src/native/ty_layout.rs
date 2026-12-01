#![allow(
    unused_imports,
    dead_code,
    unreachable_pub,
    missing_docs,
    clippy::wildcard_imports,
    clippy::too_many_lines,
    clippy::too_many_arguments,
    clippy::similar_names,
    clippy::many_single_char_names,
    clippy::items_after_statements,
    clippy::cast_lossless,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::doc_markdown,
    clippy::option_if_let_else,
    clippy::match_same_arms,
    clippy::if_not_else,
    clippy::single_match_else,
    clippy::needless_pass_by_value,
    clippy::manual_let_else,
    clippy::redundant_else,
    clippy::collapsible_if,
    clippy::collapsible_else_if,
    clippy::map_unwrap_or,
    clippy::struct_excessive_bools,
    clippy::module_name_repetitions,
    clippy::unnecessary_wraps,
    clippy::large_enum_variant,
    clippy::if_same_then_else,
    clippy::single_match,
    clippy::useless_conversion,
    clippy::needless_borrows_for_generic_args,
    clippy::let_and_return,
    clippy::needless_collect,
    clippy::elidable_lifetime_names,
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::must_use_candidate,
    clippy::missing_const_for_fn,
    clippy::needless_range_loop,
    clippy::cognitive_complexity,
    clippy::unused_io_amount,
    clippy::ptr_arg,
    clippy::ptr_as_ptr,
    clippy::redundant_closure,
    clippy::redundant_closure_for_method_calls,
    clippy::semicolon_if_nothing_returned,
    clippy::single_call_fn,
    clippy::unused_self,
    clippy::range_plus_one,
    clippy::missing_safety_doc,
    clippy::not_unsafe_ptr_arg_deref,
    clippy::cast_ptr_alignment,
    clippy::manual_assert,
    clippy::manual_string_new,
    clippy::match_bool,
    clippy::nonminimal_bool,
    clippy::redundant_pattern_matching,
    clippy::useless_let_if_seq
)]
//! Real Cranelift-backed native codegen.
//! Lowers a slice of MIR [`Body`]s into a `cranelift-object` module
//! and serialises the result as ELF (or the host's equivalent object
//! format). Supported today:
//! - `fn main() -> i64` with integer arithmetic (`+`, `-`, `*`, `/`,
//!   `%`, `&`, `|`, `^`, `<<`, `>>`, unary `-`, `!`),
//! - integer constants,
//! - direct calls between lowered functions,
//! - `return` of an `i64`.
//!
//! A C-ABI shim `main(argc, argv) -> i32` is emitted automatically:
//! it calls the Gossamer `main` and truncates the `i64` result into
//! the process exit code, so the object file links through a
//! standard `cc` invocation.
//! Aggregates (tuples/arrays/structs), strings, closures, and
//! anything that needs a GC heap are not yet lowered - those
//! constructs fall back to [`crate::emit::emit_module`] for
//! inspection.

// Allow patterns the Cranelift lowering deliberately uses:
//   - `similar_names` fires on `print_str`/`print_i64`/etc.
//     intrinsic-name shadowing within the same arm. The
//     parallel naming makes the dispatch table readable.
//   - `many_single_char_names` fires on hot inner-loop locals
//     (`a`, `b`, `n`, `m`, `k`) where longer names would
//     overflow the 100-col limit.
//   - `items_after_statements` flags inline `extern "C"` decls
//     localised to the one helper that uses them. Hoisting them
//     to module scope spreads the FFI surface; localised wins.
//   - `too_many_lines` / `cognitive_complexity` fire on the
//     intrinsic-dispatch arm and the `lower_intrinsic_call`
//     match. Splitting either hides the one-arm-per-symbol
//     structure that makes the table grep-able.
//   - `unnecessary_wraps` flags helpers whose `Result` exists
//     so call sites can still `?` them once a future lowering
//     can fail.
//   - `if_chain_can_be_rewritten_with_match` would flatten
//     short `if let Some(x) = .. else if let Some(y) = ..`
//     chains into match-on-tuple-of-options that's strictly
//     uglier here.
//   - `doc_markdown` flags identifiers like `i64`, `f64`,
//     etc. in plain-prose docs. Backticking every numeric
//     type name in every comment is noise.
//   - `manual_debug_impl` flags `JitModule`'s `Debug` impl
//     (which deliberately omits the JIT module pointer to keep
//     debug output stable across runs).
#![forbid(unsafe_code)]
#![allow(clippy::comparison_chain)]

use std::collections::HashMap;

use std::collections::HashSet;

use anyhow::{Result, anyhow, bail};
use cranelift_codegen::ir::{
    AbiParam, ExtFuncData, Function, GlobalValueData, InstBuilder, MemFlagsData, Signature,
    StackSlotData, StackSlotKind, UserExternalName, UserFuncName, condcodes::IntCC,
    immediates::Imm64, types,
};
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::{Context, ir};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_module::{DataDescription, DataId, FuncId, Linkage, Module, ModuleDeclarations};
use cranelift_object::{ObjectBuilder, ObjectModule};
use gossamer_mir::{
    BinOp, Body, ConstValue, Local, Operand, Place, Projection, Rvalue, StatementKind, Terminator,
    UnOp,
};
use gossamer_types::{FloatTy, IntTy, Ty, TyCtxt, TyKind};
use rayon::prelude::*;

use super::*;

use super::*;

pub(super) fn stride_slots_from_ty(tcx: &TyCtxt, ty: Ty) -> Option<u32> {
    let mut cur = ty;
    loop {
        match tcx.kind_of(cur).clone() {
            TyKind::Ref { inner, .. } => cur = inner,
            TyKind::Array { elem, .. }
            | TyKind::Slice(elem)
            | TyKind::Vec(elem)
            | TyKind::Iterator(elem) => {
                return Some(type_slot_count(tcx, elem));
            }
            _ => return None,
        }
    }
}

/// True when `ty` is the by-value two-word `[disc, payload]` carrier -
/// `Option<T>` (sentinel `u32::MAX - 1`) or `Result<T, E>` (`u32::MAX`).
/// Carriers travel as i128 SSA values, not as address-backed aggregates:
/// a projected read of a carrier field loads the packed 16 bytes, and an
/// aggregate store of a carrier operand splits and stores its halves.
pub(super) fn is_carrier_ty(tcx: &TyCtxt, ty: Ty) -> bool {
    matches!(
        tcx.kind_of(ty),
        TyKind::Adt { def, .. } if def.local == u32::MAX || def.local == u32::MAX - 1
    )
}

/// True when `ty` is a by-value aggregate one word wide that a payload slot
/// holds inline: its local names the address of that word, while an enum node
/// or a raw heap slot stores the word itself, as the LLVM tier does.
pub(super) fn inline_word_aggregate(tcx: &TyCtxt, ty: Ty) -> bool {
    let aggregate = match tcx.kind_of(ty) {
        TyKind::Tuple(_) | TyKind::Array { .. } => true,
        TyKind::Adt { def, .. } => tcx.struct_field_tys(*def).is_some(),
        _ => false,
    };
    aggregate
        && !tcx.is_rc_managed(ty)
        && !is_inline_two_word_ty(tcx, ty)
        && type_slot_count(tcx, ty) == 1
        && boxed_payload_slots(tcx, ty).is_none()
}

/// Slot count of an enum variant payload the constructor heap-boxes, or
/// `None` when the payload is held in the node's own word.
///
/// A multi-slot aggregate does not fit one word; a single-slot one is boxed
/// only when its word is a counted handle the node has to own a share of.
pub(super) fn boxed_payload_slots(tcx: &TyCtxt, ty: Ty) -> Option<u32> {
    let aggregate = match tcx.kind_of(ty) {
        TyKind::Tuple(_) | TyKind::Array { .. } => true,
        TyKind::Adt { def, .. } => tcx.struct_field_tys(*def).is_some(),
        _ => false,
    };
    if !aggregate {
        return None;
    }
    let slots = type_slot_count(tcx, ty);
    (slots > 1 || tcx.is_boxed_enum_payload(ty)).then_some(slots)
}

/// Whether a value of `ty` holds no words (an empty struct or tuple): its
/// storage keeps the one slot [`type_slot_count`] gives it, but a carrier
/// boxes nothing for it, so there is nothing to copy out of one.
pub(super) fn type_is_zero_sized(tcx: &TyCtxt, ty: Ty) -> bool {
    match tcx.kind_of(ty).clone() {
        TyKind::Tuple(elems) => elems.iter().all(|t| type_is_zero_sized(tcx, *t)),
        TyKind::Array { elem, len } => len.to_usize() == 0 || type_is_zero_sized(tcx, elem),
        TyKind::Adt { def, substs } => {
            if def.local == u32::MAX || def.local == u32::MAX - 1 || tcx.is_inline_enum_ty(ty) {
                return false;
            }
            if let Some(layout) = tcx.packed_layout(ty) {
                return layout.size == 0;
            }
            tcx.adt_field_tys(def, &substs)
                .is_some_and(|tys| tys.iter().all(|t| type_is_zero_sized(tcx, *t)))
        }
        _ => false,
    }
}

pub(super) fn type_slot_count(tcx: &TyCtxt, ty: Ty) -> u32 {
    match tcx.kind_of(ty).clone() {
        TyKind::Tuple(_) if let Some(layout) = tcx.packed_layout(ty) => layout.size / 8,
        TyKind::Tuple(elems) => elems
            .iter()
            .map(|t| type_slot_count(tcx, *t))
            .sum::<u32>()
            .max(1),
        TyKind::Array { elem, len } => u32::try_from(len.to_usize())
            .unwrap_or(1)
            .saturating_mul(type_slot_count(tcx, elem)),
        TyKind::Adt { def, substs } => {
            // Result<T, E> and Option<T> use sentinel DefIds
            // (u32::MAX, u32::MAX-1) that don't appear in
            // `struct_field_tys`. Both have a 2-slot heap layout:
            // `[disc: i64, payload: i64]`. Without this special
            // case the by-value-aggregate return path copies only
            // the disc word and zeroes the payload - corrupting
            // every `Ok(v)` returned across a function boundary.
            if def.local == u32::MAX || def.local == u32::MAX - 1 || tcx.is_inline_enum_ty(ty) {
                return 2;
            }
            if let Some(layout) = tcx.packed_layout(ty) {
                return layout.size / 8;
            }
            tcx.adt_field_tys(def, &substs).map_or(1, |tys| {
                tys.iter()
                    .map(|t| type_slot_count(tcx, *t))
                    .sum::<u32>()
                    .max(1)
            })
        }
        // A 128-bit integer spans two slots.
        TyKind::Int(int) if int.is_wide() => 2,
        _ => 1,
    }
}

/// True when `ty` descends purely through zero-offset single-slot steps to a
/// heap-managed leaf - a `String` / `Vec` / `[T]` / RC-node. Combined with an
/// aggregate-kind check in [`single_slot_addr_aggregate`] to pick out the
/// one-word structs whose sole field the by-value aggregate drop pass zero-inits
/// and frees via `local.Field(..)`.
pub(super) fn single_slot_managed_leaf(tcx: &TyCtxt, ty: Ty) -> bool {
    match tcx.kind_of(ty) {
        TyKind::Vec(_) | TyKind::Slice(_) | TyKind::Iterator(_) | TyKind::String => true,
        TyKind::Tuple(_) | TyKind::Array { .. } | TyKind::Adt { .. } => {
            tcx.is_rc_managed(ty) || {
                let fields: Vec<Ty> = match tcx.kind_of(ty).clone() {
                    TyKind::Tuple(elems) => elems,
                    TyKind::Array { elem, .. } => vec![elem],
                    TyKind::Adt { def, substs } => {
                        if def.local == u32::MAX
                            || def.local == u32::MAX - 1
                            || tcx.is_inline_enum_ty(ty)
                        {
                            return false;
                        }
                        match tcx.adt_field_tys(def, &substs) {
                            Some(tys) => tys.to_vec(),
                            None => return false,
                        }
                    }
                    _ => return false,
                };
                fields.iter().any(|t| single_slot_managed_leaf(tcx, *t))
            }
        }
        _ => false,
    }
}

/// True when `ty` is a by-value aggregate (struct / tuple / one-element array)
/// whose whole layout is one 8-byte slot. Such an aggregate is
/// address-represented exactly like a multi-slot one: a local's
/// `Variable` holds a pointer to the one-word backing storage (stack slot or
/// heap block), `Field(0)` walks that address, a `&self` receiver copies the
/// pointer, and the drop pass's `Field`-projected zero-init / free stores load
/// through it. A bare `Vec` / `String` / heap-enum local is NOT this shape -
/// its `Variable` holds the runtime pointer value itself, not an address of
/// backing storage.
pub(super) fn single_slot_addr_aggregate(tcx: &TyCtxt, ty: Ty) -> bool {
    matches!(
        tcx.kind_of(ty),
        TyKind::Tuple(_) | TyKind::Array { .. } | TyKind::Adt { .. }
    ) && !tcx.is_rc_managed(ty)
        && !is_inline_two_word_ty(tcx, ty)
        && type_slot_count(tcx, ty) == 1
        && (single_slot_managed_leaf(tcx, ty) || tcx.elem_is_addressed_aggregate(ty))
}

/// Slot width of an aggregate operand, preferring recorded `local_slots`
/// metadata and falling back to the operand type's `type_slot_count`. Returns
/// `None` for a single-slot (scalar) operand. Used to size array element
/// strides and per-operand aggregate copies: a nested-aggregate source local
/// (`Boxed { p: Point }`, `Wrapper<Point>`) may carry no `local_slots` entry,
/// and without the type fallback its stride collapses to one slot.
pub(super) fn operand_elem_slots(
    local_slots: &HashMap<Local, u32>,
    tcx: &TyCtxt,
    body: &Body,
    op: &Operand,
) -> Option<u32> {
    let Operand::Copy(place) = op else {
        return None;
    };
    // A projected place names a FIELD (or element), not the whole local; the
    // recorded `local_slots` count is the aggregate's width and would memcpy
    // past the field (corrupting a `..base` struct-update operand `Copy(base
    // .Field(0))`). Only the empty-projection whole-local read may use it.
    let ty = if place.projection.is_empty() {
        if let Some(&slots) = local_slots.get(&place.local) {
            return Some(slots);
        }
        body.local_ty(place.local)
    } else {
        resolve_place_ty(tcx, body, place)
    };
    let n = type_slot_count(tcx, ty);
    // A one-word address-represented aggregate operand is an address like any
    // multi-slot one: its single slot is memcpy'd, not stored as a scalar word.
    if n > 1 || single_slot_addr_aggregate(tcx, ty) {
        Some(n.max(1))
    } else {
        None
    }
}

pub(super) fn field_byte_offset(tcx: &TyCtxt, ty: Ty, idx: u32) -> u32 {
    let target = idx as usize;
    match tcx.kind_of(ty).clone() {
        TyKind::Tuple(_) if let Some(layout) = tcx.packed_layout(ty) => {
            layout.field_offsets.get(target).copied().unwrap_or(0)
        }
        TyKind::Tuple(elems) => elems
            .iter()
            .take(target)
            .map(|t| type_slot_count(tcx, *t))
            .sum::<u32>()
            .saturating_mul(8),
        TyKind::Adt { def, substs } => {
            // Sentinels for Result/Option use a flat 2-slot
            // [disc, payload] layout where each field is one slot.
            if def.local == u32::MAX || def.local == u32::MAX - 1 || tcx.is_inline_enum_ty(ty) {
                return idx * 8;
            }
            if let Some(layout) = tcx.packed_layout(ty) {
                return layout.field_offsets.get(target).copied().unwrap_or(0);
            }
            tcx.adt_field_tys(def, &substs).map_or(idx * 8, |tys| {
                tys.iter()
                    .take(target)
                    .map(|t| type_slot_count(tcx, *t))
                    .sum::<u32>()
                    .saturating_mul(8)
            })
        }
        TyKind::Array { elem, .. } => idx
            .saturating_mul(type_slot_count(tcx, elem))
            .saturating_mul(8),
        TyKind::Ref { inner, .. } => field_byte_offset(tcx, inner, idx),
        _ => idx * 8,
    }
}

/// The type a scalar field of a packed struct is stored at: its own width,
/// where every other slot holds a whole word. An `f32` is a double on every
/// tier, so it keeps the word a float is.
pub(super) fn packed_scalar_storage(tcx: &TyCtxt, ty: Ty) -> ir::Type {
    match tcx.kind_of(ty) {
        TyKind::Bool | TyKind::Int(IntTy::I8 | IntTy::U8) => types::I8,
        TyKind::Int(IntTy::I16 | IntTy::U16) => types::I16,
        TyKind::Char | TyKind::Int(IntTy::I32 | IntTy::U32) => types::I32,
        TyKind::Float(_) => types::F64,
        _ => match tcx.narrow_int_storage(ty) {
            Some((bytes, _)) => cl_int_of_bytes(bytes),
            None => types::I64,
        },
    }
}

/// The Cranelift integer type `bytes` wide, for a narrow field's storage.
fn cl_int_of_bytes(bytes: u32) -> ir::Type {
    match bytes {
        1 => types::I8,
        2 => types::I16,
        4 => types::I32,
        _ => types::I64,
    }
}

/// The narrow storage type and signedness of a place whose leaf is an integer
/// field of a packed struct narrower than a word, or `None` when the leaf is
/// stored at the type its value has. The value stays a 64-bit integer, so a
/// read widens and a store narrows at the field.
pub(super) fn packed_integer_field(
    tcx: &TyCtxt,
    body: &Body,
    place: &Place,
) -> Option<(ir::Type, bool)> {
    let (Projection::Field(idx), prefix) = place.projection.split_last()? else {
        return None;
    };
    let parent = Place {
        local: place.local,
        projection: prefix.to_vec().into(),
    };
    let mut parent_ty = resolve_place_ty(tcx, body, &parent);
    while let TyKind::Ref { inner, .. } = tcx.kind_of(parent_ty) {
        parent_ty = *inner;
    }
    tcx.packed_layout(parent_ty)?;
    let (bytes, signed) = tcx.narrow_int_storage(field_ty_at(tcx, parent_ty, *idx)?)?;
    Some((cl_int_of_bytes(bytes), signed))
}

pub(super) fn field_ty_at(tcx: &TyCtxt, ty: Ty, idx: u32) -> Option<Ty> {
    let target = idx as usize;
    match tcx.kind_of(ty).clone() {
        TyKind::Tuple(elems) => elems.get(target).copied(),
        TyKind::Adt { def, substs } => {
            if def.local == u32::MAX || def.local == u32::MAX - 1 || tcx.is_inline_enum_ty(ty) {
                return None;
            }
            tcx.adt_field_tys(def, &substs)
                .and_then(|tys| tys.get(target).copied())
        }
        TyKind::Array { elem, .. } => Some(elem),
        TyKind::Ref { inner, .. } => field_ty_at(tcx, inner, idx),
        _ => None,
    }
}

pub(super) fn mir_ty_to_cabi(
    tcx: &TyCtxt,
    ty: gossamer_types::Ty,
    ptr_ty: ir::Type,
) -> Option<ir::Type> {
    use gossamer_types::TyKind;
    match tcx.kind_of(ty) {
        TyKind::Unit => None,
        TyKind::Tuple(parts) if parts.is_empty() => None,
        TyKind::Bool => Some(types::I8),
        TyKind::Char => Some(types::I32),
        TyKind::Float(_) => Some(types::F64),
        TyKind::Int(_) => Some(types::I64),
        TyKind::String => Some(ptr_ty),
        TyKind::Vec(_) | TyKind::Iterator(_) => Some(ptr_ty),
        // Option / Result / Adt / Tuple / FnDef / handles all flow
        // through as pointer-sized values at the C-ABI boundary.
        _ => Some(ptr_ty),
    }
}
