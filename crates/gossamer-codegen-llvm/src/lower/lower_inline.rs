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
#![forbid(unsafe_code)]
use super::*;
use std::collections::HashMap;
use std::fmt::Write as _;

use crate::BuildError;
use anyhow::Result;
use gossamer_abi as abi;
use gossamer_mir::{BasicBlock, Body, ConstValue, Operand, Place, Projection, UnOp};
use gossamer_types::{FloatTy, IntTy, Ty, TyCtxt, TyKind};

/// The width one Vec element occupies, as an indexed access sees it.
/// How a vector of a packing element type holds each element when its
/// header records the packed width.
#[derive(Clone, Copy)]
enum PackedElem {
    /// A narrow integer of `width` bytes, extended by its signedness.
    Int { width: u32, signed: bool },
    /// A four-byte `f32`, widened to the `f64` that carries it.
    F32,
}

impl PackedElem {
    /// Bytes one element takes in a vector built packed.
    fn width(self) -> u32 {
        match self {
            PackedElem::Int { width, .. } => width,
            PackedElem::F32 => 4,
        }
    }
}

/// The scalar element an inline `Vec::swap` or `Vec::pop` accesses.
#[derive(Clone, Copy)]
pub(crate) enum ScalarShape {
    /// Eight bytes, settled by the element type.
    Word,
    /// One byte, settled by the element type.
    Byte,
    /// A scalar that packs to this many bytes.
    Narrow(u32),
}

enum ElemStride {
    /// Eight bytes, settled by the element type.
    Word,
    /// One byte, settled by the element type.
    Byte,
    /// A packing element type, at its own width.
    Narrow(PackedElem),
    /// The width the header records, named by an SSA value.
    Header(String),
}

/// How a slot container's back push hands its element over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DequePushElem {
    /// The address of the element's slots, which the push copies from.
    Slots,
    /// A one-word scalar passed by value.
    Word,
}

impl<'a> Lowerer<'a> {
    /// Inline fast path for `gos_rt_stream_write_byte(stream, b)`.
    ///
    /// The stdout case dominates the fasta benchmark (50M+
    /// calls). Going through an FFI call for every byte spends
    /// hundreds of millions of nanoseconds in PLT + stack-frame
    /// setup alone. Inlining the buffer-append (load len,
    /// bounds check, store byte, increment len) cuts those
    /// hot-loop calls down to ~5 instructions each.
    ///
    /// Shape:
    /// ```llvm
    ///   %fd = load i32, ptr %stream
    ///   %is_stdout = icmp eq i32 %fd, 1
    ///   br i1 %is_stdout, label %fast_check, label %slow
    /// fast_check:
    ///   %len = load i64, ptr @GOS_RT_STDOUT_LEN
    ///   %full = icmp uge i64 %len, 8192
    ///   br i1 %full, label %slow, label %append
    /// append:
    ///   %dst = getelementptr i8, ptr @GOS_RT_STDOUT_BYTES, i64 %len
    ///   %byte = trunc i64 %b to i8
    ///   store i8 %byte, ptr %dst
    ///   %newlen = add i64 %len, 1
    ///   store i64 %newlen, ptr @GOS_RT_STDOUT_LEN
    ///   br label %end
    /// slow:
    ///   call void @gos_rt_stream_write_byte_slow(ptr %stream, i64 %b)
    ///   br label %end
    /// end:
    /// ```
    pub(crate) fn lower_stream_write_byte_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        for sym in [
            "gos_rt_stdout_acquire",
            "gos_rt_stdout_release",
            "gos_rt_stream_write_byte",
        ] {
            declare_rt(&mut self.runtime_refs, sym);
        }
        let stream_v = self.lower_operand(&args[0])?;
        let byte_v = self.lower_operand(&args[1])?;
        // Suffix to keep block labels unique within a function.
        let suffix = self.next_ssa;
        self.next_ssa += 1;
        let fast_check = format!("wb_check_{suffix}");
        let append = format!("wb_append_{suffix}");
        let slow = format!("wb_slow_{suffix}");
        let end = format!("wb_end_{suffix}");

        // Read fd and route stdout (fd==1) to the fast path.
        // `!invariant.load` tells LLVM the fd field of a stream
        // never changes after construction (every stream the
        // runtime exposes is a static `&STREAM_*`), so the load
        // can be hoisted out of containing loops. Without the
        // hint LLVM keeps a per-iteration `cmpl $1, (%stream)`
        // which is the hot path of fasta's inner loop.
        let fd = self.fresh();
        writeln!(
            self.out,
            "  {fd} = load i32, ptr {stream_v}, !invariant.load !0"
        )
        .unwrap();
        let is_stdout = self.fresh();
        writeln!(self.out, "  {is_stdout} = icmp eq i32 {fd}, 1").unwrap();
        writeln!(
            self.out,
            "  br i1 {is_stdout}, label %{fast_check}, label %{slow}"
        )
        .unwrap();

        // fast_check: bounds-check the buffer. Take the
        // process-global stdout lock first so this thread's
        // load+store on `@GOS_RT_STDOUT_LEN` cannot tear against
        // a concurrent goroutine on another worker thread.
        // `gos_rt_stdout_acquire` / `_release` wrap a
        // `parking_lot::RawMutex`; uncontended cost is ~10 ns.
        writeln!(self.out, "{fast_check}:").unwrap();
        writeln!(self.out, "  call void @gos_rt_stdout_acquire()").unwrap();
        let len = self.fresh();
        writeln!(self.out, "  {len} = load i64, ptr @GOS_RT_STDOUT_LEN").unwrap();
        let full = self.fresh();
        writeln!(self.out, "  {full} = icmp uge i64 {len}, 8192").unwrap();
        // On overflow we still hold the lock - release before
        // routing to the slow call path so the slow path can
        // re-acquire through the safe Rust guard.
        let full_release = format!("wb_full_rel_{suffix}");
        writeln!(
            self.out,
            "  br i1 {full}, label %{full_release}, label %{append}"
        )
        .unwrap();
        writeln!(self.out, "{full_release}:").unwrap();
        writeln!(self.out, "  call void @gos_rt_stdout_release()").unwrap();
        writeln!(self.out, "  br label %{slow}").unwrap();

        // append: store the byte at bytes[len], bump len, release.
        writeln!(self.out, "{append}:").unwrap();
        let dst = self.fresh();
        writeln!(
            self.out,
            "  {dst} = getelementptr i8, ptr @GOS_RT_STDOUT_BYTES, i64 {len}"
        )
        .unwrap();
        let byte_8 = self.fresh();
        writeln!(self.out, "  {byte_8} = trunc i64 {byte_v} to i8").unwrap();
        writeln!(self.out, "  store i8 {byte_8}, ptr {dst}").unwrap();
        let newlen = self.fresh();
        writeln!(self.out, "  {newlen} = add i64 {len}, 1").unwrap();
        writeln!(self.out, "  store i64 {newlen}, ptr @GOS_RT_STDOUT_LEN").unwrap();
        writeln!(self.out, "  call void @gos_rt_stdout_release()").unwrap();
        writeln!(self.out, "  br label %{end}").unwrap();

        // slow: full-call path. The runtime helper acquires the
        // lock itself through the safe `StdoutGuard`.
        writeln!(self.out, "{slow}:").unwrap();
        writeln!(
            self.out,
            "  call void @gos_rt_stream_write_byte(ptr {stream_v}, i64 {byte_v})"
        )
        .unwrap();
        writeln!(self.out, "  br label %{end}").unwrap();

        // Merge.
        writeln!(self.out, "{end}:").unwrap();
        // Destination is `()`; nothing to store.
        let _ = destination;
        match target {
            Some(t) => writeln!(self.out, "  br label %bb{}", t.as_u32()).unwrap(),
            None => writeln!(self.out, "  unreachable").unwrap(),
        }
        Ok(())
    }

    /// Inline fast path for `gos_rt_heap_i64_set(v, idx,
    /// val)`. The `GosI64Vec` is laid out as
    /// `{ i64 len; ptr data }` (8-byte aligned); we load
    /// `data` from offset 8, index it by `idx`, store `val`.
    /// Null vec / out-of-range `idx` -> no-op (see body comment),
    /// matching the `gos_rt_heap_i64_set` shim.
    pub(crate) fn lower_heap_i64_set_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        let v = self.lower_operand(&args[0])?;
        let idx = self.lower_operand(&args[1])?;
        // The inline bounds check and address math operate on i64; widen a
        // narrow-typed index (`u8`/`u16`/`u32`/`i8`/`i16`/`i32`) first so the
        // emitted `icmp i64` / `mul i64` don't reference an i32 SSA value.
        let idx = self.widen_to_i64(&args[1], &idx);
        let val = self.lower_operand(&args[2])?;
        // Null vec / out-of-range idx -> no-op, matching the
        // `gos_rt_heap_i64_set` shim. Without this guard an
        // out-of-range index stored into arbitrary heap memory.
        let s = self.next_ssa;
        self.next_ssa += 1;
        let (check, store_b, cont) = (
            format!("hs_check_{s}"),
            format!("hs_store_{s}"),
            format!("hs_cont_{s}"),
        );
        let isnull = self.fresh();
        writeln!(self.out, "  {isnull} = icmp eq ptr {v}, null").unwrap();
        writeln!(self.out, "  br i1 {isnull}, label %{cont}, label %{check}").unwrap();
        writeln!(self.out, "{check}:").unwrap();
        let len = self.fresh();
        writeln!(self.out, "  {len} = load i64, ptr {v}{TBAA_HEADER}").unwrap();
        // One unsigned compare catches both `idx < 0` (wraps to a huge
        // unsigned value, >= len) and `idx >= len`. A `GosVec` length is
        // always non-negative, so `(idx as u64) >= (len as u64)` is exactly
        // `idx < 0 || idx >= len`. LLVM can't fold the two signed compares
        // into this itself - `len` is a runtime load it can't prove >= 0.
        let bad = self.fresh();
        writeln!(self.out, "  {bad} = icmp uge i64 {idx}, {len}").unwrap();
        writeln!(self.out, "  br i1 {bad}, label %{cont}, label %{store_b}").unwrap();
        writeln!(self.out, "{store_b}:").unwrap();
        let data_ptr_addr = self.fresh();
        writeln!(
            self.out,
            "  {data_ptr_addr} = getelementptr i8, ptr {v}, i64 8"
        )
        .unwrap();
        let data = self.fresh();
        writeln!(
            self.out,
            "  {data} = load ptr, ptr {data_ptr_addr}{TBAA_HEADER}"
        )
        .unwrap();
        let dst = self.fresh();
        writeln!(
            self.out,
            "  {dst} = getelementptr i64, ptr {data}, i64 {idx}"
        )
        .unwrap();
        writeln!(self.out, "  store i64 {val}, ptr {dst}{TBAA_DATA}").unwrap();
        writeln!(self.out, "  br label %{cont}").unwrap();
        writeln!(self.out, "{cont}:").unwrap();
        let _ = destination;
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Inline fast path for `gos_rt_heap_i64_get(v, idx) ->
    /// i64`. Mirror of `lower_heap_i64_set_inline`.
    pub(crate) fn lower_heap_i64_get_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        let v = self.lower_operand(&args[0])?;
        let idx = self.lower_operand(&args[1])?;
        // The inline bounds check and address math operate on i64; widen a
        // narrow-typed index (`u8`/`u16`/`u32`/`i8`/`i16`/`i32`) first so the
        // emitted `icmp i64` / `mul i64` don't reference an i32 SSA value.
        let idx = self.widen_to_i64(&args[1], &idx);
        // Null vec / out-of-range idx -> 0, matching the
        // `gos_rt_heap_i64_get` shim. Without this guard an
        // out-of-range index read arbitrary heap memory.
        let is_unit_dest = is_unit(self.tcx, self.body.local_ty(destination.local));
        let slot = local_slot(destination.local);
        let s = self.next_ssa;
        self.next_ssa += 1;
        let (check, load_b, dflt, cont) = (
            format!("hg_check_{s}"),
            format!("hg_load_{s}"),
            format!("hg_dflt_{s}"),
            format!("hg_cont_{s}"),
        );
        let isnull = self.fresh();
        writeln!(self.out, "  {isnull} = icmp eq ptr {v}, null").unwrap();
        writeln!(self.out, "  br i1 {isnull}, label %{dflt}, label %{check}").unwrap();
        writeln!(self.out, "{check}:").unwrap();
        let len = self.fresh();
        writeln!(self.out, "  {len} = load i64, ptr {v}{TBAA_HEADER}").unwrap();
        // One unsigned compare catches both `idx < 0` (wraps to a huge
        // unsigned value, >= len) and `idx >= len`. A `GosVec` length is
        // always non-negative, so `(idx as u64) >= (len as u64)` is exactly
        // `idx < 0 || idx >= len`. LLVM can't fold the two signed compares
        // into this itself - `len` is a runtime load it can't prove >= 0.
        let bad = self.fresh();
        writeln!(self.out, "  {bad} = icmp uge i64 {idx}, {len}").unwrap();
        writeln!(self.out, "  br i1 {bad}, label %{dflt}, label %{load_b}").unwrap();
        writeln!(self.out, "{load_b}:").unwrap();
        let data_ptr_addr = self.fresh();
        writeln!(
            self.out,
            "  {data_ptr_addr} = getelementptr i8, ptr {v}, i64 8"
        )
        .unwrap();
        let data = self.fresh();
        writeln!(
            self.out,
            "  {data} = load ptr, ptr {data_ptr_addr}{TBAA_HEADER}"
        )
        .unwrap();
        let src = self.fresh();
        writeln!(
            self.out,
            "  {src} = getelementptr i64, ptr {data}, i64 {idx}"
        )
        .unwrap();
        let val = self.fresh();
        writeln!(self.out, "  {val} = load i64, ptr {src}{TBAA_DATA}").unwrap();
        if !is_unit_dest {
            writeln!(self.out, "  store i64 {val}, ptr {slot}").unwrap();
        }
        writeln!(self.out, "  br label %{cont}").unwrap();
        writeln!(self.out, "{dflt}:").unwrap();
        if !is_unit_dest {
            writeln!(self.out, "  store i64 0, ptr {slot}").unwrap();
        }
        writeln!(self.out, "  br label %{cont}").unwrap();
        writeln!(self.out, "{cont}:").unwrap();
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Coerce a GosVec operand to an LLVM `ptr` value.
    pub(crate) fn vec_operand_ptr(&mut self, op: &Operand) -> Result<String, BuildError> {
        let v = self.lower_operand(op)?;
        let ty = self.operand_llvm_ty(op);
        if ty == "ptr" {
            Ok(v)
        } else {
            let tmp = self.fresh();
            writeln!(self.out, "  {tmp} = inttoptr {ty} {v} to ptr").unwrap();
            Ok(tmp)
        }
    }

    /// True when `op` is a Vec/Slice whose element provably occupies an
    /// 8-byte stride in every construction path: word-width ints and
    /// `f64` (`elem_bytes_of` maps them to 8, and every runtime
    /// constructor that returns such a vec passes 8). Byte buffers
    /// (`Vec<u8>` from `fs::read` / `crypto::rand_bytes` / HTTP
    /// `raw_bytes`) and `Vec<bool>` are stride 1, so anything narrower
    /// keeps the header-driven element-size load in the get/set paths.
    /// Whether `op` is a vector whose element is a `Set`, a deque, or a heap:
    /// a handle the vector owns a copy of per slot.
    pub(crate) fn vec_operand_has_handle_container_elem(&self, op: &Operand) -> bool {
        let Operand::Copy(pl) = op else {
            return false;
        };
        let mut ty = self.place_leaf_ty(pl);
        while let Some(TyKind::Ref { inner, .. }) = self.tcx.kind(ty) {
            ty = *inner;
        }
        let Some(TyKind::Vec(elem) | TyKind::Slice(elem)) = self.tcx.kind(ty) else {
            return false;
        };
        matches!(
            self.tcx.kind(*elem),
            Some(TyKind::Adt { def, .. })
                if [u32::MAX - 7, u32::MAX - 18, u32::MAX - 19, u32::MAX - 28, u32::MAX - 30,
                    u32::MAX - 31, u32::MAX - 32]
                    .contains(&def.local)
        )
    }

    pub(crate) fn vec_operand_has_word_elem(&self, op: &Operand) -> bool {
        let Operand::Copy(pl) = op else {
            return false;
        };
        let mut ty = self.place_leaf_ty(pl);
        while let Some(TyKind::Ref { inner, .. }) = self.tcx.kind(ty) {
            ty = *inner;
        }
        let elem = match self.tcx.kind(ty) {
            Some(TyKind::Vec(e) | TyKind::Slice(e)) => *e,
            _ => return false,
        };
        matches!(
            self.tcx.kind(elem),
            Some(
                TyKind::Int(IntTy::I64 | IntTy::Isize | IntTy::U64 | IntTy::Usize)
                    | TyKind::Float(FloatTy::F64)
                    | TyKind::Vec(_)
                    | TyKind::Slice(_)
            )
        )
    }

    /// The width a vector of `op`'s element type is built with and whether
    /// its value is signed, for an element type that packs narrower than a
    /// word. A vector a runtime shim builds may still hold such elements as
    /// words, so an access compares this width with the header's.
    fn vec_operand_narrow_elem(&self, op: &Operand) -> Option<PackedElem> {
        let Operand::Copy(pl) = op else {
            return None;
        };
        let mut ty = self.place_leaf_ty(pl);
        while let Some(TyKind::Ref { inner, .. }) = self.tcx.kind(ty) {
            ty = *inner;
        }
        let elem = match self.tcx.kind(ty) {
            Some(TyKind::Vec(e) | TyKind::Slice(e)) => *e,
            _ => return None,
        };
        if self.tcx.vec_packs_f32(elem) {
            return Some(PackedElem::F32);
        }
        self.tcx
            .vec_narrow_scalar(elem)
            .map(|(width, signed)| PackedElem::Int { width, signed })
    }

    /// Loads the element at `ea` of a vector whose header records the width
    /// `eb`, as a word: a byte when the header records one and a word
    /// otherwise. An element type that packs narrower takes the constant
    /// stride of [`Self::emit_narrow_elem_load`] instead.
    fn emit_header_elem_load(&mut self, ea: &str, eb: &str, labels: &str) -> String {
        let (byte_b, word_b, join_b) = (
            format!("{labels}_narrow"),
            format!("{labels}_word"),
            format!("{labels}_join"),
        );
        let is_byte = self.fresh();
        writeln!(self.out, "  {is_byte} = icmp eq i64 {eb}, 1").unwrap();
        writeln!(
            self.out,
            "  br i1 {is_byte}, label %{byte_b}, label %{word_b}"
        )
        .unwrap();
        writeln!(self.out, "{byte_b}:").unwrap();
        let small = self.fresh();
        writeln!(self.out, "  {small} = load i8, ptr {ea}{TBAA_DATA}").unwrap();
        let widened = self.fresh();
        writeln!(self.out, "  {widened} = zext i8 {small} to i64").unwrap();
        writeln!(self.out, "  br label %{join_b}").unwrap();
        writeln!(self.out, "{word_b}:").unwrap();
        let word = self.fresh();
        writeln!(self.out, "  {word} = load i64, ptr {ea}{TBAA_DATA}").unwrap();
        writeln!(self.out, "  br label %{join_b}").unwrap();
        writeln!(self.out, "{join_b}:").unwrap();
        let loaded = self.fresh();
        writeln!(
            self.out,
            "  {loaded} = phi i64 [ {widened}, %{byte_b} ], [ {word}, %{word_b} ]"
        )
        .unwrap();
        loaded
    }

    /// The width the header of the vector at `vec_ptr` records, as an `i32`.
    fn vec_header_elem_bytes(&mut self, vec_ptr: &str) -> String {
        let eb_addr = self.fresh();
        writeln!(
            self.out,
            "  {eb_addr} = getelementptr i8, ptr {vec_ptr}, i64 16"
        )
        .unwrap();
        let eb = self.fresh();
        writeln!(self.out, "  {eb} = load i32, ptr {eb_addr}{TBAA_HEADER}").unwrap();
        eb
    }

    /// Checks, in a debug build, that the vector at `vec_ptr` holds its
    /// elements at `width` bytes, the width its packing element type gives
    /// every vector of it (`insert_narrow_vec_settles` narrows the ones a
    /// runtime shim builds). A release build indexes at that width unread.
    fn emit_packed_width_check(&mut self, vec_ptr: &str, width: u32) {
        if !matches!(crate::emit::opt_profile(), crate::emit::OptProfile::Debug) {
            return;
        }
        let s = self.next_ssa;
        self.next_ssa += 1;
        let (bad_b, ok_b) = (format!("pw_bad_{s}"), format!("pw_ok_{s}"));
        let eb = self.vec_header_elem_bytes(vec_ptr);
        let packed = self.fresh();
        writeln!(self.out, "  {packed} = icmp eq i32 {eb}, {width}").unwrap();
        writeln!(self.out, "  br i1 {packed}, label %{ok_b}, label %{bad_b}").unwrap();
        let cold_start = self.out.len();
        writeln!(self.out, "{bad_b}:").unwrap();
        self.emit_panic_site_line();
        declare_rt(&mut self.runtime_refs, "gos_rt_panic");
        let (label, _) = self
            .strings
            .borrow_mut()
            .intern("internal error: a vector of a packed element type holds whole words");
        writeln!(self.out, "  call void @gos_rt_panic(ptr {label})").unwrap();
        writeln!(self.out, "  unreachable").unwrap();
        self.mark_cold(cold_start);
        writeln!(self.out, "{ok_b}:").unwrap();
    }

    /// Loads element `idx` of a vector whose element type packs to `narrow`
    /// and whose data starts at `data`, as a word: the index scales by the
    /// type's constant width, which folds into the address.
    fn emit_narrow_elem_load(&mut self, data: &str, idx: &str, narrow: PackedElem) -> String {
        let width = narrow.width();
        let bits = width * 8;
        let off = self.fresh();
        writeln!(self.out, "  {off} = mul i64 {idx}, {width}").unwrap();
        let ea = self.elem_addr(data, &off);
        let small = self.fresh();
        let widened = self.fresh();
        match narrow {
            PackedElem::F32 => {
                // The word carries the `f64` holding the `f32`'s value.
                writeln!(self.out, "  {small} = load float, ptr {ea}{TBAA_DATA}").unwrap();
                let double = self.fresh();
                writeln!(self.out, "  {double} = fpext float {small} to double").unwrap();
                writeln!(self.out, "  {widened} = bitcast double {double} to i64").unwrap();
            }
            PackedElem::Int { signed, .. } => {
                let ext = if signed { "sext" } else { "zext" };
                writeln!(self.out, "  {small} = load i{bits}, ptr {ea}{TBAA_DATA}").unwrap();
                writeln!(self.out, "  {widened} = {ext} i{bits} {small} to i64").unwrap();
            }
        }
        widened
    }

    /// Stores the word `val` as element `idx` of the vector at `vec_ptr`,
    /// the counterpart of [`Self::emit_narrow_elem_load`]. The data pointer
    /// it reads is the one the access's dominating header read already
    /// loaded, which LLVM reuses.
    fn emit_narrow_elem_store(&mut self, vec_ptr: &str, idx: &str, val: &str, narrow: PackedElem) {
        let width = narrow.width();
        let bits = width * 8;
        let off = self.fresh();
        writeln!(self.out, "  {off} = mul i64 {idx}, {width}").unwrap();
        let ea = self.vec_elem_addr(vec_ptr, &off);
        let small = self.fresh();
        if matches!(narrow, PackedElem::F32) {
            let double = self.fresh();
            writeln!(self.out, "  {double} = bitcast i64 {val} to double").unwrap();
            writeln!(self.out, "  {small} = fptrunc double {double} to float").unwrap();
            writeln!(self.out, "  store float {small}, ptr {ea}{TBAA_DATA}").unwrap();
        } else {
            writeln!(self.out, "  {small} = trunc i64 {val} to i{bits}").unwrap();
            writeln!(self.out, "  store i{bits} {small}, ptr {ea}{TBAA_DATA}").unwrap();
        }
    }

    /// Stores the word `val` as the element at `ea` of a vector whose header
    /// records the width `eb`, at the width [`Self::emit_header_elem_load`]
    /// reads it with, then branches to `done`.
    fn emit_header_elem_store(&mut self, ea: &str, eb: &str, val: &str, labels: &str, done: &str) {
        let (byte_b, word_b) = (format!("{labels}_narrow"), format!("{labels}_word"));
        let is_byte = self.fresh();
        writeln!(self.out, "  {is_byte} = icmp eq i64 {eb}, 1").unwrap();
        writeln!(
            self.out,
            "  br i1 {is_byte}, label %{byte_b}, label %{word_b}"
        )
        .unwrap();
        writeln!(self.out, "{byte_b}:").unwrap();
        let small = self.fresh();
        writeln!(self.out, "  {small} = trunc i64 {val} to i8").unwrap();
        writeln!(self.out, "  store i8 {small}, ptr {ea}{TBAA_DATA}").unwrap();
        writeln!(self.out, "  br label %{done}").unwrap();
        writeln!(self.out, "{word_b}:").unwrap();
        writeln!(self.out, "  store i64 {val}, ptr {ea}{TBAA_DATA}").unwrap();
        writeln!(self.out, "  br label %{done}").unwrap();
    }

    /// True when the operand is a `Vec`/`[T]` whose element word is a handle
    /// the vector owns, so a store has to give back the share the slot held.
    /// Such a store goes through the runtime helper rather than the inline
    /// write.
    pub(crate) fn vec_operand_elem_owns_word(&self, op: &Operand) -> bool {
        let Operand::Copy(pl) = op else {
            return false;
        };
        let mut ty = self.place_leaf_ty(pl);
        while let Some(TyKind::Ref { inner, .. }) = self.tcx.kind(ty) {
            ty = *inner;
        }
        let elem = match self.tcx.kind(ty) {
            Some(TyKind::Vec(e) | TyKind::Slice(e)) => *e,
            _ => return false,
        };
        matches!(
            self.tcx.kind(elem),
            Some(
                TyKind::String
                    | TyKind::Vec(_)
                    | TyKind::Slice(_)
                    | TyKind::HashMap { .. }
                    | TyKind::JsonValue
            )
        ) || self.tcx.is_rc_managed(elem)
            || self.is_handle_container(elem)
    }

    /// Whether `ty` is a `Set` / `BTreeSet`, a deque, queue, or stack, or a
    /// heap: a table whose slot word the holding vector owns and copies.
    fn is_handle_container(&self, ty: gossamer_types::Ty) -> bool {
        const HANDLE_CONTAINER_DEFS: [u32; 7] = [
            u32::MAX - 7,
            u32::MAX - 18,
            u32::MAX - 19,
            u32::MAX - 28,
            u32::MAX - 30,
            u32::MAX - 31,
            u32::MAX - 32,
        ];
        matches!(self.tcx.kind(ty), Some(TyKind::Adt { def, .. })
            if HANDLE_CONTAINER_DEFS.contains(&def.local))
    }

    /// True when the operand is a `Vec`/`[T]` whose element type is statically
    /// `bool` - the only primitive stored at a 1-byte stride. Lets the inline
    /// get/set emit a constant-stride byte access (load/store `i8`) instead of
    /// loading `elem_bytes` from the header and branching on it per access.
    /// Type-erased vecs (unknown element) keep the dynamic-stride fallback.
    pub(crate) fn vec_operand_has_byte_elem(&self, op: &Operand) -> bool {
        let Operand::Copy(pl) = op else {
            return false;
        };
        let mut ty = self.place_leaf_ty(pl);
        while let Some(TyKind::Ref { inner, .. }) = self.tcx.kind(ty) {
            ty = *inner;
        }
        let elem = match self.tcx.kind(ty) {
            Some(TyKind::Vec(e) | TyKind::Slice(e)) => *e,
            _ => return false,
        };
        matches!(
            self.tcx.kind(elem),
            Some(TyKind::Bool | TyKind::Int(IntTy::U8))
        )
    }

    /// True when `op` is a `Vec` / slice whose length the header records at
    /// offset zero, so a `.len()` is that one load.
    ///
    /// Every `GosVec` keeps its length there whatever the element type. The
    /// one receiver that does not is the `env::args()` sentinel, whose length
    /// lives in the runtime's own `ARGS_LEN`; it is a `Vec<String>`, so a
    /// string element keeps the call that consults the sentinel.
    pub(crate) fn vec_operand_len_is_header(&self, op: &Operand) -> bool {
        let Operand::Copy(pl) = op else {
            return false;
        };
        let mut ty = self.place_leaf_ty(pl);
        while let Some(TyKind::Ref { inner, .. }) = self.tcx.kind(ty) {
            ty = *inner;
        }
        let elem = match self.tcx.kind(ty) {
            Some(TyKind::Vec(e) | TyKind::Slice(e)) => *e,
            _ => return false,
        };
        !matches!(self.tcx.kind(elem), Some(TyKind::String))
    }

    /// True when `op` is a Vec/Slice whose element is itself a
    /// Vec/Slice - an 8-byte heap-pointer slot. Indexing one returns
    /// the borrowed inner-vec pointer, a plain word load with no
    /// retain or copy, so the inline get applies even though the
    /// destination is `ptr`-typed.
    pub(crate) fn vec_operand_elem_is_vec(&self, op: &Operand) -> bool {
        let Operand::Copy(pl) = op else {
            return false;
        };
        let mut ty = self.place_leaf_ty(pl);
        while let Some(TyKind::Ref { inner, .. }) = self.tcx.kind(ty) {
            ty = *inner;
        }
        let elem = match self.tcx.kind(ty) {
            Some(TyKind::Vec(e) | TyKind::Slice(e)) => *e,
            _ => return false,
        };
        matches!(self.tcx.kind(elem), Some(TyKind::Vec(_) | TyKind::Slice(_)))
    }

    /// True when the operand is a `Vec`/`[T]` whose element is one counted
    /// handle word - a recursive enum node or an RC struct pointer - rather
    /// than an addressed aggregate or a two-word carrier. Reading one answers
    /// the word itself, which the inline load produces bit for bit.
    pub(crate) fn vec_operand_elem_is_counted_handle(&self, op: &Operand) -> bool {
        let Operand::Copy(pl) = op else {
            return false;
        };
        let mut ty = self.place_leaf_ty(pl);
        while let Some(TyKind::Ref { inner, .. }) = self.tcx.kind(ty) {
            ty = *inner;
        }
        let elem = match self.tcx.kind(ty) {
            Some(TyKind::Vec(e) | TyKind::Slice(e)) => *e,
            _ => return false,
        };
        self.tcx.is_rc_managed(elem)
            && !self.tcx.is_inline_enum_ty(elem)
            && !self.tcx.elem_is_addressed_aggregate(elem)
            && self.tcx.slot_bytes(elem) == 8
    }

    /// Byte offset of element `idx` in the vector `op` names.
    ///
    /// The stride is the element type's own slot width wherever the type
    /// settles it, so an index becomes a multiply by a constant the address
    /// arithmetic folds away. A vector whose element type does not settle it
    /// reads the width its header records, which is the width the vector was
    /// built with.
    fn vec_elem_offset(&mut self, vec_ptr: &str, idx: &str, op: &Operand) -> (String, String) {
        let off = self.fresh();
        if let Some(bytes) = self.vec_operand_elem_bytes(op) {
            writeln!(self.out, "  {off} = mul i64 {idx}, {bytes}").unwrap();
            return (off, bytes.to_string());
        }
        let eb_addr = self.fresh();
        writeln!(
            self.out,
            "  {eb_addr} = getelementptr i8, ptr {vec_ptr}, i64 16"
        )
        .unwrap();
        let eb32 = self.fresh();
        writeln!(self.out, "  {eb32} = load i32, ptr {eb_addr}{TBAA_HEADER}").unwrap();
        let eb = self.fresh();
        writeln!(self.out, "  {eb} = zext i32 {eb32} to i64").unwrap();
        writeln!(self.out, "  {off} = mul i64 {idx}, {eb}").unwrap();
        (off, eb)
    }

    /// The element stride a `Vec` / slice operand's own type settles, for a
    /// caller outside this module.
    pub(crate) fn vec_operand_elem_bytes_settled(&self, op: &Operand) -> Option<i64> {
        self.vec_operand_elem_bytes(op)
    }

    /// The element stride a `Vec` / slice operand's own type settles.
    fn vec_operand_elem_bytes(&self, op: &Operand) -> Option<i64> {
        let Operand::Copy(pl) = op else {
            return None;
        };
        let mut ty = self.place_leaf_ty(pl);
        while let Some(TyKind::Ref { inner, .. }) = self.tcx.kind(ty) {
            ty = *inner;
        }
        let elem = match self.tcx.kind(ty) {
            Some(TyKind::Vec(e) | TyKind::Slice(e)) => *e,
            _ => return None,
        };
        crate::lower::settled_elem_bytes(self.tcx, elem)
    }

    /// `true` when the operand's element type is an inline aggregate, so its
    /// element address is `ptr + idx * elem_bytes` for every receiver: the two
    /// element kinds that answer otherwise hold rows, never struct slots.
    pub(crate) fn vec_operand_elem_is_inline_aggregate(&self, op: &Operand) -> bool {
        let Operand::Copy(pl) = op else {
            return false;
        };
        let mut ty = self.place_leaf_ty(pl);
        while let Some(TyKind::Ref { inner, .. }) = self.tcx.kind(ty) {
            ty = *inner;
        }
        let elem = match self.tcx.kind(ty) {
            Some(TyKind::Vec(e) | TyKind::Slice(e)) => *e,
            _ => return false,
        };
        is_aggregate(self.tcx, elem)
            && !matches!(self.tcx.kind(elem), Some(TyKind::Vec(_) | TyKind::Slice(_)))
    }

    /// Inline fast path for `gos_rt_vec_get_ptr(vec, idx)` whose destination
    /// is the element itself.
    ///
    /// A nested index reaches one of these per level and the element is then
    /// copied out of the address it answers. Where the element type is an
    /// inline aggregate the address is the header's data pointer plus the
    /// index times the stride, so the call is worth only the receiver shapes
    /// it guards: a null one and an index past the end, which reach it here
    /// exactly as before.
    pub(crate) fn lower_vec_get_ptr_aggregate_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
        bytes: u64,
    ) -> Result<(), BuildError> {
        let vec_ptr = self.vec_operand_ptr(&args[0])?;
        let idx = self.lower_operand(&args[1])?;
        let idx = self.widen_to_i64(&args[1], &idx);
        let slot = if destination.projection.is_empty() {
            local_slot(destination.local)
        } else {
            self.lower_place_address(destination)
        };
        let s = self.next_ssa;
        self.next_ssa += 1;
        let (check, fast, slow, cont) = (
            format!("vga_check_{s}"),
            format!("vga_fast_{s}"),
            format!("vga_slow_{s}"),
            format!("vga_cont_{s}"),
        );
        let isnull = self.fresh();
        writeln!(self.out, "  {isnull} = icmp eq ptr {vec_ptr}, null").unwrap();
        writeln!(self.out, "  br i1 {isnull}, label %{slow}, label %{check}").unwrap();
        writeln!(self.out, "{check}:").unwrap();
        let (len, data) = self.vec_header_len_data(&vec_ptr);
        let (off, _eb) = self.vec_elem_offset(&vec_ptr, &idx, &args[0]);
        // One unsigned compare catches a negative index and one past the end.
        let bad = self.fresh();
        writeln!(self.out, "  {bad} = icmp uge i64 {idx}, {len}").unwrap();
        writeln!(self.out, "  br i1 {bad}, label %{slow}, label %{fast}").unwrap();
        writeln!(self.out, "{fast}:").unwrap();
        let ea = self.elem_addr(&data, &off);
        writeln!(
            self.out,
            "  call void @llvm.memcpy.p0.p0.i64(ptr {slot}, ptr {ea}, i64 {bytes}, i1 false)"
        )
        .unwrap();
        writeln!(self.out, "  br label %{cont}").unwrap();
        let cold_start = self.out.len();
        declare_rt(&mut self.runtime_refs, "gos_rt_vec_get_ptr");
        writeln!(self.out, "{slow}:").unwrap();
        // The call reports an index outside the vector.
        self.emit_panic_site_line();
        let called = self.fresh();
        writeln!(
            self.out,
            "  {called} = call ptr @gos_rt_vec_get_ptr(ptr {vec_ptr}, i64 {idx})"
        )
        .unwrap();
        writeln!(
            self.out,
            "  call void @llvm.memcpy.p0.p0.i64(ptr {slot}, ptr {called}, i64 {bytes}, i1 false)"
        )
        .unwrap();
        writeln!(self.out, "  br label %{cont}").unwrap();
        self.mark_cold(cold_start);
        writeln!(self.out, "{cont}:").unwrap();
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Inline fast path for `gos_rt_vec_get_i64(vec, idx) -> i64`. The valid
    /// path loads directly from `ptr + idx*elem_bytes`; the null/out-of-range
    /// path tail-calls the checked runtime helper so diagnostics and panic
    /// behavior stay canonical without carrying the panic block in every hot
    /// function. GosVec layout: `len@0, elem_bytes@16, ptr@24` (mirrors
    /// `lower_vec_len_inline`).
    pub(crate) fn lower_vec_get_i64_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        let word_elem = self.vec_operand_has_word_elem(&args[0]);
        let byte_elem = !word_elem && self.vec_operand_has_byte_elem(&args[0]);
        let vec_ptr = self.vec_operand_ptr(&args[0])?;
        let idx = self.lower_operand(&args[1])?;
        // The inline bounds check and address math operate on i64; widen a
        // narrow-typed index (`u8`/`u16`/`u32`/`i8`/`i16`/`i32`) first so the
        // emitted `icmp i64` / `mul i64` don't reference an i32 SSA value.
        let idx = self.widen_to_i64(&args[1], &idx);
        let dest_ty = render_ty(self.tcx, self.body.local_ty(destination.local));
        let dest_slot = local_slot(destination.local);
        let s = self.next_ssa;
        self.next_ssa += 1;
        let (check, load, slow_null, slow_oob, cont) = (
            format!("vg_check_{s}"),
            format!("vg_load_{s}"),
            format!("vg_slow_null_{s}"),
            format!("vg_slow_oob_{s}"),
            format!("vg_cont_{s}"),
        );
        let isnull = self.fresh();
        writeln!(self.out, "  {isnull} = icmp eq ptr {vec_ptr}, null").unwrap();
        writeln!(
            self.out,
            "  br i1 {isnull}, label %{slow_null}, label %{check}"
        )
        .unwrap();
        writeln!(self.out, "{check}:").unwrap();
        let (len, data) = self.vec_header_len_data(&vec_ptr);
        // Word-stride elements skip the header `elem_bytes` load: the
        // index scales by a constant 8 that folds into the address
        // mode, instead of a dependent load + mul on every access.
        // Other vecs read the stride from the header and pick the
        // load width to match: shims like `fs::read` / `crypto::
        // rand_bytes` / HTTP `raw_bytes` hand out packed
        // `elem_bytes == 1` byte buffers, where an i64-wide load
        // would pull in neighbouring bytes (and read past the
        // buffer tail on the last elements). The stride read, where the
        // element type does not settle it, is a header read like the two
        // above and belongs in the same block.
        let (off, stride) = if word_elem {
            let off = self.fresh();
            writeln!(self.out, "  {off} = mul i64 {idx}, 8").unwrap();
            (off, ElemStride::Word)
        } else if byte_elem {
            // Statically-bool element: 1-byte stride, so the offset is the
            // index itself. One `i8` load, no header `elem_bytes` load and no
            // `is_byte` branch.
            (idx.clone(), ElemStride::Byte)
        } else if let Some(narrow) = self.vec_operand_narrow_elem(&args[0]) {
            self.emit_packed_width_check(&vec_ptr, narrow.width());
            (idx.clone(), ElemStride::Narrow(narrow))
        } else {
            let (off, eb) = self.vec_elem_offset(&vec_ptr, &idx, &args[0]);
            (off, ElemStride::Header(eb))
        };
        // One unsigned compare catches both `idx < 0` (wraps to a huge
        // unsigned value, >= len) and `idx >= len`. A `GosVec` length is
        // always non-negative, so `(idx as u64) >= (len as u64)` is exactly
        // `idx < 0 || idx >= len`. LLVM can't fold the two signed compares
        // into this itself - `len` is a runtime load it can't prove >= 0.
        let bad = self.fresh();
        writeln!(self.out, "  {bad} = icmp uge i64 {idx}, {len}").unwrap();
        writeln!(self.out, "  br i1 {bad}, label %{slow_oob}, label %{load}").unwrap();
        writeln!(self.out, "{load}:").unwrap();
        let ea = self.elem_addr(&data, &off);
        let loaded = match stride {
            ElemStride::Word => {
                let loaded = self.fresh();
                writeln!(self.out, "  {loaded} = load i64, ptr {ea}{TBAA_DATA}").unwrap();
                loaded
            }
            ElemStride::Byte => {
                let b8 = self.fresh();
                writeln!(self.out, "  {b8} = load i8, ptr {ea}{TBAA_DATA}").unwrap();
                let b64 = self.fresh();
                writeln!(self.out, "  {b64} = zext i8 {b8} to i64").unwrap();
                b64
            }
            ElemStride::Narrow(narrow) => self.emit_narrow_elem_load(&data, &idx, narrow),
            ElemStride::Header(eb) => self.emit_header_elem_load(&ea, &eb, &format!("vg_{s}")),
        };
        self.store_i64_as(&loaded, &dest_ty, &dest_slot);
        writeln!(self.out, "  br label %{cont}").unwrap();
        let cold_start = self.out.len();
        if matches!(crate::emit::opt_profile(), crate::emit::OptProfile::Release) {
            declare_rt(&mut self.runtime_refs, "gos_rt_panic_oob");
            let (label, _) = self.strings.borrow_mut().intern("vec index");
            writeln!(self.out, "{slow_null}:").unwrap();
            writeln!(
                self.out,
                "  call void @gos_rt_panic_oob(ptr {label}, i64 {idx}, i64 0)"
            )
            .unwrap();
            writeln!(self.out, "  unreachable").unwrap();
            writeln!(self.out, "{slow_oob}:").unwrap();
            writeln!(
                self.out,
                "  call void @gos_rt_panic_oob(ptr {label}, i64 {idx}, i64 {len})"
            )
            .unwrap();
            writeln!(self.out, "  unreachable").unwrap();
        } else {
            declare_rt(&mut self.runtime_refs, "gos_rt_vec_get_i64");
            for label in [&slow_null, &slow_oob] {
                writeln!(self.out, "{label}:").unwrap();
                self.emit_panic_site_line();
                let checked = self.fresh();
                writeln!(
                    self.out,
                    "  {checked} = call i64 @gos_rt_vec_get_i64(ptr {vec_ptr}, i64 {idx})"
                )
                .unwrap();
                self.store_i64_as(&checked, &dest_ty, &dest_slot);
                writeln!(self.out, "  br label %{cont}").unwrap();
            }
        }
        self.mark_cold(cold_start);
        writeln!(self.out, "{cont}:").unwrap();
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Inline fast path for `gos_rt_vec_get_i64_unchecked(vec, idx) -> i64`.
    /// Identical element load to [`Self::lower_vec_get_i64_inline`] but WITHOUT the
    /// null guard and bounds compare/branch: the MIR emits this call only from
    /// the counted-loop element read, where the index is a fresh `0..len`
    /// induction over this same vec and the loop header only branches into the
    /// body while `counter < len` - so the receiver is non-null and the index
    /// is provably in `[0, len)`. Dropping the guard leaves a straight load
    /// (branch-free for word-stride elements) that LLVM keeps in the inner
    /// loop.
    pub(crate) fn lower_vec_get_i64_unchecked_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        let word_elem = self.vec_operand_has_word_elem(&args[0]);
        let byte_elem = !word_elem && self.vec_operand_has_byte_elem(&args[0]);
        let vec_ptr = self.vec_operand_ptr(&args[0])?;
        let idx = self.lower_operand(&args[1])?;
        // The address math operates on i64; widen a narrow-typed index
        // (`u8`/`u16`/`u32`/`i8`/`i16`/`i32`) first so the emitted `mul i64`
        // doesn't reference an i32 SSA value.
        let idx = self.widen_to_i64(&args[1], &idx);
        let dest_ty = render_ty(self.tcx, self.body.local_ty(destination.local));
        let dest_slot = local_slot(destination.local);
        let s = self.next_ssa;
        self.next_ssa += 1;
        // Word-stride elements scale by a constant 8 that folds into the
        // address mode; narrower vecs read the stride from the header and
        // pick the load width to match (a packed `elem_bytes == 1` byte
        // buffer must not be read i64-wide). Mirrors the checked reader's
        // load, minus the surrounding bounds control flow.
        let loaded = if word_elem {
            let off = self.fresh();
            writeln!(self.out, "  {off} = mul i64 {idx}, 8").unwrap();
            let ea = self.vec_elem_addr(&vec_ptr, &off);
            let loaded = self.fresh();
            writeln!(self.out, "  {loaded} = load i64, ptr {ea}{TBAA_DATA}").unwrap();
            loaded
        } else if byte_elem {
            // Statically-bool element: 1-byte stride, so the offset is the
            // index itself. One `i8` load, no header `elem_bytes` load and no
            // `is_byte` branch.
            let ea = self.vec_elem_addr(&vec_ptr, &idx);
            let b8 = self.fresh();
            writeln!(self.out, "  {b8} = load i8, ptr {ea}{TBAA_DATA}").unwrap();
            let b64 = self.fresh();
            writeln!(self.out, "  {b64} = zext i8 {b8} to i64").unwrap();
            b64
        } else if let Some(narrow) = self.vec_operand_narrow_elem(&args[0]) {
            self.emit_packed_width_check(&vec_ptr, narrow.width());
            let data = self.vec_data_ptr(&vec_ptr);
            self.emit_narrow_elem_load(&data, &idx, narrow)
        } else {
            let (off, eb) = self.vec_elem_offset(&vec_ptr, &idx, &args[0]);
            let ea = self.vec_elem_addr(&vec_ptr, &off);
            self.emit_header_elem_load(&ea, &eb, &format!("vgu_{s}"))
        };
        self.store_i64_as(&loaded, &dest_ty, &dest_slot);
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Inline `gos_rt_min_i64` / `gos_rt_max_i64` as a branchless
    /// `icmp`+`select`. Value-identical to the runtime `a.min(b)` /
    /// `a.max(b)` for `i64` (parity holds on every tier), but it drops the
    /// per-call FFI boundary from hot loops - the Levenshtein DP cell does
    /// two `min` per iteration - and, being branchless, no longer blocks the
    /// loop vectorizer the way an opaque call did.
    pub(crate) fn lower_scalar_minmax_i64_inline(
        &mut self,
        is_min: bool,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        let dest_mir = self.body.local_ty(destination.local);
        // A 128-bit `min` / `max` compares and selects at 128 bits, unsigned
        // for a `u128`.
        if let Some(TyKind::Int(int_ty)) = self.tcx.kind(dest_mir)
            && int_ty.is_wide()
        {
            let a = self.lower_operand(&args[0])?;
            let b = self.lower_operand(&args[1])?;
            let signedness = if *int_ty == IntTy::U128 { "u" } else { "s" };
            let pred = format!("{signedness}{}", if is_min { "lt" } else { "gt" });
            let cmp = self.fresh();
            writeln!(self.out, "  {cmp} = icmp {pred} i128 {a}, {b}").unwrap();
            let r = self.fresh();
            writeln!(self.out, "  {r} = select i1 {cmp}, i128 {a}, i128 {b}").unwrap();
            self.store_value_to_place(destination, "i128", &r);
            emit_terminator_branch(&mut self.out, target);
            return Ok(());
        }
        let a = self.lower_operand(&args[0])?;
        let a = self.widen_to_i64(&args[0], &a);
        let b = self.lower_operand(&args[1])?;
        let b = self.widen_to_i64(&args[1], &b);
        let dest_ty = render_ty(self.tcx, self.body.local_ty(destination.local));
        let dest_slot = local_slot(destination.local);
        let cmp = self.fresh();
        let pred = if is_min { "slt" } else { "sgt" };
        writeln!(self.out, "  {cmp} = icmp {pred} i64 {a}, {b}").unwrap();
        let r = self.fresh();
        writeln!(self.out, "  {r} = select i1 {cmp}, i64 {a}, i64 {b}").unwrap();
        self.store_i64_as(&r, &dest_ty, &dest_slot);
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// A 128-bit `clamp(x, lo, hi)` as compares and selects at 128 bits, with
    /// bounds out of order raising the panic every tier raises.
    pub(crate) fn lower_wide_clamp_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        let unsigned = matches!(
            self.tcx.kind(self.body.local_ty(destination.local)),
            Some(TyKind::Int(IntTy::U128))
        );
        let x = self.lower_operand(&args[0])?;
        let lo = self.lower_operand(&args[1])?;
        let hi = self.lower_operand(&args[2])?;
        let s = if unsigned { "u" } else { "s" };
        let crossed = self.fresh();
        writeln!(self.out, "  {crossed} = icmp {s}gt i128 {lo}, {hi}").unwrap();
        let fail = self.fresh_label("clamp_bounds");
        let ok = self.fresh_label("clamp_ok");
        writeln!(self.out, "  br i1 {crossed}, label %{fail}, label %{ok}").unwrap();
        writeln!(self.out, "{fail}:").unwrap();
        let (lo_low, lo_high) = self.split_wide(&lo);
        let (hi_low, hi_high) = self.split_wide(&hi);
        declare_rt(&mut self.runtime_refs, "gos_rt_clamp_bounds_wide");
        writeln!(
            self.out,
            "  call void @gos_rt_clamp_bounds_wide(i64 {lo_low}, i64 {lo_high}, i64 {hi_low}, i64 {hi_high}, i64 {})",
            i64::from(unsigned)
        )
        .unwrap();
        writeln!(self.out, "  unreachable").unwrap();
        writeln!(self.out, "{ok}:").unwrap();
        let below = self.fresh();
        writeln!(self.out, "  {below} = icmp {s}lt i128 {x}, {lo}").unwrap();
        let raised = self.fresh();
        writeln!(
            self.out,
            "  {raised} = select i1 {below}, i128 {lo}, i128 {x}"
        )
        .unwrap();
        let above = self.fresh();
        writeln!(self.out, "  {above} = icmp {s}gt i128 {raised}, {hi}").unwrap();
        let r = self.fresh();
        writeln!(
            self.out,
            "  {r} = select i1 {above}, i128 {hi}, i128 {raised}"
        )
        .unwrap();
        self.store_value_to_place(destination, "i128", &r);
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Inline fast path for `gos_rt_vec_set_i64(vec, idx, val)`. Valid indices
    /// store directly; invalid indexing uses the checked runtime helper so the
    /// panic path stays canonical and out of the hot function body.
    pub(crate) fn lower_vec_set_i64_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        let word_elem = self.vec_operand_has_word_elem(&args[0]);
        let byte_elem = !word_elem && self.vec_operand_has_byte_elem(&args[0]);
        let vec_ptr = self.vec_operand_ptr(&args[0])?;
        let idx = self.lower_operand(&args[1])?;
        // The inline bounds check and address math operate on i64; widen a
        // narrow-typed index (`u8`/`u16`/`u32`/`i8`/`i16`/`i32`) first so the
        // emitted `icmp i64` / `mul i64` don't reference an i32 SSA value.
        let idx = self.widen_to_i64(&args[1], &idx);
        let val_v = self.lower_operand(&args[2])?;
        let val_ty = self.operand_llvm_ty(&args[2]);
        let val = self.value_to_i64(&val_v, &val_ty);
        let s = self.next_ssa;
        self.next_ssa += 1;
        let (check, store_b, slow_null, slow_oob, cont) = (
            format!("vs_check_{s}"),
            format!("vs_store_{s}"),
            format!("vs_slow_null_{s}"),
            format!("vs_slow_oob_{s}"),
            format!("vs_cont_{s}"),
        );
        let isnull = self.fresh();
        writeln!(self.out, "  {isnull} = icmp eq ptr {vec_ptr}, null").unwrap();
        writeln!(
            self.out,
            "  br i1 {isnull}, label %{slow_null}, label %{check}"
        )
        .unwrap();
        writeln!(self.out, "{check}:").unwrap();
        let (len, data) = self.vec_header_len_data(&vec_ptr);
        // Word-stride elements skip the header `elem_bytes` load: the
        // index scales by a constant 8 that folds into the address
        // mode, instead of a dependent load + mul on every access.
        // Other vecs match the store width to the header stride -
        // an i64-wide store into a packed `elem_bytes == 1` byte
        // buffer (`fs::read` / `crypto::rand_bytes` / HTTP
        // `raw_bytes`) would clobber the seven neighbouring bytes
        // and write past the buffer tail on the last elements. The stride
        // read is a header read like the two above and stays with them.
        let (off, stride) = if word_elem {
            let off = self.fresh();
            writeln!(self.out, "  {off} = mul i64 {idx}, 8").unwrap();
            (off, ElemStride::Word)
        } else if byte_elem {
            // Statically-bool element: 1-byte stride, so the offset is the
            // index itself. One `i8` store, no header `elem_bytes` load and no
            // `is_byte` branch.
            (idx.clone(), ElemStride::Byte)
        } else if let Some(narrow) = self.vec_operand_narrow_elem(&args[0]) {
            self.emit_packed_width_check(&vec_ptr, narrow.width());
            (idx.clone(), ElemStride::Narrow(narrow))
        } else {
            let (off, eb) = self.vec_elem_offset(&vec_ptr, &idx, &args[0]);
            (off, ElemStride::Header(eb))
        };
        // One unsigned compare catches both `idx < 0` (wraps to a huge
        // unsigned value, >= len) and `idx >= len`. A `GosVec` length is
        // always non-negative, so `(idx as u64) >= (len as u64)` is exactly
        // `idx < 0 || idx >= len`. LLVM can't fold the two signed compares
        // into this itself - `len` is a runtime load it can't prove >= 0.
        let bad = self.fresh();
        writeln!(self.out, "  {bad} = icmp uge i64 {idx}, {len}").unwrap();
        writeln!(
            self.out,
            "  br i1 {bad}, label %{slow_oob}, label %{store_b}"
        )
        .unwrap();
        writeln!(self.out, "{store_b}:").unwrap();
        let ea = self.elem_addr(&data, &off);
        match stride {
            ElemStride::Word => {
                writeln!(self.out, "  store i64 {val}, ptr {ea}{TBAA_DATA}").unwrap();
            }
            ElemStride::Byte => {
                let v8 = self.fresh();
                writeln!(self.out, "  {v8} = trunc i64 {val} to i8").unwrap();
                writeln!(self.out, "  store i8 {v8}, ptr {ea}{TBAA_DATA}").unwrap();
            }
            ElemStride::Narrow(narrow) => self.emit_narrow_elem_store(&vec_ptr, &idx, &val, narrow),
            ElemStride::Header(eb) => {
                let tail = format!("vs_tail_{s}");
                self.emit_header_elem_store(&ea, &eb, &val, &format!("vs_{s}"), &tail);
                writeln!(self.out, "{tail}:").unwrap();
            }
        }
        writeln!(self.out, "  br label %{cont}").unwrap();
        let cold_start = self.out.len();
        if matches!(crate::emit::opt_profile(), crate::emit::OptProfile::Release) {
            declare_rt(&mut self.runtime_refs, "gos_rt_panic_oob");
            let (label, _) = self.strings.borrow_mut().intern("vec index");
            writeln!(self.out, "{slow_null}:").unwrap();
            writeln!(
                self.out,
                "  call void @gos_rt_panic_oob(ptr {label}, i64 {idx}, i64 0)"
            )
            .unwrap();
            writeln!(self.out, "  unreachable").unwrap();
            writeln!(self.out, "{slow_oob}:").unwrap();
            writeln!(
                self.out,
                "  call void @gos_rt_panic_oob(ptr {label}, i64 {idx}, i64 {len})"
            )
            .unwrap();
            writeln!(self.out, "  unreachable").unwrap();
        } else {
            declare_rt(&mut self.runtime_refs, "gos_rt_vec_set_i64");
            for label in [&slow_null, &slow_oob] {
                writeln!(self.out, "{label}:").unwrap();
                self.emit_panic_site_line();
                writeln!(
                    self.out,
                    "  call void @gos_rt_vec_set_i64(ptr {vec_ptr}, i64 {idx}, i64 {val})"
                )
                .unwrap();
                writeln!(self.out, "  br label %{cont}").unwrap();
            }
        }
        self.mark_cold(cold_start);
        writeln!(self.out, "{cont}:").unwrap();
        let _ = destination;
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Inline fast path for `gos_rt_vec_set_i64_unchecked(vec, idx, val)`.
    /// Identical element store to [`Self::lower_vec_set_i64_inline`] but WITHOUT
    /// the null guard and bounds compare/branch: the MIR emits this call only
    /// from the bounds-check elision of a counted loop, where the index is a
    /// `0..len` induction over this same vec and the loop header only branches
    /// into the body while `counter < len` - so the receiver is non-null and the
    /// index is provably in `[0, len)`. Dropping the guard leaves a straight
    /// store (branch-free for word-stride elements).
    pub(crate) fn lower_vec_set_i64_unchecked_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        let word_elem = self.vec_operand_has_word_elem(&args[0]);
        let byte_elem = !word_elem && self.vec_operand_has_byte_elem(&args[0]);
        let vec_ptr = self.vec_operand_ptr(&args[0])?;
        let idx = self.lower_operand(&args[1])?;
        // The address math operates on i64; widen a narrow-typed index first so
        // the emitted `mul i64` does not reference an i32 SSA value.
        let idx = self.widen_to_i64(&args[1], &idx);
        let val_v = self.lower_operand(&args[2])?;
        let val_ty = self.operand_llvm_ty(&args[2]);
        let val = self.value_to_i64(&val_v, &val_ty);
        let s = self.next_ssa;
        self.next_ssa += 1;
        // Word-stride elements scale by a constant 8 that folds into the address
        // mode; narrower vecs read the stride from the header and pick the store
        // width to match. Mirrors the checked writer's store, minus the
        // surrounding null/bounds control flow.
        if word_elem {
            let off = self.fresh();
            writeln!(self.out, "  {off} = mul i64 {idx}, 8").unwrap();
            let ea = self.vec_elem_addr(&vec_ptr, &off);
            writeln!(self.out, "  store i64 {val}, ptr {ea}{TBAA_DATA}").unwrap();
        } else if byte_elem {
            // Statically-bool element: 1-byte stride, so the offset is the
            // index itself. One `i8` store, no header `elem_bytes` load and no
            // `is_byte` branch.
            let ea = self.vec_elem_addr(&vec_ptr, &idx);
            let v8 = self.fresh();
            writeln!(self.out, "  {v8} = trunc i64 {val} to i8").unwrap();
            writeln!(self.out, "  store i8 {v8}, ptr {ea}{TBAA_DATA}").unwrap();
        } else if let Some(narrow) = self.vec_operand_narrow_elem(&args[0]) {
            self.emit_packed_width_check(&vec_ptr, narrow.width());
            self.emit_narrow_elem_store(&vec_ptr, &idx, &val, narrow);
        } else {
            let (off, eb) = self.vec_elem_offset(&vec_ptr, &idx, &args[0]);
            let ea = self.vec_elem_addr(&vec_ptr, &off);
            let join_b = format!("vsu_join_{s}");
            self.emit_header_elem_store(&ea, &eb, &val, &format!("vsu_{s}"), &join_b);
            writeln!(self.out, "{join_b}:").unwrap();
        }
        let _ = destination;
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// The element shape an inline `Vec::swap` or `Vec::pop` accesses, for a
    /// receiver whose element type is a scalar; `None` for any other.
    pub(crate) fn vec_operand_scalar_shape(&self, op: &Operand) -> Option<ScalarShape> {
        if self.vec_operand_has_word_elem(op) {
            Some(ScalarShape::Word)
        } else if self.vec_operand_has_byte_elem(op) {
            Some(ScalarShape::Byte)
        } else {
            self.vec_operand_narrow_elem(op).map(|narrow| {
                ScalarShape::Narrow(match narrow {
                    PackedElem::Int { width, .. } => width,
                    PackedElem::F32 => 4,
                })
            })
        }
    }

    /// Exchanges elements `i` and `j` of the vector at `vec_ptr`, whose
    /// element data starts at `data`, at the element type's own width.
    fn emit_vec_elem_exchange(
        &mut self,
        vec_ptr: &str,
        data: &str,
        i: &str,
        j: &str,
        shape: ScalarShape,
    ) {
        match shape {
            ScalarShape::Word => self.emit_strided_exchange(data, i, j, 8),
            ScalarShape::Byte => self.emit_strided_exchange(data, i, j, 1),
            ScalarShape::Narrow(width) => {
                self.emit_packed_width_check(vec_ptr, width);
                self.emit_strided_exchange(data, i, j, width);
            }
        }
    }

    /// Exchanges the `width`-byte elements `i` and `j` of the data at `data`.
    fn emit_strided_exchange(&mut self, data: &str, i: &str, j: &str, width: u32) {
        let ty = format!("i{}", width * 8);
        let i_off = self.fresh();
        writeln!(self.out, "  {i_off} = mul i64 {i}, {width}").unwrap();
        let j_off = self.fresh();
        writeln!(self.out, "  {j_off} = mul i64 {j}, {width}").unwrap();
        let i_addr = self.elem_addr(data, &i_off);
        let j_addr = self.elem_addr(data, &j_off);
        let a = self.fresh();
        writeln!(self.out, "  {a} = load {ty}, ptr {i_addr}{TBAA_DATA}").unwrap();
        let b = self.fresh();
        writeln!(self.out, "  {b} = load {ty}, ptr {j_addr}{TBAA_DATA}").unwrap();
        writeln!(self.out, "  store {ty} {b}, ptr {i_addr}{TBAA_DATA}").unwrap();
        writeln!(self.out, "  store {ty} {a}, ptr {j_addr}{TBAA_DATA}").unwrap();
    }

    /// Inline fast path for `gos_rt_vec_swap_i64(vec, i, j)`. This preserves
    /// the scalar Vec semantics of the runtime helper: null receivers and
    /// out-of-range indices are no-ops, while in-range indices exchange one
    /// word- or byte-shaped element.
    pub(crate) fn lower_vec_swap_i64_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        let Some(shape) = self.vec_operand_scalar_shape(&args[0]) else {
            return Err(BuildError::InternalLoweringBug(
                "inline Vec::swap requires a scalar element",
            ));
        };
        let vec_ptr = self.vec_operand_ptr(&args[0])?;
        let i_raw = self.lower_operand(&args[1])?;
        let i = self.widen_to_i64(&args[1], &i_raw);
        let j_raw = self.lower_operand(&args[2])?;
        let j = self.widen_to_i64(&args[2], &j_raw);
        let s = self.next_ssa;
        self.next_ssa += 1;
        let (check, check_j, swap, cont) = (
            format!("vsw_check_{s}"),
            format!("vsw_check_j_{s}"),
            format!("vsw_swap_{s}"),
            format!("vsw_cont_{s}"),
        );

        let isnull = self.fresh();
        writeln!(self.out, "  {isnull} = icmp eq ptr {vec_ptr}, null").unwrap();
        writeln!(self.out, "  br i1 {isnull}, label %{cont}, label %{check}").unwrap();

        writeln!(self.out, "{check}:").unwrap();
        let (len, data) = self.vec_header_len_data(&vec_ptr);
        let i_bad = self.fresh();
        writeln!(self.out, "  {i_bad} = icmp uge i64 {i}, {len}").unwrap();
        writeln!(self.out, "  br i1 {i_bad}, label %{cont}, label %{check_j}").unwrap();

        writeln!(self.out, "{check_j}:").unwrap();
        let j_bad = self.fresh();
        writeln!(self.out, "  {j_bad} = icmp uge i64 {j}, {len}").unwrap();
        writeln!(self.out, "  br i1 {j_bad}, label %{cont}, label %{swap}").unwrap();

        writeln!(self.out, "{swap}:").unwrap();
        self.emit_vec_elem_exchange(&vec_ptr, &data, &i, &j, shape);
        writeln!(self.out, "  br label %{cont}").unwrap();

        writeln!(self.out, "{cont}:").unwrap();
        if !is_unit(self.tcx, self.body.local_ty(destination.local)) {
            let dest_ty = render_ty(self.tcx, self.body.local_ty(destination.local));
            let dslot = local_slot(destination.local);
            let zero = match dest_ty.as_str() {
                "ptr" => "null",
                "double" | "float" => "0.0",
                _ => "0",
            };
            writeln!(self.out, "  store {dest_ty} {zero}, ptr {dslot}").unwrap();
        }
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Inline the in-bounds path of `gos_rt_vec_swap_safe(vec, i, j)`,
    /// retaining the runtime helper as the uncommon out-of-bounds path where
    /// it raises the bounds panic.
    /// Inline `gos_rt_vec_swap_unchecked(vec, i, j)`: the element loads and
    /// stores the checked path performs once its guards hold. The header
    /// reads stay unconditional here, so a loop keeps them in registers.
    pub(crate) fn lower_vec_swap_unchecked_inline(
        &mut self,
        args: &[Operand],
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        let Some(shape) = self.vec_operand_scalar_shape(&args[0]) else {
            return Err(BuildError::InternalLoweringBug(
                "inline unchecked Vec::swap requires a scalar element",
            ));
        };
        let vec_ptr = self.vec_operand_ptr(&args[0])?;
        let i_raw = self.lower_operand(&args[1])?;
        let i = self.widen_to_i64(&args[1], &i_raw);
        let j_raw = self.lower_operand(&args[2])?;
        let j = self.widen_to_i64(&args[2], &j_raw);
        let (_len, data) = self.vec_header_len_data(&vec_ptr);
        self.emit_vec_elem_exchange(&vec_ptr, &data, &i, &j, shape);
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    pub(crate) fn lower_vec_swap_safe_inline(
        &mut self,
        args: &[Operand],
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        let Some(shape) = self.vec_operand_scalar_shape(&args[0]) else {
            return Err(BuildError::InternalLoweringBug(
                "inline Vec::swap requires a scalar element",
            ));
        };

        let vec_ptr = self.vec_operand_ptr(&args[0])?;
        let i_raw = self.lower_operand(&args[1])?;
        let i = self.widen_to_i64(&args[1], &i_raw);
        let j_raw = self.lower_operand(&args[2])?;
        let j = self.widen_to_i64(&args[2], &j_raw);
        let s = self.next_ssa;
        self.next_ssa += 1;
        let (check, check_j, invalid, swap, join) = (
            format!("vss_check_{s}"),
            format!("vss_check_j_{s}"),
            format!("vss_invalid_{s}"),
            format!("vss_swap_{s}"),
            format!("vss_join_{s}"),
        );

        let isnull = self.fresh();
        writeln!(self.out, "  {isnull} = icmp eq ptr {vec_ptr}, null").unwrap();
        writeln!(
            self.out,
            "  br i1 {isnull}, label %{invalid}, label %{check}"
        )
        .unwrap();

        writeln!(self.out, "{check}:").unwrap();
        let (len, data) = self.vec_header_len_data(&vec_ptr);
        let i_bad = self.fresh();
        writeln!(self.out, "  {i_bad} = icmp uge i64 {i}, {len}").unwrap();
        writeln!(
            self.out,
            "  br i1 {i_bad}, label %{invalid}, label %{check_j}"
        )
        .unwrap();

        writeln!(self.out, "{check_j}:").unwrap();
        let j_bad = self.fresh();
        writeln!(self.out, "  {j_bad} = icmp uge i64 {j}, {len}").unwrap();
        writeln!(self.out, "  br i1 {j_bad}, label %{invalid}, label %{swap}").unwrap();

        // The runtime helper panics for a null receiver and for an index
        // outside the length, which is the only way to reach this block, so
        // it does not rejoin the loop: nothing after the call can observe a
        // header the call might have changed.
        let cold_start = self.out.len();
        writeln!(self.out, "{invalid}:").unwrap();
        self.emit_panic_site_line();
        declare_rt(&mut self.runtime_refs, "gos_rt_vec_swap_safe");
        writeln!(
            self.out,
            "  call void @gos_rt_vec_swap_safe(ptr {vec_ptr}, i64 {i}, i64 {j})"
        )
        .unwrap();
        writeln!(self.out, "  unreachable").unwrap();
        self.mark_cold(cold_start);

        writeln!(self.out, "{swap}:").unwrap();
        self.emit_vec_elem_exchange(&vec_ptr, &data, &i, &j, shape);
        writeln!(self.out, "  br label %{join}").unwrap();

        writeln!(self.out, "{join}:").unwrap();
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Emits the branchless inline body of `gos_rt_heap_u8_set(v, idx, val)`.
    /// `GosU8Vec` is `{ i64 len, ptr data }`; a null vec or out-of-range index
    /// redirects the store to a scratch byte, reproducing the runtime shim's
    /// no-op-on-OOB semantics without a per-byte FFI call. The len/data loads
    /// are header accesses ([`TBAA_HEADER`]) and the byte store is element data
    /// ([`TBAA_DATA`]), so `-O3` hoists the loop-invariant header loads out of
    /// the enclosing byte loop (fasta's hot inner loop).
    /// `gos_rt_vec_unshare(v)` inline: the runtime is called only when the
    /// header's shared flag (bit 7 of the flag byte at offset 21) says copies
    /// may share its buffer.
    pub(crate) fn emit_vec_unshare_inline(&mut self, v: &str) {
        declare_rt(&mut self.runtime_refs, "gos_rt_vec_unshare");
        let s = self.next_ssa;
        self.next_ssa += 1;
        let (flags_b, slow_b, done_b) = (
            format!("vu_flags_{s}"),
            format!("vu_slow_{s}"),
            format!("vu_done_{s}"),
        );
        let isnull = self.fresh();
        writeln!(self.out, "  {isnull} = icmp eq ptr {v}, null").unwrap();
        writeln!(
            self.out,
            "  br i1 {isnull}, label %{done_b}, label %{flags_b}"
        )
        .unwrap();
        writeln!(self.out, "{flags_b}:").unwrap();
        let flag_addr = self.fresh();
        writeln!(
            self.out,
            "  {flag_addr} = getelementptr i8, ptr {v}, i64 21"
        )
        .unwrap();
        let flags = self.fresh();
        // A copy on another thread may set the flag while this header is
        // read, so the read is atomic, as the runtime's is.
        writeln!(
            self.out,
            "  {flags} = load atomic i8, ptr {flag_addr} monotonic, align 1"
        )
        .unwrap();
        let shared = self.fresh();
        writeln!(self.out, "  {shared} = icmp slt i8 {flags}, 0").unwrap();
        writeln!(
            self.out,
            "  br i1 {shared}, label %{slow_b}, label %{done_b}"
        )
        .unwrap();
        let cold_start = self.out.len();
        writeln!(self.out, "{slow_b}:").unwrap();
        if crate::emit::target_has_preserve_most() {
            // The separation clobbers every caller-saved register, so values
            // a loop keeps live across the check would be spilled and
            // reloaded on the hot path. The slow path preserves the caller's
            // registers instead, saving only what its own call needs.
            self.runtime_refs.insert(VEC_UNSHARE_SLOW_PATH.to_string());
            writeln!(
                self.out,
                "  call preserve_mostcc void @gos_vec_unshare_slow_path(ptr {v}) cold nounwind"
            )
            .unwrap();
        } else {
            writeln!(self.out, "  call void @gos_rt_vec_unshare(ptr {v})").unwrap();
        }
        writeln!(self.out, "  br label %{done_b}").unwrap();
        self.mark_cold(cold_start);
        writeln!(self.out, "{done_b}:").unwrap();
    }

    /// Inline `gos_rt_vec_settle_narrow(v, width, kind)`: a vector already
    /// at `width` and tagged with a signed or `f32` kind passes the header
    /// compares; only one a runtime shim built with whole words calls out.
    pub(crate) fn emit_vec_settle_narrow_inline(&mut self, v: &str, width: i64, kind: i64) {
        declare_rt(&mut self.runtime_refs, "gos_rt_vec_settle_narrow");
        let s = self.next_ssa;
        self.next_ssa += 1;
        let (check_b, slow_b, done_b) = (
            format!("vsn_check_{s}"),
            format!("vsn_slow_{s}"),
            format!("vsn_done_{s}"),
        );
        let isnull = self.fresh();
        writeln!(self.out, "  {isnull} = icmp eq ptr {v}, null").unwrap();
        writeln!(
            self.out,
            "  br i1 {isnull}, label %{done_b}, label %{check_b}"
        )
        .unwrap();
        writeln!(self.out, "{check_b}:").unwrap();
        let eb = self.vec_header_elem_bytes(v);
        let mut settled = self.fresh();
        writeln!(self.out, "  {settled} = icmp eq i32 {eb}, {width}").unwrap();
        let tag = match kind {
            gossamer_abi::narrow_elem::SIGNED => Some(gossamer_types::vec_elem_kind::SIGNED),
            gossamer_abi::narrow_elem::F32 => Some(gossamer_types::vec_elem_kind::F32),
            _ => None,
        };
        if let Some(tag) = tag {
            let kind_addr = self.fresh();
            writeln!(
                self.out,
                "  {kind_addr} = getelementptr i8, ptr {v}, i64 20"
            )
            .unwrap();
            let elem_kind = self.fresh();
            writeln!(
                self.out,
                "  {elem_kind} = load i8, ptr {kind_addr}{TBAA_HEADER}"
            )
            .unwrap();
            let tagged = self.fresh();
            writeln!(self.out, "  {tagged} = icmp eq i8 {elem_kind}, {tag}").unwrap();
            let both = self.fresh();
            writeln!(self.out, "  {both} = and i1 {settled}, {tagged}").unwrap();
            settled = both;
        }
        writeln!(
            self.out,
            "  br i1 {settled}, label %{done_b}, label %{slow_b}"
        )
        .unwrap();
        let cold_start = self.out.len();
        writeln!(self.out, "{slow_b}:").unwrap();
        writeln!(
            self.out,
            "  call void @gos_rt_vec_settle_narrow(ptr {v}, i64 {width}, i64 {kind})"
        )
        .unwrap();
        writeln!(self.out, "  br label %{done_b}").unwrap();
        self.mark_cold(cold_start);
        writeln!(self.out, "{done_b}:").unwrap();
    }

    pub(crate) fn emit_heap_u8_set_branchless(&mut self, v: &str, idx: &str, val: &str) {
        self.runtime_refs
            .insert("@gos_u8_set_scratch = internal global [16 x i8] zeroinitializer".to_string());
        self.runtime_refs.insert(
            "@gos_u8_set_hdr = internal global { i64, ptr } { i64 0, ptr @gos_u8_set_scratch }"
                .to_string(),
        );
        let vnn = self.fresh();
        let vbase = self.fresh();
        let len = self.fresh();
        let dptr = self.fresh();
        let data = self.fresh();
        let ge0 = self.fresh();
        let lt = self.fresh();
        let inb = self.fresh();
        let elem = self.fresh();
        let target = self.fresh();
        let valb = self.fresh();
        writeln!(self.out, "  {vnn} = icmp ne ptr {v}, null").unwrap();
        writeln!(
            self.out,
            "  {vbase} = select i1 {vnn}, ptr {v}, ptr @gos_u8_set_hdr"
        )
        .unwrap();
        writeln!(self.out, "  {len} = load i64, ptr {vbase}{TBAA_HEADER}").unwrap();
        writeln!(
            self.out,
            "  {dptr} = getelementptr inbounds i8, ptr {vbase}, i64 8"
        )
        .unwrap();
        writeln!(self.out, "  {data} = load ptr, ptr {dptr}{TBAA_HEADER}").unwrap();
        writeln!(self.out, "  {ge0} = icmp sge i64 {idx}, 0").unwrap();
        writeln!(self.out, "  {lt} = icmp slt i64 {idx}, {len}").unwrap();
        writeln!(self.out, "  {inb} = and i1 {ge0}, {lt}").unwrap();
        writeln!(
            self.out,
            "  {elem} = getelementptr inbounds i8, ptr {data}, i64 {idx}"
        )
        .unwrap();
        writeln!(
            self.out,
            "  {target} = select i1 {inb}, ptr {elem}, ptr @gos_u8_set_scratch"
        )
        .unwrap();
        writeln!(self.out, "  {valb} = trunc i64 {val} to i8").unwrap();
        writeln!(self.out, "  store i8 {valb}, ptr {target}{TBAA_DATA}").unwrap();
    }

    /// A carrier payload release whose kinds are constants, guarded so the
    /// runtime is called only when the arm the carrier holds owns heap
    /// storage: an `Ok(())` or a `None` costs a compare, not a call. Answers
    /// `false`, emitting nothing, when a kind is not a constant.
    pub(crate) fn lower_result_release_guarded(
        &mut self,
        name: &str,
        args: &[Operand],
        dest: Local,
    ) -> Result<bool, BuildError> {
        let constant = |op: Option<&Operand>| match op {
            Some(Operand::Const(gossamer_mir::ConstValue::Int(n))) => i64::try_from(*n).ok(),
            _ => None,
        };
        // The kinds the runtime releases; any other names no heap storage.
        let owns = |kind: i64| (1..=9).contains(&kind);
        let (Some(ok_kind), Some(err_kind)) = (
            constant(args.get(1)),
            if name == "gos_rt_result_payload_release" {
                constant(args.get(2))
            } else {
                Some(0)
            },
        ) else {
            return Ok(false);
        };
        let arms: Vec<i64> = [(0, ok_kind), (1, err_kind)]
            .into_iter()
            .filter(|&(_, kind)| owns(kind))
            .map(|(disc, _)| disc)
            .collect();
        if arms.is_empty() {
            return Ok(true);
        }
        let Some(carrier) = args.first() else {
            return Ok(false);
        };
        let ty = self.operand_llvm_ty(carrier);
        let raw = self.lower_operand(carrier)?;
        let r = if ty == "i128" {
            raw
        } else {
            self.coerce_llvm_value(&raw, &ty, "i128")
        };
        let disc = self.fresh();
        writeln!(self.out, "  {disc} = trunc i128 {r} to i64").unwrap();
        let high = self.fresh();
        writeln!(self.out, "  {high} = lshr i128 {r}, 64").unwrap();
        let payload = self.fresh();
        writeln!(self.out, "  {payload} = trunc i128 {high} to i64").unwrap();
        let owned = self.fresh();
        writeln!(self.out, "  {owned} = icmp ne i64 {payload}, 0").unwrap();
        let arm = if let [only] = arms.as_slice() {
            let arm = self.fresh();
            writeln!(self.out, "  {arm} = icmp eq i64 {disc}, {only}").unwrap();
            arm
        } else {
            let arm = self.fresh();
            writeln!(self.out, "  {arm} = icmp ult i64 {disc}, 2").unwrap();
            arm
        };
        let live = self.fresh();
        writeln!(self.out, "  {live} = and i1 {owned}, {arm}").unwrap();
        let call = self.fresh_label("rrel_call");
        let cont = self.fresh_label("rrel_cont");
        writeln!(self.out, "  br i1 {live}, label %{call}, label %{cont}").unwrap();
        writeln!(self.out, "{call}:").unwrap();
        self.lower_runtime_call_intrinsic(name, args, dest)?;
        writeln!(self.out, "  br label %{cont}").unwrap();
        writeln!(self.out, "{cont}:").unwrap();
        Ok(true)
    }

    /// A unit variant's singleton read straight from the runtime's table, the
    /// call taken only the first time a tag is asked for, which installs it.
    pub(crate) fn lower_enum_unit_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        self.runtime_refs
            .insert("@gos_rt_enum_units = external global [256 x ptr]".to_string());
        self.runtime_refs
            .insert("declare ptr @gos_rt_enum_unit(i64)".to_string());
        let tag = self.lower_operand(&args[0])?;
        let tag = self.widen_to_i64(&args[0], &tag);
        let entry = self.fresh_label("unit_entry");
        let slow = self.fresh_label("unit_slow");
        let done = self.fresh_label("unit_done");
        let in_table = self.fresh();
        writeln!(self.out, "  {in_table} = icmp ult i64 {tag}, 256").unwrap();
        writeln!(
            self.out,
            "  br i1 {in_table}, label %{entry}, label %{slow}"
        )
        .unwrap();
        writeln!(self.out, "{entry}:").unwrap();
        let slot = self.fresh();
        writeln!(
            self.out,
            "  {slot} = getelementptr [256 x ptr], ptr @gos_rt_enum_units, i64 0, i64 {tag}"
        )
        .unwrap();
        let cached = self.fresh();
        writeln!(
            self.out,
            "  {cached} = load atomic ptr, ptr {slot} acquire, align 8"
        )
        .unwrap();
        let missing = self.fresh();
        writeln!(self.out, "  {missing} = icmp eq ptr {cached}, null").unwrap();
        writeln!(self.out, "  br i1 {missing}, label %{slow}, label %{done}").unwrap();
        writeln!(self.out, "{slow}:").unwrap();
        let made = self.fresh();
        writeln!(self.out, "  {made} = call ptr @gos_rt_enum_unit(i64 {tag})").unwrap();
        writeln!(self.out, "  br label %{done}").unwrap();
        writeln!(self.out, "{done}:").unwrap();
        let unit = self.fresh();
        writeln!(
            self.out,
            "  {unit} = phi ptr [ {cached}, %{entry} ], [ {made}, %{slow} ]"
        )
        .unwrap();
        let dest_ty = render_ty(self.tcx, self.body.local_ty(destination.local));
        let value = self.coerce_llvm_value(&unit, "ptr", &dest_ty);
        let dest_slot = local_slot(destination.local);
        writeln!(self.out, "  store {dest_ty} {value}, ptr {dest_slot}").unwrap();
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Inline fast path for `gos_rt_heap_u8_set(v, idx, val)` on the
    /// `Terminator::Call` route (`buf.set_byte(i, x)`). Mirrors the
    /// `Rvalue::CallIntrinsic` inline; the destination is unit, so nothing is
    /// stored for it.
    pub(crate) fn lower_heap_u8_set_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        let v = self.lower_operand(&args[0])?;
        let idx = self.lower_operand(&args[1])?;
        let idx = self.widen_to_i64(&args[1], &idx);
        let val = self.lower_operand(&args[2])?;
        self.emit_heap_u8_set_branchless(&v, &idx, &val);
        let _ = destination;
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Inline fast path for `gos_rt_vec_get_ptr(vec, idx) -> ptr` when the
    /// destination is a bare element *pointer* (a `&elem`-typed local that a
    /// following field projection dereferences, e.g. `table[j].1` /
    /// `bodies[i].field`). Reproduces the runtime shim exactly - null vec /
    /// out-of-range idx yields null, else `data + idx * elem_bytes`. Removes a
    /// per-probe FFI call from the linear-search hot loop and lets `-O3` hoist
    /// the loop-invariant len / elem_bytes / data-pointer header loads.
    ///
    /// Only applies when the destination is `ptr`-typed: a multi-slot aggregate
    /// destination copies the whole element out of the returned address (the
    /// generic call-result path's memcpy), which this inline does not do.
    pub(crate) fn lower_vec_get_ptr_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        self.lower_vec_get_ptr_inline_as(args, destination, target, false)
    }

    /// [`Self::lower_vec_get_ptr_inline`], storing the address as an integer
    /// word when the destination slot holds one.
    ///
    /// A walk over a sequence of aggregates binds the element's address as a
    /// word and copies the element out of it, so the destination is typed
    /// `i64` where the same address elsewhere is typed `ptr`.
    pub(crate) fn lower_vec_get_ptr_inline_as(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
        as_word: bool,
    ) -> Result<(), BuildError> {
        let vec_ptr = self.vec_operand_ptr(&args[0])?;
        let idx = self.lower_operand(&args[1])?;
        let idx = self.widen_to_i64(&args[1], &idx);
        let dest_slot = local_slot(destination.local);
        let s = self.next_ssa;
        self.next_ssa += 1;
        let (check, load, dflt, cont) = (
            format!("vgp_check_{s}"),
            format!("vgp_load_{s}"),
            format!("vgp_dflt_{s}"),
            format!("vgp_cont_{s}"),
        );
        let isnull = self.fresh();
        writeln!(self.out, "  {isnull} = icmp eq ptr {vec_ptr}, null").unwrap();
        writeln!(self.out, "  br i1 {isnull}, label %{dflt}, label %{check}").unwrap();
        writeln!(self.out, "{check}:").unwrap();
        let (len, data) = self.vec_header_len_data(&vec_ptr);
        let (off, _eb) = self.vec_elem_offset(&vec_ptr, &idx, &args[0]);
        // One unsigned compare catches both `idx < 0` and `idx >= len`; a
        // GosVec length is always non-negative.
        let bad = self.fresh();
        writeln!(self.out, "  {bad} = icmp uge i64 {idx}, {len}").unwrap();
        writeln!(self.out, "  br i1 {bad}, label %{dflt}, label %{load}").unwrap();
        writeln!(self.out, "{load}:").unwrap();
        let ea = self.elem_addr(&data, &off);
        if as_word {
            let word = self.fresh();
            writeln!(self.out, "  {word} = ptrtoint ptr {ea} to i64").unwrap();
            writeln!(self.out, "  store i64 {word}, ptr {dest_slot}").unwrap();
        } else {
            writeln!(self.out, "  store ptr {ea}, ptr {dest_slot}").unwrap();
        }
        writeln!(self.out, "  br label %{cont}").unwrap();
        writeln!(self.out, "{dflt}:").unwrap();
        if as_word {
            writeln!(self.out, "  store i64 0, ptr {dest_slot}").unwrap();
        } else {
            writeln!(self.out, "  store ptr null, ptr {dest_slot}").unwrap();
        }
        writeln!(self.out, "  br label %{cont}").unwrap();
        writeln!(self.out, "{cont}:").unwrap();
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Inline `gos_rt_vec_get_ptr_unchecked(vec, idx)`: the element address with
    /// no null or bounds branch. MIR emits it only for an index it proved in
    /// `[0, len)`, so the vector is non-empty and its data pointer non-null,
    /// which the load states. The header loads then stand unconditionally in
    /// the block, where a loop that does not change the vector hoists them.
    pub(crate) fn lower_vec_get_ptr_unchecked_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        let vec_ptr = self.vec_operand_ptr(&args[0])?;
        let idx = self.lower_operand(&args[1])?;
        let idx = self.widen_to_i64(&args[1], &idx);
        let (off, _) = self.vec_elem_offset(&vec_ptr, &idx, &args[0]);
        let dptr_addr = self.fresh();
        writeln!(
            self.out,
            "  {dptr_addr} = getelementptr i8, ptr {vec_ptr}, i64 24"
        )
        .unwrap();
        let data = self.fresh();
        writeln!(
            self.out,
            "  {data} = load ptr, ptr {dptr_addr}{TBAA_HEADER}, !nonnull !{{}}"
        )
        .unwrap();
        let ea = self.fresh();
        writeln!(
            self.out,
            "  {ea} = getelementptr inbounds i8, ptr {data}, i64 {off}"
        )
        .unwrap();
        writeln!(
            self.out,
            "  store ptr {ea}, ptr {}",
            local_slot(destination.local)
        )
        .unwrap();
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Emits the element address for a GosVec: loads the data
    /// pointer from header offset 24 and offsets it by `off` bytes.
    fn vec_elem_addr(&mut self, vec_ptr: &str, off: &str) -> String {
        let dptr = self.vec_data_ptr(vec_ptr);
        self.elem_addr(&dptr, off)
    }

    /// The GosVec data pointer, read from header offset 24.
    ///
    /// A checked access reads this beside the length, in the block that
    /// already dominates the bounds branch, so both header reads stay
    /// unconditional on the path that takes them. An access whose receiver
    /// is loop-invariant then has both hoisted out of the loop, which a
    /// read placed after the bounds branch cannot be.
    fn vec_data_ptr(&mut self, vec_ptr: &str) -> String {
        let dptr_addr = self.fresh();
        writeln!(
            self.out,
            "  {dptr_addr} = getelementptr i8, ptr {vec_ptr}, i64 24"
        )
        .unwrap();
        let dptr = self.fresh();
        writeln!(
            self.out,
            "  {dptr} = load ptr, ptr {dptr_addr}{TBAA_HEADER}"
        )
        .unwrap();
        dptr
    }

    /// Element address `data + off` for a data pointer already in hand.
    fn elem_addr(&mut self, data: &str, off: &str) -> String {
        let ea = self.fresh();
        writeln!(self.out, "  {ea} = getelementptr i8, ptr {data}, i64 {off}").unwrap();
        ea
    }

    /// The length and data pointer of a GosVec, emitted together.
    fn vec_header_len_data(&mut self, vec_ptr: &str) -> (String, String) {
        let len = self.fresh();
        writeln!(self.out, "  {len} = load i64, ptr {vec_ptr}{TBAA_HEADER}").unwrap();
        let dptr = self.vec_data_ptr(vec_ptr);
        (len, dptr)
    }

    /// Store an i64 SSA value into `dest_slot` coerced to `dest_ty`.
    fn store_i64_as(&mut self, val_i64: &str, dest_ty: &str, dest_slot: &str) {
        match dest_ty {
            "i64" => {
                writeln!(self.out, "  store i64 {val_i64}, ptr {dest_slot}").unwrap();
            }
            "i32" | "i16" | "i8" | "i1" => {
                let t = self.fresh();
                writeln!(self.out, "  {t} = trunc i64 {val_i64} to {dest_ty}").unwrap();
                writeln!(self.out, "  store {dest_ty} {t}, ptr {dest_slot}").unwrap();
            }
            "ptr" => {
                let t = self.fresh();
                writeln!(self.out, "  {t} = inttoptr i64 {val_i64} to ptr").unwrap();
                writeln!(self.out, "  store ptr {t}, ptr {dest_slot}").unwrap();
            }
            "double" => {
                let t = self.fresh();
                writeln!(self.out, "  {t} = bitcast i64 {val_i64} to double").unwrap();
                writeln!(self.out, "  store double {t}, ptr {dest_slot}").unwrap();
            }
            _ => {
                writeln!(self.out, "  store i64 {val_i64}, ptr {dest_slot}").unwrap();
            }
        }
    }

    /// Coerce an SSA value of `val_ty` to i64 (for storing into a vec slot).
    fn value_to_i64(&mut self, val: &str, val_ty: &str) -> String {
        match val_ty {
            "i64" => val.to_string(),
            // A `bool` element's stored byte is its canonical `0` / `1`, which
            // every reader compares against and passes on as a whole byte, so
            // it widens by zero-extension.
            "i1" => {
                let t = self.fresh();
                writeln!(self.out, "  {t} = zext i1 {val} to i64").unwrap();
                t
            }
            "i32" | "i16" | "i8" => {
                let t = self.fresh();
                writeln!(self.out, "  {t} = sext {val_ty} {val} to i64").unwrap();
                t
            }
            "ptr" => {
                let t = self.fresh();
                writeln!(self.out, "  {t} = ptrtoint ptr {val} to i64").unwrap();
                t
            }
            "double" => {
                let t = self.fresh();
                writeln!(self.out, "  {t} = bitcast double {val} to i64").unwrap();
                t
            }
            _ => val.to_string(),
        }
    }

    /// Renders a Fat (`i128`, the 2-word Result/Option) argument for a
    /// `gos_rt_*` call. On Win64 an `i128` crosses the `extern "C"` boundary
    /// by pointer (rustc's `__int128` ABI, matched by the `ptr` param that
    /// `RuntimeEntry::llvm_declare` renders there), so spill the value into a
    /// 16-byte slot and pass `ptr <slot>`; on SysV pass the bare `i128 <val>`.
    /// Every site that hands an `i128` to a runtime helper MUST route through
    /// this so the call instruction matches the declaration on Windows.
    pub(crate) fn fat_i128_call_arg(&mut self, val: &str) -> String {
        if crate::emit::target_is_windows() {
            let slot = self.entry_alloca("i128, align 16");
            writeln!(self.out, "  store i128 {val}, ptr {slot}, align 16").unwrap();
            format!("ptr {slot}")
        } else {
            format!("i128 {val}")
        }
    }

    /// Inline fast path for `gos_rt_vec_len(v) -> i64`. The
    /// `GosVec` heap struct stores `len: i64` at offset 0, so the
    /// runtime helper degenerates to one load. Inlining skips the
    /// FFI call entirely; LLVM then hoists the load when `v` is
    /// loop-invariant.
    pub(crate) fn lower_vec_len_inline(
        &mut self,
        arg: &Operand,
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        let v = self.lower_operand(arg)?;
        // Null-guarded: the runtime returns 0 for a null vec (the
        // empty representation), so the inline load must too.
        let s_id = self.next_ssa;
        self.next_ssa += 1;
        let (ll, lz, lc) = (
            format!("vl_l_{s_id}"),
            format!("vl_z_{s_id}"),
            format!("vl_c_{s_id}"),
        );
        let isnull = self.fresh();
        writeln!(self.out, "  {isnull} = icmp eq ptr {v}, null").unwrap();
        writeln!(self.out, "  br i1 {isnull}, label %{lz}, label %{ll}").unwrap();
        writeln!(self.out, "{ll}:").unwrap();
        let n = self.fresh();
        writeln!(self.out, "  {n} = load i64, ptr {v}{TBAA_HEADER}").unwrap();
        writeln!(self.out, "  br label %{lc}").unwrap();
        writeln!(self.out, "{lz}:").unwrap();
        writeln!(self.out, "  br label %{lc}").unwrap();
        writeln!(self.out, "{lc}:").unwrap();
        let tmp = self.fresh();
        writeln!(self.out, "  {tmp} = phi i64 [ {n}, %{ll} ], [ 0, %{lz} ]").unwrap();
        if !is_unit(self.tcx, self.body.local_ty(destination.local)) {
            let slot = local_slot(destination.local);
            writeln!(self.out, "  store i64 {tmp}, ptr {slot}").unwrap();
        }
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Emits the test that `s` is a compiler-typed Gossamer string whose
    /// header the caller may read inline, branching to `typed` or `slow`.
    ///
    /// A body pointer carries a fixed low-bit shape and is preceded by a tag
    /// byte, and both are checked before anything reads in front of it: a
    /// foreign C string reaching a `String` parameter has neither, and the
    /// bytes before it belong to whoever placed it.
    fn emit_typed_string_guard(&mut self, s: &str, typed: &str, slow: &str) {
        use gossamer_abi::string_layout as sl;
        let id = self.next_ssa;
        self.next_ssa += 1;
        let (shape_b, tag_b) = (format!("sg_shape_{id}"), format!("sg_tag_{id}"));
        let isnull = self.fresh();
        writeln!(self.out, "  {isnull} = icmp eq ptr {s}, null").unwrap();
        writeln!(
            self.out,
            "  br i1 {isnull}, label %{slow}, label %{shape_b}"
        )
        .unwrap();
        writeln!(self.out, "{shape_b}:").unwrap();
        let addr = self.fresh();
        let low = self.fresh();
        let shaped = self.fresh();
        writeln!(self.out, "  {addr} = ptrtoint ptr {s} to i64").unwrap();
        writeln!(self.out, "  {low} = and i64 {addr}, {}", sl::BODY_ADDR_MASK).unwrap();
        writeln!(
            self.out,
            "  {shaped} = icmp eq i64 {low}, {}",
            sl::BODY_ADDR_TAG
        )
        .unwrap();
        writeln!(self.out, "  br i1 {shaped}, label %{tag_b}, label %{slow}").unwrap();
        writeln!(self.out, "{tag_b}:").unwrap();
        let tag_ptr = self.fresh();
        let tag = self.fresh();
        let tag_z = self.fresh();
        writeln!(
            self.out,
            "  {tag_ptr} = getelementptr i8, ptr {s}, i64 {}",
            sl::TAG_OFFSET
        )
        .unwrap();
        writeln!(self.out, "  {tag} = load i8, ptr {tag_ptr}{TBAA_HEADER}").unwrap();
        writeln!(self.out, "  {tag_z} = zext i8 {tag} to i32").unwrap();
        let mut acc: Option<String> = None;
        for candidate in sl::HEADER_TAGS {
            let eq = self.fresh();
            writeln!(self.out, "  {eq} = icmp eq i32 {tag_z}, {candidate}").unwrap();
            acc = Some(match acc {
                None => eq,
                Some(prev) => {
                    let or = self.fresh();
                    writeln!(self.out, "  {or} = or i1 {prev}, {eq}").unwrap();
                    or
                }
            });
        }
        let typed_flag = acc.unwrap_or_else(|| "false".to_string());
        writeln!(
            self.out,
            "  br i1 {typed_flag}, label %{typed}, label %{slow}"
        )
        .unwrap();
    }

    /// Loads a typed string's `len` field, its content's byte length.
    fn emit_typed_string_byte_len(&mut self, s: &str) -> String {
        use gossamer_abi::string_layout as sl;
        let len_ptr = self.fresh();
        let len32 = self.fresh();
        let len = self.fresh();
        writeln!(
            self.out,
            "  {len_ptr} = getelementptr i8, ptr {s}, i64 {}",
            sl::LEN_OFFSET
        )
        .unwrap();
        writeln!(
            self.out,
            "  {len32} = load i32, ptr {len_ptr}, align 1{TBAA_HEADER}"
        )
        .unwrap();
        writeln!(self.out, "  {len} = zext i32 {len32} to i64").unwrap();
        len
    }

    /// Loads the first word of a typed string's character index, which is the
    /// character count or [`INDEX_ASCII`] when a character index equals its
    /// byte offset.
    ///
    /// [`INDEX_ASCII`]: gossamer_abi::string_layout::INDEX_ASCII
    fn emit_typed_string_index_head(&mut self, s: &str) -> String {
        use gossamer_abi::string_layout as sl;
        let cap_ptr = self.fresh();
        let cap32 = self.fresh();
        let cap = self.fresh();
        let foot_off = self.fresh();
        let foot_ptr = self.fresh();
        let head = self.fresh();
        writeln!(
            self.out,
            "  {cap_ptr} = getelementptr i8, ptr {s}, i64 {}",
            sl::CAP_OFFSET
        )
        .unwrap();
        writeln!(
            self.out,
            "  {cap32} = load i32, ptr {cap_ptr}, align 1{TBAA_HEADER}"
        )
        .unwrap();
        writeln!(self.out, "  {cap} = zext i32 {cap32} to i64").unwrap();
        writeln!(self.out, "  {foot_off} = add i64 {cap}, 1").unwrap();
        writeln!(
            self.out,
            "  {foot_ptr} = getelementptr i8, ptr {s}, i64 {foot_off}"
        )
        .unwrap();
        writeln!(
            self.out,
            "  {head} = load i32, ptr {foot_ptr}, align 1{TBAA_HEADER}"
        )
        .unwrap();
        head
    }

    /// Inline fast path for `gos_rt_str_byte_at(s, i) -> i64`.
    ///
    /// The whole operation is a guarded byte load, and the shim is called once
    /// per input byte by any scanner, so the call itself is the cost. An index
    /// outside the content takes the shim, which raises the bounds panic.
    pub(crate) fn lower_str_byte_at_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        let s = self.lower_operand(&args[0])?;
        let i_raw = self.lower_operand(&args[1])?;
        let i = self.widen_to_i64(&args[1], &i_raw);
        let id = self.next_ssa;
        self.next_ssa += 1;
        let (typed_b, read_b, slow_b, cont_b) = (
            format!("sba_t_{id}"),
            format!("sba_r_{id}"),
            format!("sba_s_{id}"),
            format!("sba_c_{id}"),
        );
        self.emit_typed_string_guard(&s, &typed_b, &slow_b);
        writeln!(self.out, "{typed_b}:").unwrap();
        let len = self.emit_typed_string_byte_len(&s);
        let neg = self.fresh();
        let past = self.fresh();
        let oob = self.fresh();
        writeln!(self.out, "  {neg} = icmp slt i64 {i}, 0").unwrap();
        writeln!(self.out, "  {past} = icmp sge i64 {i}, {len}").unwrap();
        writeln!(self.out, "  {oob} = or i1 {neg}, {past}").unwrap();
        writeln!(self.out, "  br i1 {oob}, label %{slow_b}, label %{read_b}").unwrap();
        writeln!(self.out, "{read_b}:").unwrap();
        let byte_ptr = self.fresh();
        let byte = self.fresh();
        let byte_z = self.fresh();
        writeln!(
            self.out,
            "  {byte_ptr} = getelementptr i8, ptr {s}, i64 {i}"
        )
        .unwrap();
        writeln!(self.out, "  {byte} = load i8, ptr {byte_ptr}{TBAA_DATA}").unwrap();
        writeln!(self.out, "  {byte_z} = zext i8 {byte} to i64").unwrap();
        writeln!(self.out, "  br label %{cont_b}").unwrap();
        writeln!(self.out, "{slow_b}:").unwrap();
        declare_rt(&mut self.runtime_refs, "gos_rt_str_byte_at");
        let slow = self.fresh();
        writeln!(
            self.out,
            "  {slow} = call i64 @gos_rt_str_byte_at(ptr {s}, i64 {i})"
        )
        .unwrap();
        writeln!(self.out, "  br label %{cont_b}").unwrap();
        writeln!(self.out, "{cont_b}:").unwrap();
        let out = self.fresh();
        writeln!(
            self.out,
            "  {out} = phi i64 [ {byte_z}, %{read_b} ], [ {slow}, %{slow_b} ]"
        )
        .unwrap();
        self.store_inline_i64_result(&out, destination);
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Inline fast path for `gos_rt_str_byte_len(s) -> i64`.
    pub(crate) fn lower_str_byte_len_inline(
        &mut self,
        arg: &Operand,
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        let s = self.lower_operand(arg)?;
        let id = self.next_ssa;
        self.next_ssa += 1;
        let (typed_b, slow_b, cont_b) = (
            format!("sbl_t_{id}"),
            format!("sbl_s_{id}"),
            format!("sbl_c_{id}"),
        );
        self.emit_typed_string_guard(&s, &typed_b, &slow_b);
        writeln!(self.out, "{typed_b}:").unwrap();
        let len = self.emit_typed_string_byte_len(&s);
        writeln!(self.out, "  br label %{cont_b}").unwrap();
        writeln!(self.out, "{slow_b}:").unwrap();
        declare_rt(&mut self.runtime_refs, "gos_rt_str_byte_len");
        let slow = self.fresh();
        writeln!(
            self.out,
            "  {slow} = call i64 @gos_rt_str_byte_len(ptr {s})"
        )
        .unwrap();
        writeln!(self.out, "  br label %{cont_b}").unwrap();
        writeln!(self.out, "{cont_b}:").unwrap();
        let out = self.fresh();
        writeln!(
            self.out,
            "  {out} = phi i64 [ {len}, %{typed_b} ], [ {slow}, %{slow_b} ]"
        )
        .unwrap();
        self.store_inline_i64_result(&out, destination);
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Inline fast path for `gos_rt_str_char_at(s, i) -> i64`.
    ///
    /// Only the all-ASCII case is inline. There a character index is a byte
    /// offset, so the read is the same guarded byte load `byte_at` does;
    /// anything else needs the index blocks and the UTF-8 decode the shim
    /// already implements.
    pub(crate) fn lower_str_char_at_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        use gossamer_abi::string_layout as sl;
        let s = self.lower_operand(&args[0])?;
        let i_raw = self.lower_operand(&args[1])?;
        let i = self.widen_to_i64(&args[1], &i_raw);
        let id = self.next_ssa;
        self.next_ssa += 1;
        let (typed_b, ascii_b, read_b, slow_b, cont_b) = (
            format!("sca_t_{id}"),
            format!("sca_a_{id}"),
            format!("sca_r_{id}"),
            format!("sca_s_{id}"),
            format!("sca_c_{id}"),
        );
        self.emit_typed_string_guard(&s, &typed_b, &slow_b);
        writeln!(self.out, "{typed_b}:").unwrap();
        let head = self.emit_typed_string_index_head(&s);
        let is_ascii = self.fresh();
        writeln!(
            self.out,
            "  {is_ascii} = icmp eq i32 {head}, {}",
            sl::INDEX_ASCII
        )
        .unwrap();
        writeln!(
            self.out,
            "  br i1 {is_ascii}, label %{ascii_b}, label %{slow_b}"
        )
        .unwrap();
        writeln!(self.out, "{ascii_b}:").unwrap();
        let len = self.emit_typed_string_byte_len(&s);
        let neg = self.fresh();
        let past = self.fresh();
        let oob = self.fresh();
        writeln!(self.out, "  {neg} = icmp slt i64 {i}, 0").unwrap();
        writeln!(self.out, "  {past} = icmp sge i64 {i}, {len}").unwrap();
        writeln!(self.out, "  {oob} = or i1 {neg}, {past}").unwrap();
        // An index outside the content panics, so it leaves the fast path for
        // the shim that words and raises it.
        writeln!(self.out, "  br i1 {oob}, label %{slow_b}, label %{read_b}").unwrap();
        writeln!(self.out, "{read_b}:").unwrap();
        let byte_ptr = self.fresh();
        let byte = self.fresh();
        let byte_z = self.fresh();
        writeln!(
            self.out,
            "  {byte_ptr} = getelementptr i8, ptr {s}, i64 {i}"
        )
        .unwrap();
        writeln!(self.out, "  {byte} = load i8, ptr {byte_ptr}{TBAA_DATA}").unwrap();
        writeln!(self.out, "  {byte_z} = zext i8 {byte} to i64").unwrap();
        writeln!(self.out, "  br label %{cont_b}").unwrap();
        writeln!(self.out, "{slow_b}:").unwrap();
        declare_rt(&mut self.runtime_refs, "gos_rt_str_char_at");
        let slow = self.fresh();
        writeln!(
            self.out,
            "  {slow} = call i64 @gos_rt_str_char_at(ptr {s}, i64 {i})"
        )
        .unwrap();
        writeln!(self.out, "  br label %{cont_b}").unwrap();
        writeln!(self.out, "{cont_b}:").unwrap();
        let out = self.fresh();
        writeln!(
            self.out,
            "  {out} = phi i64 [ {byte_z}, %{read_b} ], [ {slow}, %{slow_b} ]"
        )
        .unwrap();
        self.store_inline_i64_result(&out, destination);
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Stores an inline fast path's `i64` result, skipping a unit destination.
    ///
    /// The destination's own type decides the store: a character index answers
    /// a `char`, which is narrower than the word the fast path computed.
    fn store_inline_i64_result(&mut self, value: &str, destination: &Place) {
        let dest_ty = self.body.local_ty(destination.local);
        if is_unit(self.tcx, dest_ty) {
            return;
        }
        let rendered = render_ty(self.tcx, dest_ty);
        let slot = local_slot(destination.local);
        self.store_i64_as(value, &rendered, &slot);
    }

    /// Inline fast path for `gos_rt_str_len(s) -> i64`.
    pub(crate) fn lower_str_len_inline(
        &mut self,
        arg: &Operand,
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        if let Some(len) = self.const_string_len(arg) {
            if !is_unit(self.tcx, self.body.local_ty(destination.local)) {
                let slot = local_slot(destination.local);
                writeln!(self.out, "  store i64 {len}, ptr {slot}").unwrap();
            }
            emit_terminator_branch(&mut self.out, target);
            return Ok(());
        }
        use gossamer_abi::string_layout as sl;
        let s_v = self.lower_operand(arg)?;
        // A runtime string carries its character count in the index that
        // follows its content, and the all-ASCII case states itself with a
        // sentinel so the count is the byte length. Reading both inline is
        // what lets `while i < s.len()` hoist its bound out of the loop: an
        // opaque call there is re-evaluated on every iteration.
        let id = self.next_ssa;
        self.next_ssa += 1;
        let (typed_b, ascii_b, slow_b, cont_b) = (
            format!("sl_t_{id}"),
            format!("sl_a_{id}"),
            format!("sl_s_{id}"),
            format!("sl_c_{id}"),
        );
        self.emit_typed_string_guard(&s_v, &typed_b, &slow_b);
        writeln!(self.out, "{typed_b}:").unwrap();
        let head = self.emit_typed_string_index_head(&s_v);
        let is_ascii = self.fresh();
        writeln!(
            self.out,
            "  {is_ascii} = icmp eq i32 {head}, {}",
            sl::INDEX_ASCII
        )
        .unwrap();
        writeln!(
            self.out,
            "  br i1 {is_ascii}, label %{ascii_b}, label %{slow_b}"
        )
        .unwrap();
        writeln!(self.out, "{ascii_b}:").unwrap();
        let len = self.emit_typed_string_byte_len(&s_v);
        writeln!(self.out, "  br label %{cont_b}").unwrap();
        writeln!(self.out, "{slow_b}:").unwrap();
        declare_rt(&mut self.runtime_refs, "gos_rt_str_len");
        let tmp = self.fresh();
        writeln!(self.out, "  {tmp} = call i64 @gos_rt_str_len(ptr {s_v})").unwrap();
        writeln!(self.out, "  br label %{cont_b}").unwrap();
        writeln!(self.out, "{cont_b}:").unwrap();
        let out = self.fresh();
        writeln!(
            self.out,
            "  {out} = phi i64 [ {len}, %{ascii_b} ], [ {tmp}, %{slow_b} ]"
        )
        .unwrap();
        self.store_inline_i64_result(&out, destination);
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Character count of a string operand whose text is known here.
    ///
    /// `String::len` counts Unicode scalars, so a literal folds to its
    /// character count rather than to the byte length its Rust `str` reports;
    /// the two differ for every literal outside ASCII.
    fn const_string_len(&self, arg: &Operand) -> Option<usize> {
        self.const_string_text(arg).map(|text| text.chars().count())
    }

    /// The text of a string operand known here: a constant, or an immutable
    /// local whose every write is that one constant. A local's slot starts
    /// null, which is not a value the program reads; any other write (a
    /// value from another local, a call's answer, a field store) means the
    /// local can hold something else at the read.
    pub(crate) fn const_string_text<'s>(&'s self, arg: &'s Operand) -> Option<&'s str> {
        use gossamer_mir::{ConstValue, Rvalue, StatementKind, Terminator};
        match arg {
            Operand::Const(ConstValue::Str(text)) => Some(text.as_str()),
            Operand::Copy(place) if place.projection.is_empty() => {
                let local = place.local;
                let decl = self.body.locals.get(local.0 as usize)?;
                if decl.mutable {
                    return None;
                }
                let mut found = None;
                for block in &self.body.blocks {
                    for stmt in &block.stmts {
                        let StatementKind::Assign {
                            place: assigned,
                            rvalue,
                        } = &stmt.kind
                        else {
                            continue;
                        };
                        if assigned.local != local {
                            continue;
                        }
                        if !assigned.projection.is_empty() {
                            return None;
                        }
                        match rvalue {
                            Rvalue::Use(Operand::Const(ConstValue::Str(text))) => {
                                if found.is_some_and(|seen: &str| seen != text.as_str()) {
                                    return None;
                                }
                                found = Some(text.as_str());
                            }
                            Rvalue::Use(Operand::Const(ConstValue::Int(0))) => {}
                            _ => return None,
                        }
                    }
                    if let Terminator::Call { destination, .. } = &block.terminator
                        && destination.local == local
                    {
                        return None;
                    }
                }
                found
            }
            _ => None,
        }
    }

    /// Inline fast path for
    /// `gos_rt_stream_write_byte_array(stream, arr, len)`.
    ///
    /// Pack the low byte of every i64 slot in `arr[..len]`
    /// directly into the stdout buffer. The stream-fd check is
    /// hoisted (via `!invariant.load !0`); when we know the fd
    /// is 1 we drop into a tight pack loop that LLVM unrolls
    /// when `len` is compile-time-known. For the fasta_block /
    /// fasta_mt programs `len` is `line_len + 1` â¤ 61 and the
    /// buffer is rarely full, so the slow path almost never
    /// fires.
    ///
    /// Layout summary:
    /// ```llvm
    ///   %fd = load i32, ptr %stream, !invariant.load !0
    ///   %is_stdout = icmp eq i32 %fd, 1
    ///   br i1 %is_stdout, label %fast_check, label %slow_call
    /// fast_check:
    ///   %len = load i64, ptr @GOS_RT_STDOUT_LEN
    ///   %sum = add i64 %len, %wlen
    ///   %fits = icmp ule i64 %sum, 8192
    ///   br i1 %fits, label %pack, label %slow_call
    /// pack:
    ///   %i = phi i64 [0, %fast_check], [%inext, %pack_body]
    ///   %done = icmp uge i64 %i, %wlen
    ///   br i1 %done, label %store_len, label %pack_body
    /// pack_body:
    ///   %src = getelementptr i64, ptr %arr, i64 %i
    ///   %v = load i64, ptr %src
    ///   %byte = trunc i64 %v to i8
    ///   %dst = getelementptr i8, ptr @GOS_RT_STDOUT_BYTES, i64 %newlen
    ///   store i8 %byte, ptr %dst
    ///   ; loop
    /// store_len:
    ///   store i64 %sum, ptr @GOS_RT_STDOUT_LEN
    ///   br label %end
    /// slow_call:
    ///   call void @gos_rt_stream_write_byte_array(...)
    ///   br label %end
    /// end:
    /// ```
    pub(crate) fn lower_stream_write_byte_array_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        for sym in [
            "gos_rt_stdout_acquire",
            "gos_rt_stdout_release",
            "gos_rt_stream_write_byte_array",
        ] {
            declare_rt(&mut self.runtime_refs, sym);
        }
        let stream_v = self.lower_operand(&args[0])?;
        let arr_v = self.lower_operand(&args[1])?;
        let len_v = self.lower_operand(&args[2])?;
        let suffix = self.next_ssa;
        self.next_ssa += 1;
        let fast_check = format!("wba_check_{suffix}");
        let pack_header = format!("wba_pack_{suffix}");
        let pack_body = format!("wba_body_{suffix}");
        let store_len_lbl = format!("wba_store_{suffix}");
        let slow = format!("wba_slow_{suffix}");
        let end = format!("wba_end_{suffix}");

        // fd check
        let fd = self.fresh();
        writeln!(
            self.out,
            "  {fd} = load i32, ptr {stream_v}, !invariant.load !0"
        )
        .unwrap();
        let is_stdout = self.fresh();
        writeln!(self.out, "  {is_stdout} = icmp eq i32 {fd}, 1").unwrap();
        writeln!(
            self.out,
            "  br i1 {is_stdout}, label %{fast_check}, label %{slow}"
        )
        .unwrap();

        // Capacity check. Acquire the stdout lock before the
        // `LEN` load so the read + `LEN` store on the inline
        // path are atomic with respect to other goroutines.
        // The lock is released along every exit (store_len,
        // and the slow-call branch).
        writeln!(self.out, "{fast_check}:").unwrap();
        writeln!(self.out, "  call void @gos_rt_stdout_acquire()").unwrap();
        let cur_len = self.fresh();
        writeln!(self.out, "  {cur_len} = load i64, ptr @GOS_RT_STDOUT_LEN").unwrap();
        let new_len = self.fresh();
        writeln!(self.out, "  {new_len} = add i64 {cur_len}, {len_v}").unwrap();
        let fits = self.fresh();
        writeln!(self.out, "  {fits} = icmp ule i64 {new_len}, 8192").unwrap();
        let fits_release = format!("wba_nofit_rel_{suffix}");
        writeln!(
            self.out,
            "  br i1 {fits}, label %{pack_header}, label %{fits_release}"
        )
        .unwrap();
        writeln!(self.out, "{fits_release}:").unwrap();
        writeln!(self.out, "  call void @gos_rt_stdout_release()").unwrap();
        writeln!(self.out, "  br label %{slow}").unwrap();

        // Pack loop header (PHI for the loop counter).
        writeln!(self.out, "{pack_header}:").unwrap();
        let i_phi = self.fresh();
        writeln!(
            self.out,
            "  {i_phi} = phi i64 [ 0, %{fast_check} ], [ %t_inext_{suffix}, %{pack_body} ]",
        )
        .unwrap();
        let done = self.fresh();
        writeln!(self.out, "  {done} = icmp uge i64 {i_phi}, {len_v}").unwrap();
        writeln!(
            self.out,
            "  br i1 {done}, label %{store_len_lbl}, label %{pack_body}"
        )
        .unwrap();

        // Pack body - read arr[i], pack into buf[cur_len + i].
        writeln!(self.out, "{pack_body}:").unwrap();
        let src = self.fresh();
        writeln!(
            self.out,
            "  {src} = getelementptr i64, ptr {arr_v}, i64 {i_phi}"
        )
        .unwrap();
        let raw = self.fresh();
        writeln!(self.out, "  {raw} = load i64, ptr {src}").unwrap();
        let byte = self.fresh();
        writeln!(self.out, "  {byte} = trunc i64 {raw} to i8").unwrap();
        let dst_off = self.fresh();
        writeln!(self.out, "  {dst_off} = add i64 {cur_len}, {i_phi}").unwrap();
        let dst = self.fresh();
        writeln!(
            self.out,
            "  {dst} = getelementptr i8, ptr @GOS_RT_STDOUT_BYTES, i64 {dst_off}"
        )
        .unwrap();
        writeln!(self.out, "  store i8 {byte}, ptr {dst}").unwrap();
        // increment counter - must use the exact name we
        // forward-referenced in the PHI above.
        writeln!(self.out, "  %t_inext_{suffix} = add i64 {i_phi}, 1").unwrap();
        writeln!(self.out, "  br label %{pack_header}").unwrap();

        // Store the new length once we've packed the whole block,
        // then release the stdout lock acquired in fast_check.
        writeln!(self.out, "{store_len_lbl}:").unwrap();
        writeln!(self.out, "  store i64 {new_len}, ptr @GOS_RT_STDOUT_LEN").unwrap();
        writeln!(self.out, "  call void @gos_rt_stdout_release()").unwrap();
        writeln!(self.out, "  br label %{end}").unwrap();

        // Slow path: fall back to the runtime helper.
        writeln!(self.out, "{slow}:").unwrap();
        writeln!(
            self.out,
            "  call void @gos_rt_stream_write_byte_array(ptr {stream_v}, ptr {arr_v}, i64 {len_v})"
        )
        .unwrap();
        writeln!(self.out, "  br label %{end}").unwrap();

        // End - destination is `()`; nothing to store.
        writeln!(self.out, "{end}:").unwrap();
        let _ = destination;
        match target {
            Some(t) => writeln!(self.out, "  br label %bb{}", t.as_u32()).unwrap(),
            None => writeln!(self.out, "  unreachable").unwrap(),
        }
        Ok(())
    }

    /// The address of a content key's slots. A reference to an aggregate
    /// already names the storage the descriptor reads - a snapshot slot, a
    /// borrowed struct - so the pointer travels as it is; anything else
    /// takes the element-slot form.
    pub(crate) fn skey_slot_address(&mut self, arg: &Operand) -> Result<String, BuildError> {
        if let Operand::Copy(p) = arg
            && let TyKind::Ref { inner, .. } = self.tcx.kind_of(self.place_leaf_ty(p))
            && (is_aggregate(self.tcx, *inner) || self.tcx.is_wide_int(*inner))
            && slot_count(self.tcx, *inner).is_some()
        {
            let value = self.lower_operand(arg)?;
            let ty = self.operand_llvm_ty(arg);
            if ty == "ptr" {
                return Ok(value);
            }
            let tmp = self.fresh();
            writeln!(self.out, "  {tmp} = inttoptr {ty} {value} to ptr").unwrap();
            return Ok(tmp);
        }
        self.elem_slot_address(arg)
    }

    /// The address of an element's slots: the operand's own storage when it
    /// is a multi-slot aggregate, else a fresh slot holding its word. The
    /// element store copies its own stride from whatever this addresses.
    pub(crate) fn elem_slot_address(&mut self, arg: &Operand) -> Result<String, BuildError> {
        if let Operand::Copy(p) = arg
            && is_aggregate(self.tcx, self.place_leaf_ty(p))
            && slot_count(self.tcx, self.place_leaf_ty(p)).is_some()
        {
            return Ok(if p.projection.is_empty() {
                local_slot(p.local)
            } else {
                self.lower_place_address(p)
            });
        }
        let val_v = self.lower_operand(arg)?;
        let val_ty = self.operand_llvm_ty(arg);
        let slot = self.entry_alloca("i128, align 16");
        let stored = if val_ty == "i128" {
            val_v
        } else {
            self.coerce_llvm_value(&val_v, &val_ty, "i128")
        };
        writeln!(self.out, "  store i128 {stored}, ptr {slot}").unwrap();
        Ok(slot)
    }

    /// A slot container's wide push: `gos_rt_deque_push_{back,front}_wide`
    /// copies the element store's own stride from the address handed over,
    /// so the element's slots are passed by address - its stack slot for an
    /// aggregate, a fresh 16-byte spill for a by-value `Option` / `Result`
    /// carrier.
    pub(crate) fn lower_container_push_wide(
        &mut self,
        sym: &str,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        let recv_v = self.lower_operand(&args[0])?;
        let recv_ty = self.operand_llvm_ty(&args[0]);
        let recv_ptr = if recv_ty == "ptr" {
            recv_v
        } else {
            let tmp = self.fresh();
            writeln!(self.out, "  {tmp} = inttoptr {recv_ty} {recv_v} to ptr").unwrap();
            tmp
        };
        let elem_addr = self.elem_slot_address(&args[1])?;
        declare_rt(&mut self.runtime_refs, sym);
        writeln!(
            self.out,
            "  call void @{sym}(ptr {recv_ptr}, ptr {elem_addr})"
        )
        .unwrap();
        if !is_unit(self.tcx, self.body.local_ty(destination.local)) {
            let dest_ty = render_ty(self.tcx, self.body.local_ty(destination.local));
            let dslot = local_slot(destination.local);
            let zero = match dest_ty.as_str() {
                "ptr" => "null".to_string(),
                "double" | "float" => "0.0".to_string(),
                _ => "0".to_string(),
            };
            writeln!(self.out, "  store {dest_ty} {zero}, ptr {dslot}").unwrap();
        }
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// The element stride a slot container's own type settles, where the
    /// element owns no reference-counted child.
    ///
    /// `Deque`, `Queue` and `Stack` all hold their elements in one `GosVec`
    /// at the same stride a `Vec<T>` would, so an element whose leaves are
    /// all scalars is moved in and out by its bytes alone.
    /// True when a slot container's element is a one-word scalar, the element
    /// the one-word push and pop entry points carry by value. A one-field
    /// struct or tuple is also one slot wide, but it crosses as the address of
    /// its slots, so it keeps the entry points that know that.
    pub(crate) fn container_operand_word_scalar(&self, op: &Operand) -> bool {
        if self.container_operand_scalar_stride(op) != Some(8) {
            return false;
        }
        let Operand::Copy(pl) = op else {
            return false;
        };
        let mut ty = self.place_leaf_ty(pl);
        while let Some(TyKind::Ref { inner, .. }) = self.tcx.kind(ty) {
            ty = *inner;
        }
        let Some(TyKind::Adt { substs, .. }) = self.tcx.kind(ty) else {
            return false;
        };
        substs
            .types()
            .first()
            .is_some_and(|elem| !is_aggregate(self.tcx, *elem))
    }

    pub(crate) fn container_operand_scalar_stride(&self, op: &Operand) -> Option<i64> {
        /// `Deque`, `Queue`, and `Stack`, by the sentinel `DefId` each carries.
        const CONTAINER_DEF_LOCALS: [u32; 3] = [u32::MAX - 19, u32::MAX - 31, u32::MAX - 32];
        let Operand::Copy(pl) = op else {
            return None;
        };
        let mut ty = self.place_leaf_ty(pl);
        while let Some(TyKind::Ref { inner, .. }) = self.tcx.kind(ty) {
            ty = *inner;
        }
        let Some(TyKind::Adt { def, substs }) = self.tcx.kind(ty) else {
            return None;
        };
        if !CONTAINER_DEF_LOCALS.contains(&def.local) {
            return None;
        }
        let elem = *substs.types().first()?;
        // The stride is the one the store's constructor gave it, the element's
        // slot footprint, which is narrower than a word for `char` and `bool`.
        let packs = self.tcx.vec_narrow_scalar(elem).is_some() || self.tcx.vec_packs_f32(elem);
        (self.tcx.scalar_leaves_only(elem)
            && !packs
            && crate::lower::settled_elem_bytes(self.tcx, elem).is_some())
        .then(|| i64::from(self.tcx.slot_bytes(elem)))
    }

    /// Inline the spare-capacity path of a slot container's back push.
    ///
    /// The element store grows at its end, so a push with capacity in hand is
    /// one copy and a length bump. A store whose dead prefix has grown enough
    /// to be reclaimed, and one that has to grow, stay with the shim - both
    /// move the whole live range, which is not a fast path.
    pub(crate) fn lower_deque_push_back_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
        bytes: i64,
        elem_kind: DequePushElem,
    ) -> Result<(), BuildError> {
        let shim = match elem_kind {
            DequePushElem::Slots => "gos_rt_deque_push_back_wide",
            DequePushElem::Word => "gos_rt_deque_push_back",
        };
        declare_rt(&mut self.runtime_refs, shim);
        let deque_ptr = self.vec_operand_ptr(&args[0])?;
        let elem = match elem_kind {
            DequePushElem::Slots => self.elem_slot_address(&args[1])?,
            DequePushElem::Word => {
                let value = self.lower_operand(&args[1])?;
                self.widen_to_i64(&args[1], &value)
            }
        };
        let s = self.next_ssa;
        self.next_ssa += 1;
        let (check, fast, slow, cont) = (
            format!("dpb_check_{s}"),
            format!("dpb_fast_{s}"),
            format!("dpb_slow_{s}"),
            format!("dpb_cont_{s}"),
        );
        let (len, data, vecp) = self.emit_deque_store_probe(&deque_ptr, &check, &slow);
        let head = self.fresh();
        let head_addr = self.fresh();
        writeln!(
            self.out,
            "  {head_addr} = getelementptr i8, ptr {deque_ptr}, i64 8"
        )
        .unwrap();
        writeln!(
            self.out,
            "  {head} = load i64, ptr {head_addr}{TBAA_HEADER}"
        )
        .unwrap();
        let cap_addr = self.fresh();
        writeln!(
            self.out,
            "  {cap_addr} = getelementptr i8, ptr {vecp}, i64 8"
        )
        .unwrap();
        let cap = self.fresh();
        writeln!(self.out, "  {cap} = load i64, ptr {cap_addr}{TBAA_HEADER}").unwrap();
        let head2 = self.fresh();
        writeln!(self.out, "  {head2} = mul i64 {head}, 2").unwrap();
        let reclaim = self.fresh();
        writeln!(self.out, "  {reclaim} = icmp sge i64 {head2}, {len}").unwrap();
        let full = self.fresh();
        writeln!(self.out, "  {full} = icmp sge i64 {len}, {cap}").unwrap();
        let bad = self.fresh();
        writeln!(self.out, "  {bad} = or i1 {reclaim}, {full}").unwrap();
        writeln!(self.out, "  br i1 {bad}, label %{slow}, label %{fast}").unwrap();
        writeln!(self.out, "{fast}:").unwrap();
        let off = self.fresh();
        writeln!(self.out, "  {off} = mul i64 {len}, {bytes}").unwrap();
        let ea = self.elem_addr(&data, &off);
        match elem_kind {
            DequePushElem::Slots => self.emit_small_aggregate_copy(&ea, &elem, bytes),
            DequePushElem::Word => {
                writeln!(self.out, "  store i64 {elem}, ptr {ea}{TBAA_DATA}").unwrap();
            }
        }
        let len1 = self.fresh();
        writeln!(self.out, "  {len1} = add i64 {len}, 1").unwrap();
        writeln!(self.out, "  store i64 {len1}, ptr {vecp}{TBAA_HEADER}").unwrap();
        let _ = self.emit_vec_mutation_bump(&vecp);
        writeln!(self.out, "  br label %{cont}").unwrap();
        let cold_start = self.out.len();
        writeln!(self.out, "{slow}:").unwrap();
        // Growing can report a capacity past the address space.
        self.emit_panic_site_line();
        let (elem_ty, elem) = match elem_kind {
            DequePushElem::Slots => ("ptr", self.pushed_element_for_shim(&elem, bytes)),
            DequePushElem::Word => ("i64", elem),
        };
        writeln!(
            self.out,
            "  call void @{shim}(ptr {deque_ptr}, {elem_ty} {elem})"
        )
        .unwrap();
        writeln!(self.out, "  br label %{cont}").unwrap();
        self.mark_cold(cold_start);
        writeln!(self.out, "{cont}:").unwrap();
        if !is_unit(self.tcx, self.body.local_ty(destination.local)) {
            let dest_ty = render_ty(self.tcx, self.body.local_ty(destination.local));
            let dslot = local_slot(destination.local);
            let zero = match dest_ty.as_str() {
                "ptr" => "null",
                "double" | "float" => "0.0",
                _ => "0",
            };
            writeln!(self.out, "  store {dest_ty} {zero}, ptr {dslot}").unwrap();
        }
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Inline the front pop of a slot container whose dead prefix is not yet
    /// due for reclamation: the front element's bytes move into the caller's
    /// storage and the live range starts one element later.
    pub(crate) fn lower_deque_pop_front_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
        bytes: i64,
    ) -> Result<(), BuildError> {
        declare_rt(&mut self.runtime_refs, "gos_rt_deque_pop_front_into");
        let deque_ptr = self.vec_operand_ptr(&args[0])?;
        let out = self.vec_operand_ptr(&args[1])?;
        let s = self.next_ssa;
        self.next_ssa += 1;
        let (check, fast, slow, cont) = (
            format!("dpf_check_{s}"),
            format!("dpf_fast_{s}"),
            format!("dpf_slow_{s}"),
            format!("dpf_cont_{s}"),
        );
        let (len, data, _vecp) = self.emit_deque_store_probe(&deque_ptr, &check, &slow);
        let head_addr = self.fresh();
        writeln!(
            self.out,
            "  {head_addr} = getelementptr i8, ptr {deque_ptr}, i64 8"
        )
        .unwrap();
        let head = self.fresh();
        writeln!(
            self.out,
            "  {head} = load i64, ptr {head_addr}{TBAA_HEADER}"
        )
        .unwrap();
        // Reclaiming the dead prefix is the push's business: it is what
        // needs the room, and it is the only side that can bound the store.
        // A pop only moves the live range's start, so it stays fast for as
        // long as there is an element there.
        let empty = self.fresh();
        writeln!(self.out, "  {empty} = icmp sge i64 {head}, {len}").unwrap();
        writeln!(self.out, "  br i1 {empty}, label %{slow}, label %{fast}").unwrap();
        writeln!(self.out, "{fast}:").unwrap();
        let off = self.fresh();
        writeln!(self.out, "  {off} = mul i64 {head}, {bytes}").unwrap();
        let ea = self.elem_addr(&data, &off);
        let fast_words = self.read_popped_element(&out, &ea, bytes);
        let head1 = self.fresh();
        writeln!(self.out, "  {head1} = add i64 {head}, 1").unwrap();
        writeln!(
            self.out,
            "  store i64 {head1}, ptr {head_addr}{TBAA_HEADER}"
        )
        .unwrap();
        writeln!(self.out, "  br label %{cont}").unwrap();
        let cold_start = self.out.len();
        writeln!(self.out, "{slow}:").unwrap();
        let spill = self.popped_element_spill(&out, &fast_words);
        let called = self.fresh();
        writeln!(
            self.out,
            "  {called} = call i64 @gos_rt_deque_pop_front_into(ptr {deque_ptr}, ptr {spill})"
        )
        .unwrap();
        let slow_words = self.load_words(&spill, fast_words.len(), "");
        writeln!(self.out, "  br label %{cont}").unwrap();
        self.mark_cold(cold_start);
        writeln!(self.out, "{cont}:").unwrap();
        let disc = self.fresh();
        writeln!(
            self.out,
            "  {disc} = phi i64 [ 0, %{fast} ], [ {called}, %{slow} ]"
        )
        .unwrap();
        self.store_popped_element(&out, (&fast_words, &fast), (&slow_words, &slow));
        if !is_unit(self.tcx, self.body.local_ty(destination.local)) {
            let dest_ty = render_ty(self.tcx, self.body.local_ty(destination.local));
            let dslot = local_slot(destination.local);
            self.store_i64_as(&disc, &dest_ty, &dslot);
        }
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Emits the guard reaching a slot container's element store, branching to
    /// `slow` where there is none, and answers its length, data pointer, and
    /// the store itself. Leaves the emitter in the `check` block.
    /// Inline the front pop of a slot container of one-word scalars into the
    /// `Option` carrier the program reads: the front word is the payload and
    /// the live range starts one element later. An empty or unallocated
    /// store answers through the shim, which also owns reclaiming the dead
    /// prefix.
    pub(crate) fn lower_deque_pop_front_word_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        declare_rt(&mut self.runtime_refs, "gos_rt_deque_pop_front");
        let deque_ptr = self.vec_operand_ptr(&args[0])?;
        let s = self.next_ssa;
        self.next_ssa += 1;
        let (check, fast, slow, cont) = (
            format!("dpw_check_{s}"),
            format!("dpw_fast_{s}"),
            format!("dpw_slow_{s}"),
            format!("dpw_cont_{s}"),
        );
        let (len, data, _vecp) = self.emit_deque_store_probe(&deque_ptr, &check, &slow);
        let head_addr = self.fresh();
        writeln!(
            self.out,
            "  {head_addr} = getelementptr i8, ptr {deque_ptr}, i64 8"
        )
        .unwrap();
        let head = self.fresh();
        writeln!(
            self.out,
            "  {head} = load i64, ptr {head_addr}{TBAA_HEADER}"
        )
        .unwrap();
        let empty = self.fresh();
        writeln!(self.out, "  {empty} = icmp sge i64 {head}, {len}").unwrap();
        writeln!(self.out, "  br i1 {empty}, label %{slow}, label %{fast}").unwrap();
        writeln!(self.out, "{fast}:").unwrap();
        let off = self.fresh();
        writeln!(self.out, "  {off} = mul i64 {head}, 8").unwrap();
        let ea = self.elem_addr(&data, &off);
        let word = self.fresh();
        writeln!(self.out, "  {word} = load i64, ptr {ea}{TBAA_DATA}").unwrap();
        let head1 = self.fresh();
        writeln!(self.out, "  {head1} = add i64 {head}, 1").unwrap();
        writeln!(
            self.out,
            "  store i64 {head1}, ptr {head_addr}{TBAA_HEADER}"
        )
        .unwrap();
        let payload128 = self.fresh();
        writeln!(self.out, "  {payload128} = zext i64 {word} to i128").unwrap();
        let packed_some = self.fresh();
        writeln!(self.out, "  {packed_some} = shl i128 {payload128}, 64").unwrap();
        writeln!(self.out, "  br label %{cont}").unwrap();
        let cold_start = self.out.len();
        writeln!(self.out, "{slow}:").unwrap();
        let called = self.fresh();
        writeln!(
            self.out,
            "  {called} = call i128 @gos_rt_deque_pop_front(ptr {deque_ptr})"
        )
        .unwrap();
        writeln!(self.out, "  br label %{cont}").unwrap();
        self.mark_cold(cold_start);
        writeln!(self.out, "{cont}:").unwrap();
        let packed = self.fresh();
        writeln!(
            self.out,
            "  {packed} = phi i128 [ {packed_some}, %{fast} ], [ {called}, %{slow} ]"
        )
        .unwrap();
        let slot = local_slot(destination.local);
        writeln!(self.out, "  store i128 {packed}, ptr {slot}, align 8").unwrap();
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    fn emit_deque_store_probe(
        &mut self,
        deque_ptr: &str,
        check: &str,
        slow: &str,
    ) -> (String, String, String) {
        let isnull = self.fresh();
        writeln!(self.out, "  {isnull} = icmp eq ptr {deque_ptr}, null").unwrap();
        let vec_check = format!("{check}_store");
        writeln!(
            self.out,
            "  br i1 {isnull}, label %{slow}, label %{vec_check}"
        )
        .unwrap();
        writeln!(self.out, "{vec_check}:").unwrap();
        let vecp = self.fresh();
        writeln!(
            self.out,
            "  {vecp} = load ptr, ptr {deque_ptr}{TBAA_HEADER}"
        )
        .unwrap();
        let novec = self.fresh();
        writeln!(self.out, "  {novec} = icmp eq ptr {vecp}, null").unwrap();
        writeln!(self.out, "  br i1 {novec}, label %{slow}, label %{check}").unwrap();
        writeln!(self.out, "{check}:").unwrap();
        let (len, data) = self.vec_header_len_data(&vecp);
        let nodata = self.fresh();
        writeln!(self.out, "  {nodata} = icmp eq ptr {data}, null").unwrap();
        let data_ok = format!("{check}_data");
        writeln!(
            self.out,
            "  br i1 {nodata}, label %{slow}, label %{data_ok}"
        )
        .unwrap();
        writeln!(self.out, "{data_ok}:").unwrap();
        (len, data, vecp)
    }

    /// The multiple-of-eight element width an inline word-wise exchange
    /// handles, for a `Vec` whose element type settles its stride.
    pub(crate) fn vec_operand_word_multiple_stride(&self, op: &Operand) -> Option<i64> {
        let bytes = self.vec_operand_elem_bytes(op)?;
        (bytes > 0 && bytes % 8 == 0 && bytes <= 32).then_some(bytes)
    }

    /// Loads `words` consecutive 8-byte words starting at `base`.
    fn load_words(&mut self, base: &str, words: usize, tbaa: &str) -> Vec<String> {
        (0..words)
            .map(|i| {
                let addr = self.fresh();
                writeln!(
                    self.out,
                    "  {addr} = getelementptr i8, ptr {base}, i64 {}",
                    i * 8
                )
                .unwrap();
                let word = self.fresh();
                writeln!(self.out, "  {word} = load i64, ptr {addr}, align 8{tbaa}").unwrap();
                word
            })
            .collect()
    }

    /// Reads the element at `elem` that an inline pop hands to the caller's
    /// storage `out`. An element of a few whole words is answered as values,
    /// for [`Self::store_popped_element`] to write once both paths join: the
    /// caller's storage is then written in this body alone, never through the
    /// shim, so its fields stay in registers. Any other element is copied to
    /// `out` here and the answer is empty.
    fn read_popped_element(&mut self, out: &str, elem: &str, bytes: i64) -> Vec<String> {
        if bytes % 8 == 0 && bytes <= 32 {
            let words = usize::try_from(bytes / 8).unwrap_or(0);
            return self.load_words(elem, words, TBAA_DATA);
        }
        writeln!(
            self.out,
            "  call void @llvm.memcpy.p0.p0.i64(ptr {out}, ptr {elem}, i64 {bytes}, i1 false)"
        )
        .unwrap();
        Vec::new()
    }

    /// Where the shim of an inline pop writes the element: storage of this
    /// body's own when the fast path answered `fast_words`, else `out`.
    fn popped_element_spill(&mut self, out: &str, fast_words: &[String]) -> String {
        if fast_words.is_empty() {
            out.to_string()
        } else {
            self.entry_alloca(&format!("[{} x i64], align 8", fast_words.len()))
        }
    }

    /// Writes the words an inline pop read on its fast path, or its shim
    /// wrote on its slow path, to the caller's storage `out`. Each side is
    /// its words and the block they come from.
    fn store_popped_element(
        &mut self,
        out: &str,
        (fast_words, fast): (&[String], &str),
        (slow_words, slow): (&[String], &str),
    ) {
        // Every phi of a block precedes its other instructions.
        let merged: Vec<String> = fast_words
            .iter()
            .zip(slow_words)
            .map(|(fast_word, slow_word)| {
                let word = self.fresh();
                writeln!(
                    self.out,
                    "  {word} = phi i64 [ {fast_word}, %{fast} ], [ {slow_word}, %{slow} ]"
                )
                .unwrap();
                word
            })
            .collect();
        for (i, word) in merged.iter().enumerate() {
            let dst = self.fresh();
            writeln!(
                self.out,
                "  {dst} = getelementptr i8, ptr {out}, i64 {}",
                i * 8
            )
            .unwrap();
            writeln!(self.out, "  store i64 {word}, ptr {dst}, align 8").unwrap();
        }
    }

    /// Inline `gos_rt_vec_pop_into(vec, out)`: the last element's bytes move
    /// into the caller's storage and the length drops by one.
    ///
    /// The shim copies the element whatever its kind - a pop moves the
    /// vector's share out rather than duplicating it - so the only thing the
    /// inline form needs from the type is a settled stride.
    pub(crate) fn lower_vec_pop_into_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
        bytes: i64,
    ) -> Result<(), BuildError> {
        declare_rt(&mut self.runtime_refs, "gos_rt_vec_pop_into");
        let vec_ptr = self.vec_operand_ptr(&args[0])?;
        let out = self.vec_operand_ptr(&args[1])?;
        let s = self.next_ssa;
        self.next_ssa += 1;
        let (check, pop, slow, cont) = (
            format!("vpi_check_{s}"),
            format!("vpi_pop_{s}"),
            format!("vpi_slow_{s}"),
            format!("vpi_cont_{s}"),
        );
        let isnull = self.fresh();
        writeln!(self.out, "  {isnull} = icmp eq ptr {vec_ptr}, null").unwrap();
        writeln!(self.out, "  br i1 {isnull}, label %{slow}, label %{check}").unwrap();
        writeln!(self.out, "{check}:").unwrap();
        let (len, data) = self.vec_header_len_data(&vec_ptr);
        let empty = self.fresh();
        writeln!(self.out, "  {empty} = icmp sle i64 {len}, 0").unwrap();
        let nodata = self.fresh();
        writeln!(self.out, "  {nodata} = icmp eq ptr {data}, null").unwrap();
        let bad = self.fresh();
        writeln!(self.out, "  {bad} = or i1 {empty}, {nodata}").unwrap();
        writeln!(self.out, "  br i1 {bad}, label %{slow}, label %{pop}").unwrap();
        writeln!(self.out, "{pop}:").unwrap();
        let newlen = self.fresh();
        writeln!(self.out, "  {newlen} = sub i64 {len}, 1").unwrap();
        writeln!(self.out, "  store i64 {newlen}, ptr {vec_ptr}{TBAA_HEADER}").unwrap();
        let popped = self.emit_vec_mutation_bump(&vec_ptr);
        let off = self.fresh();
        writeln!(self.out, "  {off} = mul i64 {newlen}, {bytes}").unwrap();
        let ea = self.elem_addr(&data, &off);
        // An element of a few whole words travels as values: the caller's
        // storage is then written here alone, never through the shim, so its
        // fields stay in registers.
        let fast_words = self.read_popped_element(&out, &ea, bytes);
        writeln!(self.out, "  br label %{cont}").unwrap();
        let cold_start = self.out.len();
        writeln!(self.out, "{slow}:").unwrap();
        let spill = self.popped_element_spill(&out, &fast_words);
        let called = self.fresh();
        writeln!(
            self.out,
            "  {called} = call i64 @gos_rt_vec_pop_into(ptr {vec_ptr}, ptr {spill})"
        )
        .unwrap();
        let slow_words = self.load_words(&spill, fast_words.len(), "");
        writeln!(self.out, "  br label %{cont}").unwrap();
        self.mark_cold(cold_start);
        writeln!(self.out, "{cont}:").unwrap();
        let disc = self.fresh();
        writeln!(
            self.out,
            "  {disc} = phi i64 [ 0, %{popped} ], [ {called}, %{slow} ]"
        )
        .unwrap();
        self.store_popped_element(&out, (&fast_words, &popped), (&slow_words, &slow));
        if !is_unit(self.tcx, self.body.local_ty(destination.local)) {
            let dest_ty = render_ty(self.tcx, self.body.local_ty(destination.local));
            let dslot = local_slot(destination.local);
            self.store_i64_as(&disc, &dest_ty, &dslot);
        }
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Exchanges two elements of a settled multiple-of-eight width in place,
    /// word by word, where the scalar swap would have called the runtime.
    pub(crate) fn lower_vec_swap_words_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
        bytes: i64,
        panics: bool,
    ) -> Result<(), BuildError> {
        let shim = if panics {
            "gos_rt_vec_swap_safe"
        } else {
            "gos_rt_vec_swap_i64"
        };
        declare_rt(&mut self.runtime_refs, shim);
        let vec_ptr = self.vec_operand_ptr(&args[0])?;
        let i_raw = self.lower_operand(&args[1])?;
        let i = self.widen_to_i64(&args[1], &i_raw);
        let j_raw = self.lower_operand(&args[2])?;
        let j = self.widen_to_i64(&args[2], &j_raw);
        let s = self.next_ssa;
        self.next_ssa += 1;
        let (check, swap, slow, cont) = (
            format!("vsw_check_{s}"),
            format!("vsw_do_{s}"),
            format!("vsw_slow_{s}"),
            format!("vsw_cont_{s}"),
        );
        let isnull = self.fresh();
        writeln!(self.out, "  {isnull} = icmp eq ptr {vec_ptr}, null").unwrap();
        writeln!(self.out, "  br i1 {isnull}, label %{slow}, label %{check}").unwrap();
        writeln!(self.out, "{check}:").unwrap();
        let (len, data) = self.vec_header_len_data(&vec_ptr);
        let i_bad = self.fresh();
        writeln!(self.out, "  {i_bad} = icmp uge i64 {i}, {len}").unwrap();
        let j_bad = self.fresh();
        writeln!(self.out, "  {j_bad} = icmp uge i64 {j}, {len}").unwrap();
        let bad = self.fresh();
        writeln!(self.out, "  {bad} = or i1 {i_bad}, {j_bad}").unwrap();
        writeln!(self.out, "  br i1 {bad}, label %{slow}, label %{swap}").unwrap();
        writeln!(self.out, "{swap}:").unwrap();
        let i_off = self.fresh();
        writeln!(self.out, "  {i_off} = mul i64 {i}, {bytes}").unwrap();
        let j_off = self.fresh();
        writeln!(self.out, "  {j_off} = mul i64 {j}, {bytes}").unwrap();
        let i_addr = self.elem_addr(&data, &i_off);
        let j_addr = self.elem_addr(&data, &j_off);
        let words = bytes / 8;
        let mut held = Vec::with_capacity(words as usize * 2);
        for w in 0..words {
            let (ia, ja) = (self.fresh(), self.fresh());
            writeln!(
                self.out,
                "  {ia} = getelementptr i8, ptr {i_addr}, i64 {}",
                w * 8
            )
            .unwrap();
            writeln!(
                self.out,
                "  {ja} = getelementptr i8, ptr {j_addr}, i64 {}",
                w * 8
            )
            .unwrap();
            let (x, y) = (self.fresh(), self.fresh());
            writeln!(self.out, "  {x} = load i64, ptr {ia}{TBAA_DATA}").unwrap();
            writeln!(self.out, "  {y} = load i64, ptr {ja}{TBAA_DATA}").unwrap();
            held.push((ia, ja, x, y));
        }
        for (ia, ja, x, y) in held {
            writeln!(self.out, "  store i64 {y}, ptr {ia}{TBAA_DATA}").unwrap();
            writeln!(self.out, "  store i64 {x}, ptr {ja}{TBAA_DATA}").unwrap();
        }
        writeln!(self.out, "  br label %{cont}").unwrap();
        let cold_start = self.out.len();
        writeln!(self.out, "{slow}:").unwrap();
        // The shim reports an index outside the vector.
        self.emit_panic_site_line();
        writeln!(
            self.out,
            "  call void @{shim}(ptr {vec_ptr}, i64 {i}, i64 {j})"
        )
        .unwrap();
        writeln!(self.out, "  br label %{cont}").unwrap();
        self.mark_cold(cold_start);
        writeln!(self.out, "{cont}:").unwrap();
        if !is_unit(self.tcx, self.body.local_ty(destination.local)) {
            let dest_ty = render_ty(self.tcx, self.body.local_ty(destination.local));
            let dslot = local_slot(destination.local);
            let zero = match dest_ty.as_str() {
                "ptr" => "null",
                "double" | "float" => "0.0",
                _ => "0",
            };
            writeln!(self.out, "  store {dest_ty} {zero}, ptr {dslot}").unwrap();
        }
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Records a structural mutation, which a lazy borrowed iterator reads to
    /// notice that the sequence it walks has changed under it. The count lives
    /// in the vector's side record, which only a vector something watches
    /// has; a vector without one has no iterator to tell. Answers the label
    /// of the block the bump ends in.
    pub(crate) fn emit_vec_mutation_bump(&mut self, vec_ptr: &str) -> String {
        let flag_addr = self.fresh();
        writeln!(
            self.out,
            "  {flag_addr} = getelementptr i8, ptr {vec_ptr}, i64 {}",
            gossamer_abi::VEC_FLAGS_OFFSET
        )
        .unwrap();
        // A copy on another thread may set the shared flag while this header
        // is read, so the read is atomic; it needs no ordering, since the side
        // bit is this vector's owner's to change.
        let flags = self.fresh();
        writeln!(
            self.out,
            "  {flags} = load atomic i8, ptr {flag_addr} unordered, align 1"
        )
        .unwrap();
        let side = self.fresh();
        writeln!(
            self.out,
            "  {side} = and i8 {flags}, {}",
            gossamer_abi::VEC_SIDE_FLAG
        )
        .unwrap();
        let watched = self.fresh();
        writeln!(self.out, "  {watched} = icmp ne i8 {side}, 0").unwrap();
        let bump = self.fresh_label("vec_mutation_bump");
        let done = self.fresh_label("vec_mutation_done");
        writeln!(self.out, "  br i1 {watched}, label %{bump}, label %{done}").unwrap();
        let cold_start = self.out.len();
        writeln!(self.out, "{bump}:").unwrap();
        super::declare_rt(&mut self.runtime_refs, "gos_rt_vec_note_mutation");
        if crate::emit::target_has_preserve_most() {
            // A plain call clobbers every caller-saved register, so a loop
            // that grows a vector would spill around the check on its hot
            // path; the slow path saves only what its own call needs.
            self.runtime_refs
                .insert(VEC_NOTE_MUTATION_SLOW_PATH.to_string());
            writeln!(
                self.out,
                "  call preserve_mostcc void @gos_vec_note_mutation_slow_path(ptr {vec_ptr}) cold nounwind"
            )
            .unwrap();
        } else {
            writeln!(
                self.out,
                "  call void @gos_rt_vec_note_mutation(ptr {vec_ptr})"
            )
            .unwrap();
        }
        writeln!(self.out, "  br label %{done}").unwrap();
        self.mark_cold(cold_start);
        writeln!(self.out, "{done}:").unwrap();
        done
    }

    /// Copies an inline aggregate of `bytes` bytes from the slot at `src` to
    /// `dst`. A few words move as word loads and stores, which the optimiser
    /// forwards from the stores that just built the value, so the element is
    /// written straight to `dst` and never re-read at a width its fields were
    /// not stored at. A larger value keeps the bulk copy.
    fn emit_small_aggregate_copy(&mut self, dst: &str, src: &str, bytes: i64) {
        const MAX_WORD_COPY_BYTES: i64 = 64;
        if bytes % 8 != 0 || bytes > MAX_WORD_COPY_BYTES {
            writeln!(
                self.out,
                "  call void @llvm.memcpy.p0.p0.i64(ptr {dst}, ptr {src}, i64 {bytes}, i1 false)"
            )
            .unwrap();
            return;
        }
        for word in 0..bytes / 8 {
            let (from, to) = if word == 0 {
                (src.to_string(), dst.to_string())
            } else {
                let from = self.fresh();
                writeln!(
                    self.out,
                    "  {from} = getelementptr i8, ptr {src}, i64 {}",
                    word * 8
                )
                .unwrap();
                let to = self.fresh();
                writeln!(
                    self.out,
                    "  {to} = getelementptr i8, ptr {dst}, i64 {}",
                    word * 8
                )
                .unwrap();
                (from, to)
            };
            let value = self.fresh();
            writeln!(self.out, "  {value} = load i64, ptr {from}").unwrap();
            writeln!(self.out, "  store i64 {value}, ptr {to}").unwrap();
        }
    }

    /// The address a push's shim reads the element at `value` from. An
    /// element of a few whole words is copied to storage of this body's own
    /// first, on the shim's path alone: the value's storage is then read in
    /// this body only, and its fields stay in registers where the push has
    /// room.
    fn pushed_element_for_shim(&mut self, value: &str, bytes: i64) -> String {
        if bytes % 8 != 0 || bytes > 64 {
            return value.to_string();
        }
        let spill = self.entry_alloca(&format!("[{} x i64], align 8", bytes / 8));
        self.emit_small_aggregate_copy(&spill, value, bytes);
        spill
    }

    /// Emits the spare-capacity path of an aggregate-element push: the
    /// element's bytes move into the slot past the end and the length grows
    /// by one. Growth, and a null receiver, stay with the runtime shim.
    fn emit_vec_push_aggregate_inline(&mut self, vec_ptr: &str, val_addr: &str, bytes: i64) {
        declare_rt(&mut self.runtime_refs, "gos_rt_vec_push");
        let s = self.next_ssa;
        self.next_ssa += 1;
        let (check, fast, slow, cont) = (
            format!("vpa_check_{s}"),
            format!("vpa_fast_{s}"),
            format!("vpa_slow_{s}"),
            format!("vpa_cont_{s}"),
        );
        let isnull = self.fresh();
        writeln!(self.out, "  {isnull} = icmp eq ptr {vec_ptr}, null").unwrap();
        writeln!(self.out, "  br i1 {isnull}, label %{slow}, label %{check}").unwrap();
        writeln!(self.out, "{check}:").unwrap();
        let (len, data) = self.vec_header_len_data(vec_ptr);
        let cap_addr = self.fresh();
        writeln!(
            self.out,
            "  {cap_addr} = getelementptr i8, ptr {vec_ptr}, i64 8"
        )
        .unwrap();
        let cap = self.fresh();
        writeln!(self.out, "  {cap} = load i64, ptr {cap_addr}{TBAA_HEADER}").unwrap();
        let full = self.fresh();
        writeln!(self.out, "  {full} = icmp sge i64 {len}, {cap}").unwrap();
        writeln!(self.out, "  br i1 {full}, label %{slow}, label %{fast}").unwrap();
        writeln!(self.out, "{fast}:").unwrap();
        let off = self.fresh();
        writeln!(self.out, "  {off} = mul i64 {len}, {bytes}").unwrap();
        let ea = self.elem_addr(&data, &off);
        self.emit_small_aggregate_copy(&ea, val_addr, bytes);
        let len1 = self.fresh();
        writeln!(self.out, "  {len1} = add i64 {len}, 1").unwrap();
        writeln!(self.out, "  store i64 {len1}, ptr {vec_ptr}{TBAA_HEADER}").unwrap();
        writeln!(self.out, "  br label %{cont}").unwrap();
        let cold_start = self.out.len();
        writeln!(self.out, "{slow}:").unwrap();
        let pushed = self.pushed_element_for_shim(val_addr, bytes);
        // Growing can report a capacity past the address space.
        self.emit_panic_site_line();
        writeln!(
            self.out,
            "  call void @gos_rt_vec_push(ptr {vec_ptr}, ptr {pushed})"
        )
        .unwrap();
        writeln!(self.out, "  br label %{cont}").unwrap();
        self.mark_cold(cold_start);
        writeln!(self.out, "{cont}:").unwrap();
    }

    /// Inline `v.push(x)` for arbitrary element widths.
    /// `gos_rt_vec_push(*mut GosVec, *const u8)` reads the
    /// element through the second pointer; the i64 / ptr value
    /// needs to land on the stack first so we can hand the
    /// helper an `&value` instead of `value`. Mirrors the
    /// Cranelift backend's `lower_intrinsic_call` stack-slot
    /// dance for the same symbol.
    pub(crate) fn lower_vec_push_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
        take: bool,
    ) -> Result<(), BuildError> {
        let vec_v = self.lower_operand(&args[0])?;
        let vec_ty = self.operand_llvm_ty(&args[0]);
        let vec_ptr = if vec_ty == "ptr" {
            vec_v
        } else {
            let tmp = self.fresh();
            writeln!(self.out, "  {tmp} = inttoptr {vec_ty} {vec_v} to ptr").unwrap();
            tmp
        };
        // Aggregate-element push (`xs.push((a, b))` where the
        // element type is a tuple/struct/array): the runtime
        // `gos_rt_vec_push(vec, ptr)` memcpys `vec.elem_bytes`
        // bytes from `ptr`. The scalar path below spills a
        // pointer-sized value into an `alloca i64` and would
        // copy `elem_bytes` from a too-small slot, clobbering
        // the vec's storage. Pass the operand's slot address
        // directly so the memcpy reads the full aggregate.
        // Only *inline* aggregates (structs / tuples / arrays with a
        // known multi-slot field layout) are pushed by address - the
        // runtime memcpys their `elem_bytes` of flat field data. A
        // handle-Adt (recursive enum, opaque sentinel; `slot_count ==
        // None`) holds an 8-byte heap pointer in its slot, like a
        // scalar, so it must go through the value path
        // (`gos_rt_vec_push_i64`) below. Taking its slot address and
        // memcpy'ing instead stored a stale pointer for a
        // function-returned enum (`xs.push(make_enum())`), decoding
        // the vec element as a garbage handle.
        if let Operand::Copy(p) = &args[1]
            && is_aggregate(self.tcx, self.place_leaf_ty(p))
            && slot_count(self.tcx, self.place_leaf_ty(p)).is_some()
        {
            let val_addr = if p.projection.is_empty() {
                local_slot(p.local)
            } else {
                self.lower_place_address(p)
            };
            let elem_ty = self.place_leaf_ty(p);
            // An element owning no reference-counted child is moved by its
            // bytes alone, so a push with capacity in hand is one copy and a
            // length increment. An element whose slots carry heap children
            // needs the retains the runtime performs, and keeps the call.
            let inline_bytes = self
                .tcx
                .scalar_leaves_only(elem_ty)
                .then(|| crate::lower::settled_elem_bytes(self.tcx, elem_ty))
                .flatten();
            if let Some(bytes) = inline_bytes {
                self.emit_vec_push_aggregate_inline(&vec_ptr, &val_addr, bytes);
            } else {
                let push = if take {
                    "gos_rt_vec_push_take"
                } else {
                    "gos_rt_vec_push"
                };
                declare_rt(&mut self.runtime_refs, push);
                writeln!(
                    self.out,
                    "  call void @{push}(ptr {vec_ptr}, ptr {val_addr})"
                )
                .unwrap();
            }
            if !is_unit(self.tcx, self.body.local_ty(destination.local)) {
                let dest_ty = render_ty(self.tcx, self.body.local_ty(destination.local));
                let dslot = local_slot(destination.local);
                let zero = match dest_ty.as_str() {
                    "ptr" => "null".to_string(),
                    "double" | "float" => "0.0".to_string(),
                    _ => "0".to_string(),
                };
                writeln!(self.out, "  store {dest_ty} {zero}, ptr {dslot}").unwrap();
            }
            emit_terminator_branch(&mut self.out, target);
            return Ok(());
        }
        let val_v = self.lower_operand(&args[1])?;
        let val_ty = self.operand_llvm_ty(&args[1]);
        // A 16-byte by-value `Result`/`Option` element pushes through the
        // dedicated `i128` helper (the vec's `elem_bytes` is 16) - coercing it
        // to i64 like the scalar path below would truncate the payload.
        if val_ty == "i128" {
            declare_rt(&mut self.runtime_refs, "gos_rt_vec_push_i128");
            let fat = self.fat_i128_call_arg(&val_v);
            writeln!(
                self.out,
                "  call void @gos_rt_vec_push_i128(ptr {vec_ptr}, {fat})"
            )
            .unwrap();
            if !is_unit(self.tcx, self.body.local_ty(destination.local)) {
                let dest_ty = render_ty(self.tcx, self.body.local_ty(destination.local));
                let dslot = local_slot(destination.local);
                let zero = match dest_ty.as_str() {
                    "ptr" => "null",
                    "double" | "float" => "0.0",
                    _ => "0",
                };
                writeln!(self.out, "  store {dest_ty} {zero}, ptr {dslot}").unwrap();
            }
            emit_terminator_branch(&mut self.out, target);
            return Ok(());
        }
        // Coerce the element to i64 and call gos_rt_vec_push_i64 directly.
        // This avoids emitting `alloca i64` inside the caller's basic block
        // (which would be a loop body for xs.push patterns), preventing stack
        // growth proportional to the loop iteration count.
        let val_i64 = match val_ty.as_str() {
            "i64" => val_v,
            // A unit element carries no value; its slot holds zero.
            "void" => "0".to_string(),
            "i1" => {
                let tmp = self.fresh();
                writeln!(self.out, "  {tmp} = zext i1 {val_v} to i64").unwrap();
                tmp
            }
            "i32" | "i16" | "i8" => {
                let tmp = self.fresh();
                writeln!(self.out, "  {tmp} = sext {val_ty} {val_v} to i64").unwrap();
                tmp
            }
            "double" => {
                let tmp = self.fresh();
                writeln!(self.out, "  {tmp} = bitcast double {val_v} to i64").unwrap();
                tmp
            }
            "float" => {
                let mid = self.fresh();
                writeln!(self.out, "  {mid} = fpext float {val_v} to double").unwrap();
                let tmp = self.fresh();
                writeln!(self.out, "  {tmp} = bitcast double {mid} to i64").unwrap();
                tmp
            }
            "ptr" => {
                let tmp = self.fresh();
                writeln!(self.out, "  {tmp} = ptrtoint ptr {val_v} to i64").unwrap();
                tmp
            }
            _ => val_v,
        };
        // A `Set`, deque, or heap element is copied into its slot by the
        // runtime push, which owns that copy; a store of the handle alone
        // would leave the slot naming the caller's value.
        if self.vec_operand_has_handle_container_elem(&args[0]) {
            declare_rt(&mut self.runtime_refs, "gos_rt_vec_push_i64");
            writeln!(
                self.out,
                "  call void @gos_rt_vec_push_i64(ptr {vec_ptr}, i64 {val_i64})"
            )
            .unwrap();
            if !is_unit(self.tcx, self.body.local_ty(destination.local)) {
                let dest_ty = render_ty(self.tcx, self.body.local_ty(destination.local));
                let dslot = local_slot(destination.local);
                let zero = match dest_ty.as_str() {
                    "ptr" => "null",
                    "double" | "float" => "0.0",
                    _ => "0",
                };
                writeln!(self.out, "  store {dest_ty} {zero}, ptr {dslot}").unwrap();
            }
            emit_terminator_branch(&mut self.out, target);
            return Ok(());
        }
        // Static element stride, derived from the operand type exactly as the
        // get/set paths do. A `Vec<i64/f64/ptr/Vec>` is word-stride, a
        // `Vec<bool>` is byte-stride; an erased element type stays unknown and
        // falls back to reading `elem_bytes` from the header at run time.
        let word_elem = self.vec_operand_has_word_elem(&args[0]);
        let byte_elem = !word_elem && self.vec_operand_has_byte_elem(&args[0]);
        // Inline no-grow fast path: when the vec is non-null, has spare
        // capacity, and the element stride is known, a push is one store
        // plus a len increment. Two stride cases get fast paths: 8-byte
        // (word, covering i64/f64/ptr/char/String/Vec) and 1-byte (bool
        // and byte buffers from fs::read / crypto::rand_bytes). The
        // runtime call remains the slow path for growth, null vecs, and
        // any other stride. RC retains happen at the push site via the
        // drop pass, so every path is semantically identical.
        declare_rt(&mut self.runtime_refs, "gos_rt_vec_push_i64");
        let s_id = self.next_ssa;
        self.next_ssa += 1;
        let (chk, chk2, chk3, word_fast, byte_fast, slow, cont) = (
            format!("vp_chk_{s_id}"),
            format!("vp_chk2_{s_id}"),
            format!("vp_chk3_{s_id}"),
            format!("vp_word_{s_id}"),
            format!("vp_byte_{s_id}"),
            format!("vp_slow_{s_id}"),
            format!("vp_cont_{s_id}"),
        );
        let isnull = self.fresh();
        writeln!(self.out, "  {isnull} = icmp eq ptr {vec_ptr}, null").unwrap();
        writeln!(self.out, "  br i1 {isnull}, label %{slow}, label %{chk}").unwrap();
        writeln!(self.out, "{chk}:").unwrap();
        let len = self.fresh();
        writeln!(self.out, "  {len} = load i64, ptr {vec_ptr}{TBAA_HEADER}").unwrap();
        let cap_addr = self.fresh();
        writeln!(
            self.out,
            "  {cap_addr} = getelementptr i8, ptr {vec_ptr}, i64 8"
        )
        .unwrap();
        let cap = self.fresh();
        writeln!(self.out, "  {cap} = load i64, ptr {cap_addr}{TBAA_HEADER}").unwrap();
        let full = self.fresh();
        writeln!(self.out, "  {full} = icmp sge i64 {len}, {cap}").unwrap();
        // Full: must grow - delegate to the runtime. Otherwise reach the store
        // for this element stride. A statically-known stride branches straight
        // there, skipping the per-push `elem_bytes` header load and the two
        // runtime stride compares; an unknown stride keeps the dynamic dispatch.
        let packed = (!word_elem && !byte_elem)
            .then(|| self.vec_operand_narrow_elem(&args[0]))
            .flatten();
        let packed_fast = format!("vp_packed_{s_id}");
        if word_elem {
            writeln!(
                self.out,
                "  br i1 {full}, label %{slow}, label %{word_fast}"
            )
            .unwrap();
        } else if byte_elem {
            writeln!(
                self.out,
                "  br i1 {full}, label %{slow}, label %{byte_fast}"
            )
            .unwrap();
        } else if let Some(packed) = packed {
            // A vector built packed takes the element at its own width; one
            // a runtime shim built with whole words takes the runtime push.
            let width = match packed {
                PackedElem::Int { width, .. } => width,
                PackedElem::F32 => 4,
            };
            let eb_addr = self.fresh();
            writeln!(
                self.out,
                "  {eb_addr} = getelementptr i8, ptr {vec_ptr}, i64 16"
            )
            .unwrap();
            let eb32 = self.fresh();
            writeln!(self.out, "  {eb32} = load i32, ptr {eb_addr}{TBAA_HEADER}").unwrap();
            writeln!(self.out, "  br i1 {full}, label %{slow}, label %{chk2}").unwrap();
            writeln!(self.out, "{chk2}:").unwrap();
            let is_packed = self.fresh();
            writeln!(self.out, "  {is_packed} = icmp eq i32 {eb32}, {width}").unwrap();
            writeln!(
                self.out,
                "  br i1 {is_packed}, label %{packed_fast}, label %{slow}"
            )
            .unwrap();
            writeln!(self.out, "{packed_fast}:").unwrap();
            let dptr_addr = self.fresh();
            writeln!(
                self.out,
                "  {dptr_addr} = getelementptr i8, ptr {vec_ptr}, i64 24"
            )
            .unwrap();
            let dptr = self.fresh();
            writeln!(
                self.out,
                "  {dptr} = load ptr, ptr {dptr_addr}{TBAA_HEADER}"
            )
            .unwrap();
            let off = self.fresh();
            writeln!(self.out, "  {off} = mul i64 {len}, {width}").unwrap();
            let ea = self.fresh();
            writeln!(self.out, "  {ea} = getelementptr i8, ptr {dptr}, i64 {off}").unwrap();
            let small = self.fresh();
            if matches!(packed, PackedElem::F32) {
                let double = self.fresh();
                writeln!(self.out, "  {double} = bitcast i64 {val_i64} to double").unwrap();
                writeln!(self.out, "  {small} = fptrunc double {double} to float").unwrap();
                writeln!(self.out, "  store float {small}, ptr {ea}{TBAA_DATA}").unwrap();
            } else {
                let bits = width * 8;
                writeln!(self.out, "  {small} = trunc i64 {val_i64} to i{bits}").unwrap();
                writeln!(self.out, "  store i{bits} {small}, ptr {ea}{TBAA_DATA}").unwrap();
            }
            let len1 = self.fresh();
            writeln!(self.out, "  {len1} = add i64 {len}, 1").unwrap();
            writeln!(self.out, "  store i64 {len1}, ptr {vec_ptr}{TBAA_HEADER}").unwrap();
            writeln!(self.out, "  br label %{cont}").unwrap();
        } else {
            let eb_addr = self.fresh();
            writeln!(
                self.out,
                "  {eb_addr} = getelementptr i8, ptr {vec_ptr}, i64 16"
            )
            .unwrap();
            let eb32 = self.fresh();
            writeln!(self.out, "  {eb32} = load i32, ptr {eb_addr}{TBAA_HEADER}").unwrap();
            writeln!(self.out, "  br i1 {full}, label %{slow}, label %{chk2}").unwrap();
            writeln!(self.out, "{chk2}:").unwrap();
            let is8 = self.fresh();
            writeln!(self.out, "  {is8} = icmp eq i32 {eb32}, 8").unwrap();
            writeln!(self.out, "  br i1 {is8}, label %{word_fast}, label %{chk3}").unwrap();
            writeln!(self.out, "{chk3}:").unwrap();
            let is1 = self.fresh();
            writeln!(self.out, "  {is1} = icmp eq i32 {eb32}, 1").unwrap();
            writeln!(self.out, "  br i1 {is1}, label %{byte_fast}, label %{slow}").unwrap();
        }
        // Word-stride (8-byte) fast path: store i64 directly. Emitted for a
        // statically word-strided vec and for the dynamic dispatch.
        if word_elem || (!byte_elem && packed.is_none()) {
            writeln!(self.out, "{word_fast}:").unwrap();
            let dptr_addr = self.fresh();
            writeln!(
                self.out,
                "  {dptr_addr} = getelementptr i8, ptr {vec_ptr}, i64 24"
            )
            .unwrap();
            let dptr = self.fresh();
            writeln!(
                self.out,
                "  {dptr} = load ptr, ptr {dptr_addr}{TBAA_HEADER}"
            )
            .unwrap();
            let off = self.fresh();
            writeln!(self.out, "  {off} = mul i64 {len}, 8").unwrap();
            let ea = self.fresh();
            writeln!(self.out, "  {ea} = getelementptr i8, ptr {dptr}, i64 {off}").unwrap();
            writeln!(self.out, "  store i64 {val_i64}, ptr {ea}{TBAA_DATA}").unwrap();
            let len1 = self.fresh();
            writeln!(self.out, "  {len1} = add i64 {len}, 1").unwrap();
            writeln!(self.out, "  store i64 {len1}, ptr {vec_ptr}{TBAA_HEADER}").unwrap();
            writeln!(self.out, "  br label %{cont}").unwrap();
        }
        // Byte-stride (1-byte) fast path for bool and byte-buffer elements.
        // Element address is data_ptr + len (stride == 1, no multiply). Emitted
        // for a statically byte-strided vec and for the dynamic dispatch.
        if byte_elem || (!word_elem && packed.is_none()) {
            writeln!(self.out, "{byte_fast}:").unwrap();
            let dptr_addr2 = self.fresh();
            writeln!(
                self.out,
                "  {dptr_addr2} = getelementptr i8, ptr {vec_ptr}, i64 24"
            )
            .unwrap();
            let dptr2 = self.fresh();
            writeln!(
                self.out,
                "  {dptr2} = load ptr, ptr {dptr_addr2}{TBAA_HEADER}"
            )
            .unwrap();
            let ea2 = self.fresh();
            writeln!(
                self.out,
                "  {ea2} = getelementptr i8, ptr {dptr2}, i64 {len}"
            )
            .unwrap();
            let val8 = self.fresh();
            writeln!(self.out, "  {val8} = trunc i64 {val_i64} to i8").unwrap();
            writeln!(self.out, "  store i8 {val8}, ptr {ea2}{TBAA_DATA}").unwrap();
            let len1b = self.fresh();
            writeln!(self.out, "  {len1b} = add i64 {len}, 1").unwrap();
            writeln!(self.out, "  store i64 {len1b}, ptr {vec_ptr}{TBAA_HEADER}").unwrap();
            writeln!(self.out, "  br label %{cont}").unwrap();
        }
        writeln!(self.out, "{slow}:").unwrap();
        writeln!(
            self.out,
            "  call void @gos_rt_vec_push_i64(ptr {vec_ptr}, i64 {val_i64})"
        )
        .unwrap();
        writeln!(self.out, "  br label %{cont}").unwrap();
        writeln!(self.out, "{cont}:").unwrap();
        if !is_unit(self.tcx, self.body.local_ty(destination.local)) {
            let dest_ty = render_ty(self.tcx, self.body.local_ty(destination.local));
            let dslot = local_slot(destination.local);
            let zero = match dest_ty.as_str() {
                "ptr" => "null".to_string(),
                "double" | "float" => "0.0".to_string(),
                _ => "0".to_string(),
            };
            writeln!(self.out, "  store {dest_ty} {zero}, ptr {dslot}").unwrap();
        }
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Inline fast path for `gos_rt_vec_pop_opt(v) -> Option<T>` when `T` is
    /// represented as one word or one byte. Null / empty returns `None`
    /// (`disc = 1`); otherwise the vector length is decremented and the last
    /// element is packed into the high word of the by-value `i128` Option.
    pub(crate) fn lower_vec_pop_opt_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        let Some(shape) = self.vec_operand_scalar_shape(&args[0]) else {
            return Err(BuildError::InternalLoweringBug(
                "inline Vec::pop requires a scalar element",
            ));
        };
        let vec_ptr = self.vec_operand_ptr(&args[0])?;
        let s = self.next_ssa;
        self.next_ssa += 1;
        let (check, some, loaded_b, none, cont) = (
            format!("vpop_check_{s}"),
            format!("vpop_some_{s}"),
            format!("vpop_loaded_{s}"),
            format!("vpop_none_{s}"),
            format!("vpop_cont_{s}"),
        );

        let isnull = self.fresh();
        writeln!(self.out, "  {isnull} = icmp eq ptr {vec_ptr}, null").unwrap();
        writeln!(self.out, "  br i1 {isnull}, label %{none}, label %{check}").unwrap();

        writeln!(self.out, "{check}:").unwrap();
        let len = self.fresh();
        writeln!(self.out, "  {len} = load i64, ptr {vec_ptr}{TBAA_HEADER}").unwrap();
        let empty = self.fresh();
        writeln!(self.out, "  {empty} = icmp sle i64 {len}, 0").unwrap();
        writeln!(self.out, "  br i1 {empty}, label %{none}, label %{some}").unwrap();

        writeln!(self.out, "{some}:").unwrap();
        let len1 = self.fresh();
        writeln!(self.out, "  {len1} = add i64 {len}, -1").unwrap();
        // The element is read while it is still inside the length.
        let payload = match shape {
            ScalarShape::Word => {
                let off = self.fresh();
                writeln!(self.out, "  {off} = mul i64 {len1}, 8").unwrap();
                let ea = self.vec_elem_addr(&vec_ptr, &off);
                let loaded = self.fresh();
                writeln!(self.out, "  {loaded} = load i64, ptr {ea}{TBAA_DATA}").unwrap();
                loaded
            }
            ScalarShape::Byte => {
                let ea = self.vec_elem_addr(&vec_ptr, &len1);
                let b8 = self.fresh();
                writeln!(self.out, "  {b8} = load i8, ptr {ea}{TBAA_DATA}").unwrap();
                let b64 = self.fresh();
                writeln!(self.out, "  {b64} = zext i8 {b8} to i64").unwrap();
                b64
            }
            ScalarShape::Narrow(_) => {
                let narrow = self.vec_operand_narrow_elem(&args[0]).ok_or(
                    BuildError::InternalLoweringBug(
                        "inline Vec::pop of a narrow element names its packing",
                    ),
                )?;
                self.emit_packed_width_check(&vec_ptr, narrow.width());
                let data = self.vec_data_ptr(&vec_ptr);
                self.emit_narrow_elem_load(&data, &len1, narrow)
            }
        };
        writeln!(self.out, "  br label %{loaded_b}").unwrap();
        writeln!(self.out, "{loaded_b}:").unwrap();
        writeln!(self.out, "  store i64 {len1}, ptr {vec_ptr}{TBAA_HEADER}").unwrap();
        // A shrink is what a borrowed iterator cannot tell from its length.
        let popped_b = self.emit_vec_mutation_bump(&vec_ptr);
        let payload128 = self.fresh();
        writeln!(self.out, "  {payload128} = zext i64 {payload} to i128").unwrap();
        let packed_some = self.fresh();
        writeln!(self.out, "  {packed_some} = shl i128 {payload128}, 64").unwrap();
        writeln!(self.out, "  br label %{cont}").unwrap();

        writeln!(self.out, "{none}:").unwrap();
        writeln!(self.out, "  br label %{cont}").unwrap();

        writeln!(self.out, "{cont}:").unwrap();
        let packed = self.fresh();
        writeln!(
            self.out,
            "  {packed} = phi i128 [ {packed_some}, %{popped_b} ], [ 1, %{none} ]"
        )
        .unwrap();
        let slot = local_slot(destination.local);
        writeln!(self.out, "  store i128 {packed}, ptr {slot}, align 8").unwrap();
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Inline fast path for `gos_rt_str_append_bytes(acc, ptr, len)`.
    /// Mirrors the runtime shim's in-place branch: when `acc` is a
    /// sole-owner growable builder (`STR_BUILDER_TAG`) with spare
    /// capacity, append `len` bytes via memcpy + length bump with no
    /// FFI call. Every other shape (null, non-builder, region builder,
    /// shared, capacity-exhausted) branches to the runtime shim, which
    /// owns those paths. Header layout matches `c_abi::string`:
    /// `rc@acc-13`, `cap@acc-9`, `len@acc-5`, `tag@acc-1`.
    /// Inline `s.push_char(c)` for the one case a text builder spends its
    /// time in: an ASCII character appended to an exclusively held builder
    /// with room for it.
    ///
    /// The character index a `String` carries is what makes an append more
    /// than a byte store, and its first word is the sentinel saying every
    /// byte is one character. Appending an ASCII byte to a string already
    /// carrying that sentinel leaves it saying the same thing, so the index
    /// needs no work and the append is the store the program wrote. Every
    /// other shape - a wider character, a shared or full builder, a string
    /// whose index holds real offsets - keeps the shim.
    pub(crate) fn lower_str_push_char_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        use gossamer_abi::string_layout as sl;
        declare_rt(&mut self.runtime_refs, "gos_rt_str_push_char");
        let acc = self.vec_operand_ptr(&args[0])?;
        let ch_raw = self.lower_operand(&args[1])?;
        let ch_ty = self.operand_llvm_ty(&args[1]);
        let ch = self.coerce_llvm_value(&ch_raw, &ch_ty, "i32");
        let id = self.next_ssa;
        self.next_ssa += 1;
        let (typed, room, ascii, fast, slow, done) = (
            format!("pc_typed_{id}"),
            format!("pc_room_{id}"),
            format!("pc_ascii_{id}"),
            format!("pc_fast_{id}"),
            format!("pc_slow_{id}"),
            format!("pc_done_{id}"),
        );
        // An ASCII character is the only one that occupies one byte and keeps
        // the index sentinel true, and it is tested first because it is the
        // cheapest of the guards and decides most of the misses.
        let is_ascii = self.fresh();
        writeln!(self.out, "  {is_ascii} = icmp ult i32 {ch}, 128").unwrap();
        let guard = format!("pc_guard_{id}");
        writeln!(
            self.out,
            "  br i1 {is_ascii}, label %{guard}, label %{slow}"
        )
        .unwrap();
        writeln!(self.out, "{guard}:").unwrap();
        self.emit_typed_string_guard(&acc, &typed, &slow);
        writeln!(self.out, "{typed}:").unwrap();
        // A builder is the only tag whose bytes may be written in place; a
        // literal's live in read-only data and a region string's are swept
        // wholesale.
        let tag_ptr = self.fresh();
        writeln!(
            self.out,
            "  {tag_ptr} = getelementptr i8, ptr {acc}, i64 {}",
            sl::TAG_OFFSET
        )
        .unwrap();
        let tag = self.fresh();
        writeln!(self.out, "  {tag} = load i8, ptr {tag_ptr}{TBAA_HEADER}").unwrap();
        let tag_z = self.fresh();
        writeln!(self.out, "  {tag_z} = zext i8 {tag} to i32").unwrap();
        let is_builder = self.fresh();
        writeln!(
            self.out,
            "  {is_builder} = icmp eq i32 {tag_z}, {}",
            sl::TAG_BUILDER
        )
        .unwrap();
        writeln!(
            self.out,
            "  br i1 {is_builder}, label %{room}, label %{slow}"
        )
        .unwrap();
        writeln!(self.out, "{room}:").unwrap();
        let rc_ptr = self.fresh();
        writeln!(
            self.out,
            "  {rc_ptr} = getelementptr i8, ptr {acc}, i64 -13"
        )
        .unwrap();
        let rc = self.fresh();
        writeln!(self.out, "  {rc} = load i32, ptr {rc_ptr}{TBAA_HEADER}").unwrap();
        let cap_ptr = self.fresh();
        writeln!(
            self.out,
            "  {cap_ptr} = getelementptr i8, ptr {acc}, i64 {}",
            sl::CAP_OFFSET
        )
        .unwrap();
        let cap = self.fresh();
        writeln!(self.out, "  {cap} = load i32, ptr {cap_ptr}{TBAA_HEADER}").unwrap();
        let len_ptr = self.fresh();
        writeln!(
            self.out,
            "  {len_ptr} = getelementptr i8, ptr {acc}, i64 {}",
            sl::LEN_OFFSET
        )
        .unwrap();
        let len = self.fresh();
        writeln!(self.out, "  {len} = load i32, ptr {len_ptr}{TBAA_HEADER}").unwrap();
        let newlen = self.fresh();
        writeln!(self.out, "  {newlen} = add i32 {len}, 1").unwrap();
        let fits = self.fresh();
        writeln!(self.out, "  {fits} = icmp ule i32 {newlen}, {cap}").unwrap();
        let sole = self.fresh();
        writeln!(self.out, "  {sole} = icmp eq i32 {rc}, 1").unwrap();
        let ok = self.fresh();
        writeln!(self.out, "  {ok} = and i1 {fits}, {sole}").unwrap();
        writeln!(self.out, "  br i1 {ok}, label %{ascii}, label %{slow}").unwrap();
        writeln!(self.out, "{ascii}:").unwrap();
        let cap64 = self.fresh();
        writeln!(self.out, "  {cap64} = zext i32 {cap} to i64").unwrap();
        let footer_off = self.fresh();
        writeln!(self.out, "  {footer_off} = add i64 {cap64}, 1").unwrap();
        let footer = self.fresh();
        writeln!(
            self.out,
            "  {footer} = getelementptr i8, ptr {acc}, i64 {footer_off}"
        )
        .unwrap();
        let chars = self.fresh();
        writeln!(self.out, "  {chars} = load i32, ptr {footer}{TBAA_HEADER}").unwrap();
        let all_ascii = self.fresh();
        writeln!(
            self.out,
            "  {all_ascii} = icmp eq i32 {chars}, {}",
            sl::INDEX_ASCII
        )
        .unwrap();
        writeln!(
            self.out,
            "  br i1 {all_ascii}, label %{fast}, label %{slow}"
        )
        .unwrap();
        writeln!(self.out, "{fast}:").unwrap();
        let len64 = self.fresh();
        writeln!(self.out, "  {len64} = zext i32 {len} to i64").unwrap();
        let dst = self.fresh();
        writeln!(
            self.out,
            "  {dst} = getelementptr i8, ptr {acc}, i64 {len64}"
        )
        .unwrap();
        let byte = self.fresh();
        writeln!(self.out, "  {byte} = trunc i32 {ch} to i8").unwrap();
        writeln!(self.out, "  store i8 {byte}, ptr {dst}{TBAA_DATA}").unwrap();
        let nul = self.fresh();
        writeln!(self.out, "  {nul} = getelementptr i8, ptr {dst}, i64 1").unwrap();
        writeln!(self.out, "  store i8 0, ptr {nul}{TBAA_DATA}").unwrap();
        writeln!(self.out, "  store i32 {newlen}, ptr {len_ptr}{TBAA_HEADER}").unwrap();
        writeln!(self.out, "  br label %{done}").unwrap();
        let cold_start = self.out.len();
        writeln!(self.out, "{slow}:").unwrap();
        let called = self.fresh();
        writeln!(
            self.out,
            "  {called} = call ptr @gos_rt_str_push_char(ptr {acc}, i32 {ch})"
        )
        .unwrap();
        let blocks = AppendBlocks {
            fast: &fast,
            slow: &slow,
            done: &done,
            cold_start,
        };
        self.finish_builder_append(&args[0], destination, target, &acc, &called, &blocks);
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Inline an append of ASCII text to an exclusively held builder with
    /// room for it: `s.push_str("literal")` and `s += "literal"`, whose length
    /// and ASCII-ness are known here (`literal_len`), and `s.push_str(t)` /
    /// `s += t` for a typed string `t`, whose length and all-ASCII index are
    /// read from its header.
    ///
    /// Appending ASCII bytes to a string whose character index holds the
    /// all-ASCII sentinel leaves the sentinel true, so the append is the copy
    /// and the new length and nothing else. Every other shape - a shared or
    /// full builder, text whose index holds real offsets, a string that is not
    /// a builder, a piece that is not a typed string - keeps the shim.
    pub(crate) fn lower_str_append_inline(
        &mut self,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
        literal_len: Option<usize>,
    ) -> Result<(), BuildError> {
        use gossamer_abi::string_layout as sl;
        let shim = if literal_len.is_some() {
            "gos_rt_str_append_bytes"
        } else {
            "gos_rt_str_concat_drop_a"
        };
        declare_rt(&mut self.runtime_refs, shim);
        let acc = self.vec_operand_ptr(&args[0])?;
        let piece = if literal_len.is_some() {
            self.lower_operand(&args[1])?
        } else {
            self.vec_operand_ptr(&args[1])?
        };
        let id = self.next_ssa;
        self.next_ssa += 1;
        let (typed, room, ascii, fast, slow, done) = (
            format!("ab_typed_{id}"),
            format!("ab_room_{id}"),
            format!("ab_ascii_{id}"),
            format!("ab_fast_{id}"),
            format!("ab_slow_{id}"),
            format!("ab_done_{id}"),
        );
        let piece_len = match literal_len {
            Some(n) => n.to_string(),
            None => {
                let piece_typed = format!("ab_piece_{id}");
                self.emit_typed_string_guard(&piece, &piece_typed, &slow);
                writeln!(self.out, "{piece_typed}:").unwrap();
                let plen_ptr = self.fresh();
                writeln!(
                    self.out,
                    "  {plen_ptr} = getelementptr i8, ptr {piece}, i64 {}",
                    sl::LEN_OFFSET
                )
                .unwrap();
                let plen = self.fresh();
                writeln!(self.out, "  {plen} = load i32, ptr {plen_ptr}{TBAA_HEADER}").unwrap();
                let pcap_ptr = self.fresh();
                writeln!(
                    self.out,
                    "  {pcap_ptr} = getelementptr i8, ptr {piece}, i64 {}",
                    sl::CAP_OFFSET
                )
                .unwrap();
                let pcap = self.fresh();
                writeln!(self.out, "  {pcap} = load i32, ptr {pcap_ptr}{TBAA_HEADER}").unwrap();
                let pcap64 = self.fresh();
                writeln!(self.out, "  {pcap64} = zext i32 {pcap} to i64").unwrap();
                let pfoot_off = self.fresh();
                writeln!(self.out, "  {pfoot_off} = add i64 {pcap64}, 1").unwrap();
                let pfoot = self.fresh();
                writeln!(
                    self.out,
                    "  {pfoot} = getelementptr i8, ptr {piece}, i64 {pfoot_off}"
                )
                .unwrap();
                let pchars = self.fresh();
                writeln!(self.out, "  {pchars} = load i32, ptr {pfoot}{TBAA_HEADER}").unwrap();
                let pascii = self.fresh();
                writeln!(
                    self.out,
                    "  {pascii} = icmp eq i32 {pchars}, {}",
                    sl::INDEX_ASCII
                )
                .unwrap();
                let acc_check = format!("ab_acc_{id}");
                writeln!(
                    self.out,
                    "  br i1 {pascii}, label %{acc_check}, label %{slow}"
                )
                .unwrap();
                writeln!(self.out, "{acc_check}:").unwrap();
                plen
            }
        };
        let piece_len64 = match literal_len {
            Some(n) => n.to_string(),
            None => {
                let wide = self.fresh();
                writeln!(self.out, "  {wide} = zext i32 {piece_len} to i64").unwrap();
                wide
            }
        };
        self.emit_typed_string_guard(&acc, &typed, &slow);
        writeln!(self.out, "{typed}:").unwrap();
        let tag_ptr = self.fresh();
        writeln!(
            self.out,
            "  {tag_ptr} = getelementptr i8, ptr {acc}, i64 {}",
            sl::TAG_OFFSET
        )
        .unwrap();
        let tag = self.fresh();
        writeln!(self.out, "  {tag} = load i8, ptr {tag_ptr}{TBAA_HEADER}").unwrap();
        let tag_z = self.fresh();
        writeln!(self.out, "  {tag_z} = zext i8 {tag} to i32").unwrap();
        let is_builder = self.fresh();
        writeln!(
            self.out,
            "  {is_builder} = icmp eq i32 {tag_z}, {}",
            sl::TAG_BUILDER
        )
        .unwrap();
        writeln!(
            self.out,
            "  br i1 {is_builder}, label %{room}, label %{slow}"
        )
        .unwrap();
        writeln!(self.out, "{room}:").unwrap();
        let rc_ptr = self.fresh();
        writeln!(
            self.out,
            "  {rc_ptr} = getelementptr i8, ptr {acc}, i64 -13"
        )
        .unwrap();
        let rc = self.fresh();
        writeln!(self.out, "  {rc} = load i32, ptr {rc_ptr}{TBAA_HEADER}").unwrap();
        let cap_ptr = self.fresh();
        writeln!(
            self.out,
            "  {cap_ptr} = getelementptr i8, ptr {acc}, i64 {}",
            sl::CAP_OFFSET
        )
        .unwrap();
        let cap = self.fresh();
        writeln!(self.out, "  {cap} = load i32, ptr {cap_ptr}{TBAA_HEADER}").unwrap();
        let len_ptr = self.fresh();
        writeln!(
            self.out,
            "  {len_ptr} = getelementptr i8, ptr {acc}, i64 {}",
            sl::LEN_OFFSET
        )
        .unwrap();
        let len = self.fresh();
        writeln!(self.out, "  {len} = load i32, ptr {len_ptr}{TBAA_HEADER}").unwrap();
        let newlen = self.fresh();
        writeln!(self.out, "  {newlen} = add i32 {len}, {piece_len}").unwrap();
        let fits = self.fresh();
        writeln!(self.out, "  {fits} = icmp ule i32 {newlen}, {cap}").unwrap();
        let sole = self.fresh();
        writeln!(self.out, "  {sole} = icmp eq i32 {rc}, 1").unwrap();
        let ok = self.fresh();
        writeln!(self.out, "  {ok} = and i1 {fits}, {sole}").unwrap();
        writeln!(self.out, "  br i1 {ok}, label %{ascii}, label %{slow}").unwrap();
        writeln!(self.out, "{ascii}:").unwrap();
        let cap64 = self.fresh();
        writeln!(self.out, "  {cap64} = zext i32 {cap} to i64").unwrap();
        let footer_off = self.fresh();
        writeln!(self.out, "  {footer_off} = add i64 {cap64}, 1").unwrap();
        let footer = self.fresh();
        writeln!(
            self.out,
            "  {footer} = getelementptr i8, ptr {acc}, i64 {footer_off}"
        )
        .unwrap();
        let chars = self.fresh();
        writeln!(self.out, "  {chars} = load i32, ptr {footer}{TBAA_HEADER}").unwrap();
        let all_ascii = self.fresh();
        writeln!(
            self.out,
            "  {all_ascii} = icmp eq i32 {chars}, {}",
            sl::INDEX_ASCII
        )
        .unwrap();
        writeln!(
            self.out,
            "  br i1 {all_ascii}, label %{fast}, label %{slow}"
        )
        .unwrap();
        writeln!(self.out, "{fast}:").unwrap();
        let len64 = self.fresh();
        writeln!(self.out, "  {len64} = zext i32 {len} to i64").unwrap();
        let dst = self.fresh();
        writeln!(
            self.out,
            "  {dst} = getelementptr i8, ptr {acc}, i64 {len64}"
        )
        .unwrap();
        // A literal's length is a constant LLVM expands itself; a string
        // piece's is not, and the pieces a builder appends are mostly short.
        let fast_end = if literal_len.is_some() {
            writeln!(
                self.out,
                "  call void @llvm.memcpy.p0.p0.i64(ptr {dst}, ptr {piece}, i64 {piece_len64}, i1 false)"
            )
            .unwrap();
            fast.clone()
        } else {
            self.emit_short_copy(&dst, &piece, &piece_len64, id)
        };
        let nul = self.fresh();
        writeln!(
            self.out,
            "  {nul} = getelementptr i8, ptr {dst}, i64 {piece_len64}"
        )
        .unwrap();
        writeln!(self.out, "  store i8 0, ptr {nul}{TBAA_DATA}").unwrap();
        writeln!(self.out, "  store i32 {newlen}, ptr {len_ptr}{TBAA_HEADER}").unwrap();
        writeln!(self.out, "  br label %{done}").unwrap();
        let cold_start = self.out.len();
        writeln!(self.out, "{slow}:").unwrap();
        let called = self.fresh();
        match literal_len {
            Some(n) => writeln!(
                self.out,
                "  {called} = call ptr @gos_rt_str_append_bytes(ptr {acc}, ptr {piece}, i64 {n})"
            )
            .unwrap(),
            None => writeln!(
                self.out,
                "  {called} = call ptr @gos_rt_str_concat_drop_a(ptr {acc}, ptr {piece})"
            )
            .unwrap(),
        }
        let blocks = AppendBlocks {
            fast: &fast_end,
            slow: &slow,
            done: &done,
            cold_start,
        };
        self.finish_builder_append(&args[0], destination, target, &acc, &called, &blocks);
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Ends the slow block of an inline append and opens its `done` block.
    /// The result is `acc` on the fast path, which appends in place, and
    /// `called` on the slow path.
    ///
    /// `s.push_str(..)` lowers to `t = append(s, ..)` then `s = t`. The fast
    /// path does not change the handle, so only the slow path stores to `s`,
    /// and the `s = t` copy is skipped.
    fn finish_builder_append(
        &mut self,
        builder: &Operand,
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
        acc: &str,
        called: &str,
        blocks: &AppendBlocks<'_>,
    ) {
        let AppendBlocks {
            fast,
            slow,
            done,
            cold_start,
        } = *blocks;
        if let Some((copy, builder_slot)) = self.copy_back_to_builder(builder, destination, target)
        {
            writeln!(self.out, "  store ptr {called}, ptr {builder_slot}").unwrap();
            self.appended_in_place.insert(copy);
        }
        writeln!(self.out, "  br label %{done}").unwrap();
        self.mark_cold(cold_start);
        writeln!(self.out, "{done}:").unwrap();
        let res = self.fresh();
        writeln!(
            self.out,
            "  {res} = phi ptr [ {acc}, %{fast} ], [ {called}, %{slow} ]"
        )
        .unwrap();
        if !is_unit(self.tcx, self.body.local_ty(destination.local)) {
            let slot = local_slot(destination.local);
            writeln!(self.out, "  store ptr {res}, ptr {slot}").unwrap();
        }
    }

    /// The `builder = destination` copy right after this block's append, and
    /// the builder's slot. The copy must be the first statement of `target`,
    /// which only this block reaches and which is lowered later.
    fn copy_back_to_builder(
        &self,
        builder: &Operand,
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Option<((u32, usize), String)> {
        let Operand::Copy(read) = builder else {
            return None;
        };
        let here = self.current_block?;
        let target = target?.as_u32();
        if !read.projection.is_empty() || !destination.projection.is_empty() || target <= here {
            return None;
        }
        let (builder, result) = (read.local, destination.local);
        if builder == result || self.body.local_ty(builder) != self.body.local_ty(result) {
            return None;
        }
        let next = self.body.blocks.get(target as usize)?;
        let index = next
            .stmts
            .iter()
            .position(|stmt| !matches!(stmt.kind, StatementKind::Nop))?;
        let copies_back = matches!(&next.stmts[index].kind, StatementKind::Assign {
            place,
            rvalue: Rvalue::Use(Operand::Copy(source)),
        } if place.local == builder
            && place.projection.is_empty()
            && source.local == result
            && source.projection.is_empty());
        let only_from_here = self.body.blocks.iter().all(|block| {
            block.id.as_u32() == here
                || !super::unwind::block_successors(&block.terminator)
                    .iter()
                    .any(|next| next.as_u32() == target)
        });
        (copies_back && only_from_here).then(|| ((target, index), local_slot(builder)))
    }

    /// Copies `n` bytes from `src` to `dst`, answering the label of the block
    /// the copy ends in. Up to sixteen bytes move as two overlapping loads and
    /// stores of the widest word that fits, with both loads ahead of both
    /// stores; a longer run calls `memcpy`.
    fn emit_short_copy(&mut self, dst: &str, src: &str, n: &str, id: u32) -> String {
        let label = |name: &str| format!("sc_{name}_{id}");
        let done = label("done");
        let small = self.fresh();
        writeln!(self.out, "  {small} = icmp ule i64 {n}, 16").unwrap();
        writeln!(
            self.out,
            "  br i1 {small}, label %{}, label %{}",
            label("w8c"),
            label("big")
        )
        .unwrap();
        // Widths from the widest down, each covering [width, 2 * width).
        let widths: [(u32, &str); 4] = [(8, "i64"), (4, "i32"), (2, "i16"), (1, "i8")];
        for (k, (width, ty)) in widths.iter().enumerate() {
            let check = label(&format!("w{width}c"));
            let body = label(&format!("w{width}"));
            let next = widths
                .get(k + 1)
                .map_or_else(|| done.clone(), |(w, _)| label(&format!("w{w}c")));
            writeln!(self.out, "{check}:").unwrap();
            let fits = self.fresh();
            writeln!(self.out, "  {fits} = icmp uge i64 {n}, {width}").unwrap();
            writeln!(self.out, "  br i1 {fits}, label %{body}, label %{next}").unwrap();
            writeln!(self.out, "{body}:").unwrap();
            let tail = self.fresh();
            writeln!(self.out, "  {tail} = sub i64 {n}, {width}").unwrap();
            let src_tail = self.fresh();
            writeln!(
                self.out,
                "  {src_tail} = getelementptr i8, ptr {src}, i64 {tail}"
            )
            .unwrap();
            let head_word = self.fresh();
            writeln!(
                self.out,
                "  {head_word} = load {ty}, ptr {src}, align 1{TBAA_DATA}"
            )
            .unwrap();
            let tail_word = self.fresh();
            writeln!(
                self.out,
                "  {tail_word} = load {ty}, ptr {src_tail}, align 1{TBAA_DATA}"
            )
            .unwrap();
            writeln!(
                self.out,
                "  store {ty} {head_word}, ptr {dst}, align 1{TBAA_DATA}"
            )
            .unwrap();
            let dst_tail = self.fresh();
            writeln!(
                self.out,
                "  {dst_tail} = getelementptr i8, ptr {dst}, i64 {tail}"
            )
            .unwrap();
            writeln!(
                self.out,
                "  store {ty} {tail_word}, ptr {dst_tail}, align 1{TBAA_DATA}"
            )
            .unwrap();
            writeln!(self.out, "  br label %{done}").unwrap();
        }
        writeln!(self.out, "{}:", label("big")).unwrap();
        writeln!(
            self.out,
            "  call void @llvm.memcpy.p0.p0.i64(ptr {dst}, ptr {src}, i64 {n}, i1 false)"
        )
        .unwrap();
        writeln!(self.out, "  br label %{done}").unwrap();
        writeln!(self.out, "{done}:").unwrap();
        done
    }
}

/// The copy-on-write check's slow path, one per module: a `preserve_mostcc`
/// function around the runtime's separation of a shared buffer, which catches
/// every panic and so never unwinds.
const VEC_UNSHARE_SLOW_PATH: &str = "define internal preserve_mostcc void @gos_vec_unshare_slow_path(ptr %v) cold noinline nounwind {\n  call void @gos_rt_vec_unshare(ptr %v)\n  ret void\n}";

/// The cold slow path of a mutation count, kept out of line under the
/// `preserve_most` convention so the loop around it spills nothing; the
/// runtime call it makes only advances a count, and never unwinds.
const VEC_NOTE_MUTATION_SLOW_PATH: &str = "define internal preserve_mostcc void @gos_vec_note_mutation_slow_path(ptr %v) cold noinline nounwind {\n  call void @gos_rt_vec_note_mutation(ptr %v)\n  ret void\n}";

/// The blocks of one inline append: where its fast path ends, its slow block,
/// the block both meet in, and where the slow block's text starts.
#[derive(Clone, Copy)]
struct AppendBlocks<'a> {
    fast: &'a str,
    slow: &'a str,
    done: &'a str,
    cold_start: usize,
}
