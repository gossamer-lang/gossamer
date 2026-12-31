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

pub(super) fn operand_locals(rvalue: &Rvalue) -> Vec<Local> {
    let mut out = Vec::new();
    let mut push = |op: &Operand| {
        if let Operand::Copy(place) = op {
            if place.projection.is_empty() {
                out.push(place.local);
            }
        }
    };
    match rvalue {
        Rvalue::Use(op) | Rvalue::UnaryOp { operand: op, .. } => push(op),
        Rvalue::BinaryOp { lhs, rhs, .. } => {
            push(lhs);
            push(rhs);
        }
        Rvalue::Cast { operand, .. } => push(operand),
        _ => {}
    }
    out
}

pub(super) enum PrintKind {
    StrPtr,
    /// The unit value, which renders as `()` whatever its slot holds.
    Unit,
    Int,
    /// Unsigned integer (any width). Routed through
    /// `gos_rt_print_u64` so values >= 2^63 print without a
    /// leading `-` (the bug `Int` would have).
    Uint,
    Float,
    Bool,
    Char,
    /// `Vec<i64>` (or any 8-byte-elem Vec): formatted at runtime
    /// via `gos_rt_vec_format_i64` into a `[v0, v1, …]` string.
    /// The same rendering as the kind it wraps, in the bare-bracket spelling
    /// a fixed array and a slice take. A slice shares the `Vec` runtime
    /// representation, so only the static type tells them apart.
    Seq(Box<PrintKind>),
    VecI64,
    /// `Vec<u64>` / `Vec<usize>`: the same slots read as unsigned, so an
    /// element at or above `i64::MAX` renders as its own decimal.
    VecUint,
    /// `Vec<i128>` / `Vec<u128>` (`true` for unsigned), each element read
    /// from its two slots.
    VecWide(bool),
    /// `Vec<f64>` formatted via `gos_rt_vec_format_f64`.
    VecF64,
    /// `Vec<bool>` formatted via `gos_rt_vec_format_bool`.
    VecBool,
    /// `Vec<String>` formatted via `gos_rt_vec_format_string`.
    VecString,
    /// `Vec<Vec<i64>>` formatted via `gos_rt_vec_format_vec_i64`.
    VecVecI64,
    /// `Vec<Vec<String>>` formatted via `gos_rt_vec_format_vec_string`.
    VecVecString,
    /// A `Vec` of tuples formatted via `gos_rt_vec_format_tuple`: the
    /// per-field tag stream each element renders through, and its arity.
    VecTuple(Vec<u8>, i64),
    /// A `Vec` of packed tuples, rendered through
    /// `gos_rt_vec_format_desc` with the element's descriptor stream.
    VecPacked(Vec<u8>),
    /// A packed tuple, rendered through `gos_rt_tuple_format_desc` with its
    /// descriptor stream.
    PackedTuple(Vec<u8>),
    /// A value no flat formatter renders, rendered through its descriptor
    /// by `gos_rt_tuple_format_desc`.
    Desc(ValueDesc),
    /// A slice whose element renders through the descriptor it carries:
    /// `gos_rt_vec_format_desc` over the slice in bare brackets, since a
    /// slice shares the `Vec` runtime object and only its type spells it.
    SliceDesc(ValueDesc),
    /// An `f32` named through a type parameter, rendered as text by
    /// `gos_rt_f32_to_str` (`debug` false) or `gos_rt_f32_debug_to_str`,
    /// the single-precision digits every tier writes.
    F32Text {
        debug: bool,
    },
    /// A set whose elements are aggregates (`ekey` false: stored as their
    /// slot bytes) or counted enum nodes (`ekey` true), rendered through the
    /// element's descriptor; `ordered` is 1 for a `BTreeSet`.
    SetDesc {
        /// The element's descriptor.
        desc: ValueDesc,
        /// Whether the elements are enum nodes.
        ekey: bool,
        /// 1 for a `BTreeSet`, 0 for a `Set`.
        ordered: i64,
    },
    /// A set of aggregate or enum elements; [`operand_print_kind`] resolves
    /// it to [`Self::SetDesc`].
    SetAggregate {
        /// The element's type.
        elem: Ty,
        /// Whether the elements are enum nodes.
        ekey: bool,
        /// 1 for a `BTreeSet`, 0 for a `Set`.
        ordered: i64,
    },
    /// `[i64; N]` flat-buffer literal (no GosVec header). Formatted
    /// via `gos_rt_arr_format_i64(ptr, len)`.
    ArrI64(i64),
    /// `[u64; N]` / `[usize; N]` flat-buffer literal: the same words read
    /// as unsigned, so an element at or above `i64::MAX` renders as its own
    /// decimal.
    ArrU64(i64),
    /// `[f64; N]` flat-buffer literal.
    ArrF64(i64),
    /// `[f32; N]` flat-buffer literal: the same `f64` slots, rendered with
    /// single-precision digits.
    ArrF32(i64),
    /// `[bool; N]` flat-buffer literal.
    ArrBool(i64),
    /// `[String; N]` flat-buffer literal.
    ArrString(i64),
    /// `[[i64; M]; N]` flat-buffer nested array (`N * M` contiguous
    /// slots, rows inline): `gos_rt_arr_format_arr_i64(ptr, N, M)`.
    ArrArrI64(i64, i64),
    /// `[[f64; M]; N]` flat-buffer nested array.
    ArrArrF64(i64, i64),
    /// `[[bool; M]; N]` flat-buffer nested array.
    ArrArrBool(i64, i64),
    /// `json::Value` - rendered via `gos_rt_json_render`.
    JsonValue,
    /// A `DynValue`, rendered through `gos_rt_dyn_format`.
    DynValue,
    /// `errors::Error` - calls `gos_rt_error_message` then prints as string.
    ErrorMessage,
    /// A tuple of scalar elements - rendered via `gos_rt_tuple_format`
    /// with a per-element tag array computed from the element types.
    Tuple,
    /// A scalar-keyed, scalar/string-valued `HashMap` - rendered via
    /// `gos_rt_map_format`.
    Map,
    /// A `HashMap` whose key or value was declared `u64` / `usize`: the tags
    /// carry each side's width to `gos_rt_map_format_tagged`, so a slot at or
    /// above `i64::MAX` reads as its own decimal.
    MapTagged(u8, u8),
    /// A container handle - `Deque` / `Queue` / `Stack` / `MaxHeap` /
    /// `MinHeap` - rendered by the named runtime shim, which owns the one
    /// text form every tier prints.
    HandleFormat(&'static str),
    /// A `HashSet` / `BTreeSet` handle rendered by the named runtime shim;
    /// the flag selects the ordered display prefix.
    SetFormat(&'static str, i32),
    /// A set of one-word elements the renderer reads through a leaf tag
    /// (`2` float bits, `3` bool, `4` char), rendered by
    /// `gos_rt_set_format_tagged`; `ordered` is 1 for a `BTreeSet`.
    SetTagged {
        tag: i32,
        ordered: i32,
    },
    /// `{:?}` of an `Option<T>` with a scalar / String payload, rendered via
    /// `gos_rt_debug_option`. The `u8` is the payload formatter kind.
    Option(u8),
    /// `{:?}` of a `Result<T, E>` with scalar / String payloads, rendered via
    /// `gos_rt_debug_result`. The two `u8`s are the Ok / Err payload kinds.
    Result(u8, u8),
    Unsupported(&'static str),
}

/// Per-element tag for `gos_rt_tuple_format`, or `None` when the
/// element type can't be rendered straight from a raw 8-byte tuple
/// slot. Integers are restricted to 64-bit width and floats to `f64`
/// (a narrower scalar writes fewer than 8 bytes into its slot, so
/// reading the slot back as an i64 / f64 bit pattern would pick up
/// adjacent bytes); `bool` (low bit) and `char` (low 32 bits) read
/// through a mask, so both are safe.
fn tuple_elem_tag(tcx: &TyCtxt, ty: Ty) -> Option<u8> {
    let ty = runtime_ty(tcx, ty);
    match tcx.kind_of(ty) {
        // A `u64` / `usize` slot spans the whole unsigned range, so it reads
        // as unsigned wherever a tag stream names it.
        TyKind::Int(IntTy::U64 | IntTy::Usize) => Some(1),
        TyKind::Int(IntTy::I128) => Some(gossamer_abi::TUPLE_TAG_I128),
        TyKind::Int(IntTy::U128) => Some(gossamer_abi::TUPLE_TAG_U128),
        // Every other integer's slot holds its value widened to a word, sign-
        // extended when signed and zero-extended when not, so the signed word
        // is the value itself.
        TyKind::Int(_) | TyKind::Duration | TyKind::Instant => Some(0),
        // An `f32` slot holds the double every float slot does.
        TyKind::Float(_) => Some(2),
        TyKind::Bool => Some(3),
        TyKind::Char => Some(4),
        TyKind::String => Some(5),
        _ => None,
    }
}

/// Maps an `Option` / `Result` payload type to the `gos_rt_debug_*` formatter
/// kind (0=i64/signed, 1=u64, 2=f64, 3=bool, 4=char, 5=String), or `None` for
/// an aggregate / nested payload. A `u64` / `usize` payload reads as unsigned,
/// so a value at or above `i64::MAX` renders as its own decimal; the VM boxes
/// the payload as its `Uint` value for the same reason.
fn debug_payload_kind(tcx: &TyCtxt, ty: Ty) -> Option<u8> {
    let mut ty = ty;
    while let TyKind::Ref { inner, .. } = tcx.kind_of(ty) {
        ty = *inner;
    }
    match tcx.kind_of(ty) {
        TyKind::Int(IntTy::U64 | IntTy::Usize) => Some(1),
        // A 128-bit payload is boxed; the helper reads it through the word.
        TyKind::Int(IntTy::I128) => Some(gossamer_abi::TUPLE_TAG_I128),
        TyKind::Int(IntTy::U128) => Some(gossamer_abi::TUPLE_TAG_U128),
        TyKind::Int(_) => Some(0),
        TyKind::Float(_) => Some(2),
        TyKind::Bool => Some(3),
        TyKind::Char => Some(4),
        TyKind::String => Some(5),
        // A parsed document renders through its own display helper.
        TyKind::JsonValue => Some(8),
        // `errors::Error` is the error arm of nearly every fallible
        // signature, so a `Result` carrying one renders like the rest.
        TyKind::DynError => Some(10),
        // A `dyn::Value` payload renders through the DynValue debug
        // renderer, so a nested string quotes exactly as the VM shows.
        TyKind::DynValue => Some(gossamer_abi::DEBUG_PAYLOAD_DYN),
        // `Result<(), E>` reports only success or failure; its Ok arm
        // renders `()`.
        TyKind::Unit => Some(gossamer_abi::DEBUG_PAYLOAD_UNIT),
        _ => None,
    }
}

/// Tags describing `ty` in a `gos_rt_tuple_format` stream: one byte for
/// a scalar, or the `8, count, <nested tags…>` form for a nested tuple
/// whose slots are flattened into the parent's buffer.
/// `ty` with its references and newtypes peeled: the type whose layout the
/// runtime value actually has, since a newtype adds none.
fn runtime_ty(tcx: &TyCtxt, mut ty: Ty) -> Ty {
    loop {
        match tcx.kind_of(ty) {
            TyKind::Ref { inner, .. } => ty = *inner,
            TyKind::Nominal { repr, .. } => ty = *repr,
            _ => return ty,
        }
    }
}

fn tuple_elem_tags(tcx: &TyCtxt, ty: Ty) -> Option<Vec<u8>> {
    let peeled = runtime_ty(tcx, ty);
    // A packed tuple's elements are not one word each, which a flat tag
    // stream assumes.
    if tcx.packed_layout(peeled).is_some() {
        return None;
    }
    if let TyKind::Tuple(nested) = tcx.kind_of(peeled) {
        let nested: Vec<Ty> = nested.clone();
        if nested.is_empty() || nested.len() > usize::from(u8::MAX) {
            return None;
        }
        let mut out = vec![gossamer_abi::TUPLE_TAG_NESTED, nested.len() as u8];
        for e in &nested {
            out.extend(tuple_elem_tags(tcx, *e)?);
        }
        return Some(out);
    }
    tuple_elem_tag(tcx, ty).map(|tag| vec![tag])
}

/// The descriptor stream a packed tuple renders through: an empty formatter
/// table, then its [`gossamer_abi::DESC_PACKED`] descriptor. `None` for a
/// tuple that keeps one word per element.
pub(super) fn packed_tuple_stream(tcx: &TyCtxt, ty: Ty) -> Option<Vec<u8>> {
    let ty = runtime_ty(tcx, ty);
    if !matches!(tcx.kind_of(ty), TyKind::Tuple(_)) {
        return None;
    }
    let desc = tcx.packed_scalar_desc(ty)?;
    let mut stream = 0i64.to_le_bytes().to_vec();
    stream.extend(desc);
    Some(stream)
}

/// The tag stream for `ty` when it is a printable tuple, or `None`.
/// Drives the pre-intern pass, which must place every stream the
/// parallel phase can ask for into the intrinsic cache first.
pub(super) fn tuple_tags_for_ty(tcx: &TyCtxt, ty: Ty) -> Option<Vec<u8>> {
    let mut peeled = ty;
    while let TyKind::Ref { inner, .. } = tcx.kind_of(peeled) {
        peeled = *inner;
    }
    let TyKind::Tuple(elems) = tcx.kind_of(peeled) else {
        return None;
    };
    if elems.is_empty() || tcx.packed_layout(peeled).is_some() {
        return None;
    }
    let mut tags = Vec::with_capacity(elems.len());
    for e in elems.clone() {
        tags.extend(tuple_elem_tags(tcx, e)?);
    }
    Some(tags)
}

/// Every tuple type reachable from `ty`, outermost first. A nested
/// tuple can be printed on its own (`t.0`), and a sequence of tuples
/// renders each element through its tuple's stream, so those streams need
/// interning too.
pub(super) fn nested_tuple_types(tcx: &TyCtxt, ty: Ty, out: &mut Vec<Ty>) {
    let mut peeled = ty;
    while let TyKind::Ref { inner, .. } = tcx.kind_of(peeled) {
        peeled = *inner;
    }
    if let TyKind::Vec(elem) | TyKind::Slice(elem) = tcx.kind_of(peeled) {
        nested_tuple_types(tcx, *elem, out);
        return;
    }
    let TyKind::Tuple(elems) = tcx.kind_of(peeled) else {
        return;
    };
    out.push(peeled);
    for e in elems.clone() {
        nested_tuple_types(tcx, e, out);
    }
}

/// The print kind of a sequence whose element is the tuple `elem`: the
/// per-field tags its renderer walks, or `Unsupported(label)` when a field has
/// no flat tag.
fn vec_tuple_kind(tcx: &TyCtxt, elem: Ty, label: &'static str) -> PrintKind {
    let arity = match tcx.kind_of(peel_refs(tcx, elem)) {
        TyKind::Tuple(fields) => fields.len(),
        _ => 0,
    };
    if let Some(stream) = packed_tuple_stream(tcx, elem) {
        return PrintKind::VecPacked(stream);
    }
    match tuple_elem_tags(tcx, elem) {
        // The element's own stream starts with the nested marker and count;
        // the renderer takes the per-field tags after them.
        Some(tags) if arity > 0 && tags.len() > 2 => {
            PrintKind::VecTuple(tags[2..].to_vec(), i64::try_from(arity).unwrap_or(0))
        }
        _ => PrintKind::Unsupported(label),
    }
}

/// The top-level element count and tag stream for a tuple operand, or
/// `None` when any element type isn't formattable from a flat slot.
/// Drives both the `PrintKind::Tuple` gate and the emit-time tag blob.
pub(super) fn tuple_tags(tcx: &TyCtxt, body: &Body, operand: &Operand) -> Option<(usize, Vec<u8>)> {
    let Operand::Copy(place) = operand else {
        return None;
    };
    let mut ty = resolve_place_ty(tcx, body, place);
    while let TyKind::Ref { inner, .. } = tcx.kind_of(ty) {
        ty = *inner;
    }
    let TyKind::Tuple(elems) = tcx.kind_of(ty) else {
        return None;
    };
    if elems.is_empty() || tcx.packed_layout(ty).is_some() {
        return None;
    }
    let count = elems.len();
    let mut tags = Vec::with_capacity(count);
    for e in elems.clone() {
        tags.extend(tuple_elem_tags(tcx, e)?);
    }
    Some((count, tags))
}

/// True when a `HashMap` key/value type is one `gos_rt_map_format`
/// renders from its live storage: an integer (signed decimal, like
/// the VM) or a `String` (bare).
fn map_kv_supported(tcx: &TyCtxt, ty: Ty) -> bool {
    let mut ty = ty;
    while let TyKind::Ref { inner, .. } = tcx.kind_of(ty) {
        ty = *inner;
    }
    matches!(tcx.kind_of(ty), TyKind::Int(_) | TyKind::String)
}

pub(super) fn operand_cl_type(
    body: &Body,
    tcx: &TyCtxt,
    operand: &Operand,
    module: &dyn Module,
) -> Option<ir::Type> {
    match operand {
        Operand::Const(ConstValue::Int(_)) => Some(types::I64),
        Operand::Const(ConstValue::Float(_)) => Some(types::F64),
        Operand::Const(ConstValue::Bool(_)) => Some(types::I8),
        Operand::Const(ConstValue::Char(_)) => Some(types::I32),
        Operand::Const(ConstValue::Unit) => None,
        Operand::Const(ConstValue::Str(_)) => Some(module.target_config().pointer_type()),
        Operand::Copy(place) => {
            let ty = resolve_place_ty(tcx, body, place);
            match tcx.kind_of(ty) {
                TyKind::Bool | TyKind::Char | TyKind::Int(_) | TyKind::Float(_) => {
                    Some(cl_type_of(tcx, ty, module))
                }
                _ => None,
            }
        }
        Operand::FnRef { .. } => None,
    }
}

/// `ty` with every reference peeled off.
fn peel_refs(tcx: &TyCtxt, ty: Ty) -> Ty {
    let mut ty = ty;
    while let TyKind::Ref { inner, .. } = tcx.kind_of(ty) {
        ty = *inner;
    }
    ty
}

/// Runtime format shim for a container handle's sentinel `DefId`:
/// `Deque` (`u32::MAX - 19`), `MaxHeap` (`- 28`), `MinHeap` (`- 30`),
/// `Queue` (`- 31`), `Stack` (`- 32`).
fn container_format_symbol(def_local: u32) -> Option<&'static str> {
    Some(match u32::MAX - def_local {
        19 => "gos_rt_deque_format",
        28 => "gos_rt_bheap_max_format",
        30 => "gos_rt_bheap_min_format",
        31 => "gos_rt_queue_format",
        32 => "gos_rt_stack_format",
        _ => return None,
    })
}

/// Print plan for a container the MIR types as a bare `i64` handle,
/// recovered from the constructor that produced `local`. A set's element
/// kind comes from the constructor or from the inserts against it, the
/// same evidence the LLVM planner reads.
fn container_handle_print_kind(body: &Body, tcx: &TyCtxt, local: Local) -> Option<PrintKind> {
    container_handle_print_kind_seen(body, tcx, local, &mut Vec::new())
}

/// The set element shape an operand handed to `gos_rt_set_insert_i64` names:
/// its declared type, or the float a `gos_rt_f64_to_bits` conversion turned
/// into the word the insert stores. `None` for a plain signed integer.
fn set_word_elem_kind(body: &Body, tcx: &TyCtxt, elem: &Operand) -> Option<SetWordElem> {
    let Operand::Copy(place) = elem else {
        return None;
    };
    let converted = body
        .blocks
        .iter()
        .find_map(|block| match &block.terminator {
            Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                args,
                destination,
                ..
            } if name == "gos_rt_f64_to_bits" && destination == place => Some(args.first()),
            _ => None,
        });
    if let Some(float) = converted {
        return Some(match float {
            Some(Operand::Copy(float)) if place.projection.is_empty() => {
                return set_word_elem_kind(body, tcx, &Operand::Copy(float.clone()));
            }
            _ => SetWordElem::Tagged(2),
        });
    }
    match tcx.kind_of(peel_refs(tcx, resolve_place_ty(tcx, body, place))) {
        TyKind::Int(IntTy::U64 | IntTy::Usize) => Some(SetWordElem::Unsigned),
        TyKind::Float(gossamer_types::FloatTy::F32) => {
            Some(SetWordElem::Tagged(i32::from(gossamer_abi::TUPLE_TAG_F32)))
        }
        TyKind::Float(_) => Some(SetWordElem::Tagged(2)),
        TyKind::Bool => Some(SetWordElem::Tagged(3)),
        TyKind::Char => Some(SetWordElem::Tagged(4)),
        _ => None,
    }
}

/// How a set of one-word elements other than signed integers renders.
#[derive(Clone, Copy)]
enum SetWordElem {
    /// A `u64` / `usize`, read across the whole unsigned range.
    Unsigned,
    /// A leaf tag `gos_rt_set_format_tagged` reads the word through.
    Tagged(i32),
}

/// Print plan for a `Set` or `BTreeSet` whose type names its element, `None`
/// for any other type.
fn typed_set_print_kind(tcx: &TyCtxt, ty: Ty) -> Option<PrintKind> {
    let TyKind::Adt { def, substs } = tcx.kind_of(ty) else {
        return None;
    };
    if def.local != u32::MAX - 7 && def.local != u32::MAX - 18 {
        return None;
    }
    let ordered = i32::from(def.local == u32::MAX - 18);
    let elem = peel_refs(tcx, *substs.types().first()?);
    Some(match tcx.kind_of(elem) {
        TyKind::Int(IntTy::U64 | IntTy::Usize) => {
            PrintKind::SetFormat("gos_rt_set_format_u64", ordered)
        }
        TyKind::Int(int) if !int.is_wide() => {
            PrintKind::SetFormat("gos_rt_set_format_i64", ordered)
        }
        TyKind::String => PrintKind::SetFormat("gos_rt_set_format_string", ordered),
        TyKind::Float(gossamer_types::FloatTy::F32) => PrintKind::SetTagged {
            tag: i32::from(gossamer_abi::TUPLE_TAG_F32),
            ordered,
        },
        TyKind::Float(_) => PrintKind::SetTagged { tag: 2, ordered },
        TyKind::Bool => PrintKind::SetTagged { tag: 3, ordered },
        TyKind::Char => PrintKind::SetTagged { tag: 4, ordered },
        _ => PrintKind::SetAggregate {
            elem,
            ekey: tcx.is_rc_managed(elem),
            ordered: i64::from(ordered),
        },
    })
}

/// Whether a set built from `source` (a sequence) holds unsigned words.
fn set_source_unsigned(body: &Body, tcx: &TyCtxt, source: Option<&Operand>) -> bool {
    let Some(Operand::Copy(place)) = source else {
        return false;
    };
    matches!(
        tcx.kind_of(peel_refs(tcx, resolve_place_ty(tcx, body, place))),
        TyKind::Vec(elem) | TyKind::Slice(elem)
            if matches!(tcx.kind_of(peel_refs(tcx, *elem)), TyKind::Int(IntTy::U64 | IntTy::Usize))
    )
}

/// The copy chain this walks is a graph, not a tree: MIR may assign a local
/// from itself, and two locals may be assigned from each other. `seen` records
/// the locals already on the current walk so a cycle ends the search instead
/// of following it forever.
fn container_handle_print_kind_seen(
    body: &Body,
    tcx: &TyCtxt,
    local: Local,
    seen: &mut Vec<Local>,
) -> Option<PrintKind> {
    if seen.contains(&local) {
        return None;
    }
    seen.push(local);
    if let Some(kind) = typed_set_print_kind(tcx, peel_refs(tcx, body.local_ty(local))) {
        return Some(kind);
    }
    let mut set_ordered = None;
    let mut set_symbol = None;
    let mut set_word: Option<SetWordElem> = None;
    let mut set_aggregate: Option<(Ty, bool)> = None;
    let mut inherited: Option<PrintKind> = None;
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign { place, rvalue } = &stmt.kind
                && place.local == local
                && place.projection.is_empty()
                && let Rvalue::Use(Operand::Copy(src)) = rvalue
                && src.projection.is_empty()
                && let Some(kind) = container_handle_print_kind_seen(body, tcx, src.local, seen)
            {
                return Some(kind);
            }
        }
        let Terminator::Call {
            callee,
            args,
            destination,
            ..
        } = &block.terminator
        else {
            continue;
        };
        let Operand::Const(ConstValue::Str(name)) = callee else {
            continue;
        };
        if destination.local == local && destination.projection.is_empty() {
            if let Some(sym) = container_ctor_format_symbol(name) {
                return Some(PrintKind::HandleFormat(sym));
            }
            // `let` binds a `Set`/`BTreeSet` through a defensive
            // `gos_rt_set_clone` (neither type carries its own refcount), so
            // the element kind lives on the cloned source handle, not on
            // this call's own operands.
            // Set algebra answers a set of the receiver's element type, so the
            // answer renders the way its receiver does.
            // The element kind this local's own inserts name still decides,
            // since a `let mut` binding is filled after the clone it binds.
            if matches!(
                name.as_str(),
                "gos_rt_set_clone"
                    | "gos_rt_set_union"
                    | "gos_rt_set_intersection"
                    | "gos_rt_set_difference"
                    | "gos_rt_set_symmetric_difference"
            ) && let Some(Operand::Copy(src)) = args.first()
                && src.projection.is_empty()
                && let Some(kind) = container_handle_print_kind(body, tcx, src.local)
            {
                inherited = Some(kind);
            }
            match name.as_str() {
                "gos_rt_set_new" => set_ordered = Some(0),
                "gos_rt_btree_set_new" => set_ordered = Some(1),
                "gos_rt_set_from_vec_i64" => {
                    set_ordered = Some(0);
                    set_symbol = Some("gos_rt_set_format_i64");
                    if set_source_unsigned(body, tcx, args.first()) {
                        set_word = Some(SetWordElem::Unsigned);
                    }
                }
                "gos_rt_set_from_vec_str" => {
                    set_ordered = Some(0);
                    set_symbol = Some("gos_rt_set_format_string");
                }
                "gos_rt_btree_set_from_vec_i64" => {
                    set_ordered = Some(1);
                    set_symbol = Some("gos_rt_set_format_i64");
                    if set_source_unsigned(body, tcx, args.first()) {
                        set_word = Some(SetWordElem::Unsigned);
                    }
                }
                "gos_rt_btree_set_from_vec_str" => {
                    set_ordered = Some(1);
                    set_symbol = Some("gos_rt_set_format_string");
                }
                _ => {}
            }
        }
        let receives_local = args.first().is_some_and(|arg| {
            matches!(arg, Operand::Copy(place) if place.local == local && place.projection.is_empty())
        });
        if receives_local {
            match name.as_str() {
                "gos_rt_set_insert_i64" => {
                    set_symbol = Some("gos_rt_set_format_i64");
                    if let Some(elem) = args.get(1) {
                        set_word = set_word.or(set_word_elem_kind(body, tcx, elem));
                    }
                    if let Some(Operand::Copy(elem)) = args.get(1) {
                        let elem = peel_refs(tcx, resolve_place_ty(tcx, body, elem));
                        if matches!(tcx.kind_of(elem), TyKind::Adt { .. }) {
                            set_aggregate = Some((elem, false));
                        }
                    }
                }
                "gos_rt_set_insert" => set_symbol = Some("gos_rt_set_format_string"),
                // An aggregate or enum element is rendered through its value
                // descriptor, which the inserted element's type gives.
                "gos_rt_set_insert_skey" | "gos_rt_set_insert_ekey" => {
                    let Some(Operand::Copy(elem)) = args.get(1) else {
                        return Some(PrintKind::Unsupported("set of aggregates"));
                    };
                    let elem = resolve_place_ty(tcx, body, elem);
                    set_aggregate = Some((elem, name == "gos_rt_set_insert_ekey"));
                }
                _ => {}
            }
        }
    }
    let inherited_ordered = match &inherited {
        Some(PrintKind::SetFormat(_, ordered) | PrintKind::SetTagged { ordered, .. }) => {
            Some(*ordered)
        }
        Some(PrintKind::SetAggregate { ordered, .. }) => i32::try_from(*ordered).ok(),
        _ => None,
    };
    let set_ordered = set_ordered.or(inherited_ordered);
    if let Some((elem, ekey)) = set_aggregate {
        return Some(match set_ordered {
            Some(ordered) => PrintKind::SetAggregate {
                elem,
                ekey,
                ordered: i64::from(ordered),
            },
            None => PrintKind::Unsupported("set of aggregates"),
        });
    }
    if set_symbol.is_none()
        && let Some(kind) = inherited
    {
        return Some(kind);
    }
    let ordered = set_ordered?;
    match set_word {
        Some(SetWordElem::Unsigned) => {
            return Some(PrintKind::SetFormat("gos_rt_set_format_u64", ordered));
        }
        Some(SetWordElem::Tagged(tag)) => return Some(PrintKind::SetTagged { tag, ordered }),
        None => {}
    }
    Some(PrintKind::SetFormat(
        set_symbol.unwrap_or("gos_rt_set_format_string"),
        ordered,
    ))
}

/// Runtime format shim for a container handle a local was constructed by.
fn container_ctor_format_symbol(ctor: &str) -> Option<&'static str> {
    Some(match ctor {
        // The clone a `let` binds through names the container kind exactly
        // as its constructor does, so the rendering follows it the same way.
        "gos_rt_deque_new" | "gos_rt_deque_from_vec_i64" | "gos_rt_deque_clone" => {
            "gos_rt_deque_format"
        }
        "gos_rt_queue_new" | "gos_rt_queue_from_vec_i64" | "gos_rt_queue_clone" => {
            "gos_rt_queue_format"
        }
        "gos_rt_stack_new" | "gos_rt_stack_from_vec_i64" | "gos_rt_stack_clone" => {
            "gos_rt_stack_format"
        }
        "gos_rt_bheap_max_new_i64" | "gos_rt_bheap_max_from_vec_i64" => "gos_rt_bheap_max_format",
        "gos_rt_bheap_min_new_i64" | "gos_rt_bheap_min_from_vec_i64" => "gos_rt_bheap_min_format",
        _ => return None,
    })
}

/// Whether `ty` holds an `f32` anywhere a rendering walks: a sequence
/// element, a tuple field, a map key or value, or a carrier payload. A fixed
/// array or lane vector of `f32` lanes renders through its own kind and is
/// not one of them.
fn holds_f32(tcx: &TyCtxt, ty: gossamer_types::Ty) -> bool {
    match tcx.kind_of(ty) {
        TyKind::Float(gossamer_types::FloatTy::F32) => true,
        TyKind::Vec(elem) | TyKind::Slice(elem) | TyKind::Array { elem, .. } => {
            holds_f32(tcx, *elem)
        }
        TyKind::Ref { inner, .. } => holds_f32(tcx, *inner),
        TyKind::Tuple(elems) => elems.iter().any(|e| holds_f32(tcx, *e)),
        TyKind::HashMap { key, value, .. } => holds_f32(tcx, *key) || holds_f32(tcx, *value),
        TyKind::Adt { substs, .. } => substs.types().iter().any(|t| holds_f32(tcx, *t)),
        _ => false,
    }
}

/// Whether a value of `ty` holds a 128-bit integer anywhere inside it: an
/// element, a field, a payload, a key or a value. Each type is walked once,
/// so a recursive or widely shared type costs its size, not its paths.
fn holds_wide(tcx: &TyCtxt, ty: Ty) -> bool {
    let mut seen = HashSet::new();
    let mut pending = vec![ty];
    while let Some(ty) = pending.pop() {
        if !seen.insert(ty) {
            continue;
        }
        match tcx.kind_of(ty) {
            TyKind::Int(int) if int.is_wide() => return true,
            TyKind::Vec(elem) | TyKind::Slice(elem) | TyKind::Array { elem, .. } => {
                pending.push(*elem);
            }
            TyKind::Ref { inner, .. } => pending.push(*inner),
            TyKind::Tuple(elems) => pending.extend(elems.iter().copied()),
            TyKind::HashMap { key, value, .. } => pending.extend([*key, *value]),
            TyKind::Adt { def, substs } => {
                pending.extend(substs.types().iter().copied());
                if let Some(fields) = tcx.adt_field_tys(*def, substs) {
                    pending.extend(fields.iter().copied());
                }
                if let Some(variants) = tcx.enum_variant_tys(*def) {
                    pending.extend(variants.iter().flatten().copied());
                }
            }
            _ => {}
        }
    }
    false
}

/// The program formatters a print of `operand` through `method` reaches by
/// address, each as the names it may be declared under.
pub(crate) fn print_formatter_names(
    body: &Body,
    tcx: &TyCtxt,
    operand: &Operand,
    method: &str,
) -> Vec<Vec<String>> {
    match operand_print_kind(body, tcx, operand, method) {
        PrintKind::Desc(desc) | PrintKind::SliceDesc(desc) | PrintKind::SetDesc { desc, .. } => {
            desc.fns
        }
        _ => Vec::new(),
    }
}

/// How `operand` renders through `method` (`fmt` for `{:?}`, `to_string`
/// for `{}`): through a flat formatter where one fits the value's shape, and
/// through its descriptor where none does.
pub(super) fn operand_print_kind(
    body: &Body,
    tcx: &TyCtxt,
    operand: &Operand,
    method: &str,
) -> PrintKind {
    // A sequence of `f32` renders through its element's descriptor, which
    // names the single-precision leaf whatever width the sequence stores its
    // elements at (a map's values answer them a word each).
    if let Operand::Copy(place) = operand {
        let ty = peel_refs(tcx, tcx.peel_nominal(resolve_place_ty(tcx, body, place)));
        if let TyKind::Vec(elem) | TyKind::Slice(elem) = tcx.kind_of(ty)
            && matches!(
                tcx.kind_of(*elem),
                TyKind::Float(gossamer_types::FloatTy::F32)
            )
            && let Some(kind) = sequence_desc_kind(tcx, ty, method)
        {
            return kind;
        }
    }
    let kind = flat_print_kind(body, tcx, operand);
    if let PrintKind::SetAggregate {
        elem,
        ekey,
        ordered,
    } = &kind
    {
        return match value_descriptor(tcx, *elem, method) {
            Some(desc) => PrintKind::SetDesc {
                desc,
                ekey: *ekey,
                ordered: *ordered,
            },
            None => PrintKind::Unsupported("set of aggregates"),
        };
    }
    let PrintKind::Unsupported(_) = kind else {
        return kind;
    };
    let Operand::Copy(place) = operand else {
        return kind;
    };
    let ty = resolve_place_ty(tcx, body, place);
    if matches!(
        tcx.kind_of(tcx.peel_nominal(ty)),
        TyKind::Float(gossamer_types::FloatTy::F32)
    ) {
        return PrintKind::F32Text {
            debug: method == "fmt",
        };
    }
    // An integer the flat paths refuse is a runtime handle whose shape only
    // its constructor knew, which no descriptor of its static type describes.
    if matches!(
        tcx.kind_of(ty),
        TyKind::Int(_) | TyKind::Bool | TyKind::Char
    ) {
        return kind;
    }
    sequence_desc_kind(tcx, peel_refs(tcx, tcx.peel_nominal(ty)), method)
        .or_else(|| value_descriptor(tcx, ty, method).map(PrintKind::Desc))
        .unwrap_or(kind)
}

/// The descriptor rendering of a slice, over its element's descriptor in
/// bare brackets; `None` for any other type, which renders whole.
fn sequence_desc_kind(tcx: &TyCtxt, ty: Ty, method: &str) -> Option<PrintKind> {
    match tcx.kind_of(ty) {
        TyKind::Slice(elem) => value_descriptor(tcx, *elem, method).map(PrintKind::SliceDesc),
        TyKind::Vec(_) => value_descriptor(tcx, ty, method).map(PrintKind::Desc),
        _ => None,
    }
}

fn flat_print_kind(body: &Body, tcx: &TyCtxt, operand: &Operand) -> PrintKind {
    match operand {
        Operand::Const(ConstValue::Str(_)) => PrintKind::StrPtr,
        Operand::Const(ConstValue::Int(_)) => PrintKind::Int,
        Operand::Const(ConstValue::Float(_)) => PrintKind::Float,
        Operand::Const(ConstValue::Bool(_)) => PrintKind::Bool,
        Operand::Const(ConstValue::Char(_)) => PrintKind::Char,
        Operand::Const(ConstValue::Unit) => PrintKind::Int,
        Operand::Copy(place) => {
            let ty = tcx.peel_nominal(resolve_place_ty(tcx, body, place));
            // A shared reference to a string, sequence, map, tuple, or array
            // carries the same word as the value it names, so it renders as
            // that value.
            let ty = match tcx.kind_of(ty) {
                TyKind::Ref {
                    inner,
                    mutability: gossamer_types::Mutbl::Not,
                } if matches!(
                    tcx.kind_of(*inner),
                    TyKind::String
                        | TyKind::Vec(_)
                        | TyKind::Slice(_)
                        | TyKind::HashMap { .. }
                        | TyKind::Tuple(_)
                        | TyKind::Array { .. }
                ) =>
                {
                    tcx.peel_nominal(*inner)
                }
                _ => ty,
            };
            // An `f32` inside a tuple, map, or carrier renders through the
            // leaf tag the descriptor walk carries. A flat sequence of them
            // renders through the float formatter, which reads the width.
            let flat_f32 = matches!(
                tcx.kind_of(ty),
                TyKind::Array { elem, .. }
                    | TyKind::Simd { elem, .. }
                    | TyKind::Vec(elem)
                    | TyKind::Slice(elem)
                    if matches!(tcx.kind_of(*elem), TyKind::Float(gossamer_types::FloatTy::F32))
            );
            if !matches!(tcx.kind_of(ty), TyKind::Float(_)) && !flat_f32 && holds_f32(tcx, ty) {
                return PrintKind::Unsupported("a value holding an f32");
            }
            // A 128-bit integer inside another value renders through the
            // same descriptor walk; the integer itself, or a reference to it,
            // renders through its own concat entry.
            let wide_scalar = tcx.is_wide_int(ty)
                || matches!(tcx.kind_of(ty), TyKind::Ref { inner, .. } if tcx.is_wide_int(*inner));
            // An `Option` / `Result` whose arms are scalars renders through
            // the payload helper, which reads a boxed 128-bit payload.
            let scalar_carrier = matches!(
                tcx.kind_of(ty),
                TyKind::Adt { def, substs }
                    if (def.local == u32::MAX || def.local == u32::MAX - 1)
                        && substs.types().iter().all(|t| debug_payload_kind(tcx, *t).is_some())
            );
            // A user type renders through its own `fmt`, which reaches each
            // field; a sequence of 128-bit integers has a formatter of its own.
            let user_type =
                matches!(tcx.kind_of(ty), TyKind::Adt { def, .. } if def.local < u32::MAX - 64);
            let wide_seq = matches!(
                tcx.kind_of(ty),
                TyKind::Vec(elem) | TyKind::Slice(elem) if tcx.is_wide_int(*elem)
            );
            if !wide_scalar && !scalar_carrier && !user_type && !wide_seq && holds_wide(tcx, ty) {
                return PrintKind::Unsupported("a value holding a 128-bit integer");
            }
            // A container renders through its own runtime shim whether the
            // local carries the container's type or the bare i64 handle the
            // constructor returned.
            if let TyKind::Adt { def, substs } = tcx.kind_of(ty)
                && let Some(sym) = container_format_symbol(def.local)
            {
                // The shim reads each element as one integer word. An
                // element of any other shape needs the descriptor stream
                // this tier does not emit, so the body runs on the VM
                // rather than printing the slot as a number.
                let elem = substs.types().first().copied();
                if elem.is_some_and(|elem| {
                    !matches!(tcx.kind_of(peel_refs(tcx, elem)), TyKind::Int(_))
                }) {
                    return PrintKind::Unsupported("container element needs a descriptor");
                }
                return PrintKind::HandleFormat(sym);
            }
            match tcx.kind_of(ty) {
                TyKind::Bool => PrintKind::Bool,
                TyKind::Char => PrintKind::Char,
                TyKind::Int(int_ty) => {
                    // A runtime container the MIR types as its bare i64
                    // handle renders through the container's own shim,
                    // not as the pointer value.
                    if place.projection.is_empty()
                        && let Some(kind) = container_handle_print_kind(body, tcx, place.local)
                    {
                        return kind;
                    }
                    // A value's declared width decides how it reads: a
                    // `u64` / `usize` spans the whole unsigned range, so
                    // one at or above `i64::MAX` prints as its own
                    // decimal rather than the negative the same slot
                    // spells. Every narrower int is signed at runtime and
                    // prints signed; `u128` keeps the unsigned printer
                    // outright.
                    if matches!(int_ty, IntTy::U64 | IntTy::Usize | IntTy::U128) {
                        PrintKind::Uint
                    } else {
                        PrintKind::Int
                    }
                }
                // `time::Duration` / `time::Instant` are transparent
                // `i64`s; print the millisecond count they carry.
                TyKind::Unit | TyKind::Never => PrintKind::Unit,
                TyKind::Duration | TyKind::Instant => PrintKind::Int,
                // A format site names an `f32` directly only through a type
                // parameter; its single-precision digits come from the
                // renderer the other tiers call (`PrintKind::F32Text`).
                TyKind::Float(gossamer_types::FloatTy::F32) => {
                    PrintKind::Unsupported("an f32 through a type parameter")
                }
                TyKind::Float(_) => PrintKind::Float,
                TyKind::String | TyKind::Ref { .. } => PrintKind::StrPtr,
                // `Var(_)` means the typechecker did not resolve
                // this operand's type. The dominant producer of
                // unresolved-typed locals that flow into println
                // is `__concat` (whose return type is currently
                // not pinned by the typechecker - it returns a
                // String pointer at runtime). Falling back to
                // StrPtr keeps `println!("a={n}")` correct;
                // falling back to Int (the previous default)
                // re-prints the empty-string pointer as a giant
                // integer.
                TyKind::Var(_) => PrintKind::StrPtr,
                // Aggregate / collection / variant-typed values
                // need a Display impl to print sensibly. The
                // compiled tier doesn't dispatch user-defined
                // Display, and silently printing a stack
                // pointer (the previous behavior) is a footgun.
                // Refuse loudly so the user knows to call
                // `format!("{x:?}")` or write their own
                // stringification.
                TyKind::Tuple(_) => {
                    if let Some(stream) = packed_tuple_stream(tcx, ty) {
                        PrintKind::PackedTuple(stream)
                    } else if tuple_tags(tcx, body, operand).is_some() {
                        PrintKind::Tuple
                    } else {
                        PrintKind::Unsupported("tuple")
                    }
                }
                // Fixed-size arrays: flat slot storage. The runtime
                // helpers that print `VecI64` / `VecF64` / etc. read
                // a `*mut GosVec` header, but a fixed array is just
                // a stack slot of `N * elem_bytes`. Routing fixed
                // arrays through the same Vec print kind works
                // because `nums` ends up as a `*mut GosVec` after
                // the typed-array promotion (`BuildIntArray` etc.)
                // - without this, `let nums = [1, 2, 3]; println!
                // ("{:?}", nums)` printed `<value>` even though
                // the array is fully typed and the helper exists.
                TyKind::Array { elem, len } | TyKind::Simd { elem, lanes: len } => {
                    let n = i64::try_from(len.to_usize()).unwrap_or(0);
                    match tcx.kind_of(*elem) {
                        TyKind::Int(IntTy::U64 | IntTy::Usize) => PrintKind::ArrU64(n),
                        TyKind::Int(_) => PrintKind::ArrI64(n),
                        TyKind::Float(gossamer_types::FloatTy::F32) => PrintKind::ArrF32(n),
                        TyKind::Float(_) => PrintKind::ArrF64(n),
                        TyKind::Bool => PrintKind::ArrBool(n),
                        TyKind::String => PrintKind::ArrString(n),
                        // Nested fixed array: rows are inline (N * M
                        // contiguous slots), so the formatter takes both
                        // static lengths.
                        TyKind::Array {
                            elem: inner_elem,
                            len: inner_len,
                        } => {
                            let m = i64::try_from(inner_len.to_usize()).unwrap_or(0);
                            match tcx.kind_of(*inner_elem) {
                                TyKind::Int(IntTy::U64 | IntTy::Usize) => {
                                    PrintKind::Unsupported("unsigned nested array")
                                }
                                TyKind::Int(_) => PrintKind::ArrArrI64(n, m),
                                TyKind::Float(_) => PrintKind::ArrArrF64(n, m),
                                TyKind::Bool => PrintKind::ArrArrBool(n, m),
                                _ => PrintKind::Unsupported("nested array"),
                            }
                        }
                        _ => PrintKind::Unsupported("array"),
                    }
                }
                // A slice renders in bare brackets over the same runtime
                // object a `Vec` carries, so it wraps the `Vec` kind rather
                // than naming a parallel set of its own.
                TyKind::Slice(elem) => {
                    let inner = match tcx.kind_of(*elem) {
                        TyKind::Int(int) if int.is_wide() => {
                            PrintKind::VecWide(*int == IntTy::U128)
                        }
                        TyKind::Int(IntTy::U64 | IntTy::Usize) => PrintKind::VecUint,
                        TyKind::Int(_) => PrintKind::VecI64,
                        TyKind::Float(_) => PrintKind::VecF64,
                        TyKind::Bool => PrintKind::VecBool,
                        TyKind::String => PrintKind::VecString,
                        TyKind::Vec(inner) => match tcx.kind_of(*inner) {
                            TyKind::Int(IntTy::U64 | IntTy::Usize) => {
                                PrintKind::Unsupported("unsigned nested slice")
                            }
                            TyKind::Int(_) => PrintKind::VecVecI64,
                            TyKind::String => PrintKind::VecVecString,
                            _ => PrintKind::Unsupported("nested slice"),
                        },
                        TyKind::Tuple(_) => vec_tuple_kind(tcx, *elem, "slice"),
                        _ => PrintKind::Unsupported("slice"),
                    };
                    match inner {
                        PrintKind::Unsupported(reason) => PrintKind::Unsupported(reason),
                        kind => PrintKind::Seq(Box::new(kind)),
                    }
                }
                TyKind::Vec(elem) => match tcx.kind_of(*elem) {
                    TyKind::Int(int) if int.is_wide() => PrintKind::VecWide(*int == IntTy::U128),
                    TyKind::Int(IntTy::U64 | IntTy::Usize) => PrintKind::VecUint,
                    TyKind::Int(_) => PrintKind::VecI64,
                    TyKind::Float(_) => PrintKind::VecF64,
                    TyKind::Bool => PrintKind::VecBool,
                    TyKind::String => PrintKind::VecString,
                    TyKind::Vec(inner) => match tcx.kind_of(*inner) {
                        TyKind::Int(IntTy::U64 | IntTy::Usize) => {
                            PrintKind::Unsupported("unsigned nested Vec")
                        }
                        TyKind::Int(_) => PrintKind::VecVecI64,
                        TyKind::String => PrintKind::VecVecString,
                        _ => PrintKind::Unsupported("nested Vec"),
                    },
                    TyKind::Tuple(_) => vec_tuple_kind(tcx, *elem, "Vec"),
                    _ => PrintKind::Unsupported("Vec"),
                },
                TyKind::Iterator(_) | TyKind::Range(_) => PrintKind::Unsupported("iterator"),
                TyKind::HashMap { key, value, .. } => {
                    let unsigned_tag = |ty: Ty| {
                        let mut peeled = ty;
                        while let TyKind::Ref { inner, .. } = tcx.kind_of(peeled) {
                            peeled = *inner;
                        }
                        u8::from(matches!(
                            tcx.kind_of(peeled),
                            TyKind::Int(IntTy::U64 | IntTy::Usize)
                        ))
                    };
                    if !(map_kv_supported(tcx, *key) && map_kv_supported(tcx, *value)) {
                        PrintKind::Unsupported("HashMap")
                    } else if unsigned_tag(*key) == 1 || unsigned_tag(*value) == 1 {
                        PrintKind::MapTagged(unsigned_tag(*key), unsigned_tag(*value))
                    } else {
                        PrintKind::Map
                    }
                }
                TyKind::Sender(_) | TyKind::Receiver(_) | TyKind::JoinHandle(_) => {
                    PrintKind::Unsupported("channel")
                }
                TyKind::JsonValue => PrintKind::JsonValue,
                TyKind::DynValue => PrintKind::DynValue,
                // `{:?}` of a built-in by-value enum (`Option` def `u32::MAX-1`,
                // `Result` def `u32::MAX`) with scalar / String payloads -
                // rendered via the runtime debug helper. User structs / enums
                // with a derived fmt are routed before reaching here.
                TyKind::Adt { def, substs }
                    if def.local == u32::MAX || def.local == u32::MAX - 1 =>
                {
                    let tys = substs.types();
                    if def.local == u32::MAX - 1 {
                        match tys.first().and_then(|t| debug_payload_kind(tcx, *t)) {
                            Some(k) => PrintKind::Option(k),
                            None => PrintKind::Unsupported("struct or enum"),
                        }
                    } else {
                        match (
                            tys.first().and_then(|t| debug_payload_kind(tcx, *t)),
                            tys.get(1).and_then(|t| debug_payload_kind(tcx, *t)),
                        ) {
                            (Some(ok), Some(err)) => PrintKind::Result(ok, err),
                            _ => PrintKind::Unsupported("struct or enum"),
                        }
                    }
                }
                TyKind::Adt { def, .. }
                    if def.local == u32::MAX - 7 || def.local == u32::MAX - 18 =>
                {
                    typed_set_print_kind(tcx, ty).unwrap_or(PrintKind::Unsupported("set"))
                }
                TyKind::Adt { .. } => PrintKind::Unsupported("struct or enum"),
                TyKind::Closure { .. } => PrintKind::Unsupported("closure"),
                TyKind::FnDef { .. } | TyKind::FnPtr(_) | TyKind::FnTrait(_) => {
                    PrintKind::Unsupported("function")
                }
                TyKind::Dyn(_) => PrintKind::Unsupported("dyn Trait"),
                TyKind::DynError => PrintKind::ErrorMessage,
                TyKind::Param { .. }
                | TyKind::Projection { .. }
                | TyKind::Alias { .. }
                | TyKind::Error => PrintKind::Unsupported("opaque type"),
                TyKind::Nominal { .. } => unreachable!("nominal aliases are peeled above"),
            }
        }
        Operand::FnRef { .. } => PrintKind::Unsupported("function"),
    }
}

pub(super) fn operand_is_string(tcx: &TyCtxt, body: &Body, operand: &Operand) -> bool {
    match operand {
        // After copy-propagation, string locals may be substituted with
        // Const(Str(...)) inline. These are always strings.
        Operand::Const(gossamer_mir::ConstValue::Str(_)) => return true,
        Operand::Copy(p) => {
            let ty = resolve_place_ty(tcx, body, p);
            return match tcx.kind_of(ty) {
                TyKind::String => true,
                TyKind::Ref { inner, .. } => matches!(tcx.kind_of(*inner), TyKind::String),
                _ => false,
            };
        }
        _ => {}
    }
    false
}

pub(super) fn operand_is_char(body: &Body, tcx: &TyCtxt, op: &Operand) -> bool {
    match op {
        Operand::Const(ConstValue::Char(_)) => true,
        Operand::Copy(p) => matches!(tcx.kind_of(body.local_ty(p.local)), TyKind::Char),
        _ => false,
    }
}

/// True for a user-declared struct ADT: not an enum, not an `Option` /
/// `Result` carrier, and not one of the opaque stdlib heap-blob handles whose
/// `DefId` sits in the `u32::MAX - 16 ..= u32::MAX` sentinel range.
fn is_user_struct_adt(tcx: &TyCtxt, ty: Ty) -> bool {
    matches!(
        tcx.kind_of(ty),
        TyKind::Adt { def, substs }
            if def.local < u32::MAX - 16
                && !tcx.is_inline_enum_ty(ty)
                && tcx.adt_field_tys(*def, substs).is_some()
    )
}

pub(super) fn operand_aggregate_slots(body: &Body, tcx: &TyCtxt, op: &Operand) -> Option<u32> {
    match op {
        Operand::Copy(place) if place.projection.is_empty() => {
            let ty = body.local_ty(place.local);
            // `Option` / `Result` carriers are two-word *values* (i128
            // SSA), not address-backed aggregates - callers must not
            // take their address and word-copy through it.
            if is_carrier_ty(tcx, ty) {
                return None;
            }
            if matches!(
                tcx.kind_of(ty),
                TyKind::Tuple(_) | TyKind::Adt { .. } | TyKind::Array { .. }
            ) {
                let slots = type_slot_count(tcx, ty);
                // MIR treats an aggregate as address-is-value at every
                // width, so a one-field struct, a one-element tuple, and a
                // one-element array are each handed over as the address of
                // their backing storage - the consumer memcpys the single
                // slot. Reading the local as a scalar word instead would
                // hand over the storage pointer as if it were the field. An
                // opaque stdlib heap-blob handle (`def.local` in the
                // `u32::MAX - 16 ..= u32::MAX` sentinel range) genuinely is
                // a pointer word, so it stays by value.
                if tcx.elem_is_addressed_aggregate(ty) {
                    return Some(slots.max(1));
                }
            }
            None
        }
        _ => None,
    }
}

pub(super) fn operand_cabi_ty(
    operand: &Operand,
    body: &Body,
    tcx: &TyCtxt,
    ptr_ty: ir::Type,
) -> ir::Type {
    match operand {
        Operand::Copy(place) => {
            mir_ty_to_cabi(tcx, body.local_ty(place.local), ptr_ty).unwrap_or(types::I64)
        }
        Operand::Const(value) => match value {
            ConstValue::Bool(_) => types::I8,
            ConstValue::Float(_) => types::F64,
            ConstValue::Char(_) => types::I32,
            ConstValue::Str(_) => ptr_ty,
            _ => types::I64,
        },
        Operand::FnRef { .. } => ptr_ty,
    }
}
