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
use gossamer_mir::{
    BasicBlock, BinOp, Body, ConstValue, IteratorAdapterKind, IteratorSourceKind, Local, Operand,
    Place, Projection, Rvalue, Statement, StatementKind, Terminator, UnOp,
};
use gossamer_types::{FloatTy, IntTy, Ty, TyCtxt, TyKind};

impl<'a> Lowerer<'a> {
    fn store_typed_iter_value(&mut self, place: &Place, llvm_ty: &str, value: &str) {
        self.store_value_to_place(place, llvm_ty, value);
    }

    fn emit_typed_iter_call(
        &mut self,
        name: &str,
        ret_ty: &str,
        args: &[(&str, String)],
    ) -> String {
        declare_rt(&mut self.runtime_refs, name);
        let rendered = args
            .iter()
            .map(|(ty, value)| format!("{ty} {value}"))
            .collect::<Vec<_>>()
            .join(", ");
        let tmp = self.fresh();
        writeln!(self.out, "  {tmp} = call {ret_ty} @\"{name}\"({rendered})").unwrap();
        tmp
    }

    fn lower_typed_iterator_stmt(&mut self, stmt: &Statement) -> Result<bool, BuildError> {
        match &stmt.kind {
            StatementKind::IterSource {
                dst,
                source_kind,
                source,
                ..
            } => {
                let value = match source_kind {
                    IteratorSourceKind::Range => {
                        let end = self.lower_operand(source)?;
                        self.emit_typed_iter_call(
                            "gos_rt_lazy_iter_range_i64",
                            "ptr",
                            &[("i64", "0".to_string()), ("i64", end)],
                        )
                    }
                    IteratorSourceKind::Slice | IteratorSourceKind::VecInto => {
                        let source = self.lower_operand(source)?;
                        self.emit_typed_iter_call(
                            "gos_rt_lazy_iter_from_vec_i64",
                            "ptr",
                            &[("ptr", source)],
                        )
                    }
                };
                self.store_typed_iter_value(dst, "ptr", &value);
                Ok(true)
            }
            StatementKind::IterAdapter {
                dst,
                adapter_kind,
                upstream,
                closure_or_arg,
                ..
            } => {
                let upstream = self.lower_place_read(upstream);
                let (name, args): (&str, Vec<(&str, String)>) = match adapter_kind {
                    IteratorAdapterKind::Take | IteratorAdapterKind::Skip => {
                        let n = match closure_or_arg {
                            Some(arg) => self.lower_operand(arg)?,
                            None => "0".to_string(),
                        };
                        let name = if matches!(adapter_kind, IteratorAdapterKind::Take) {
                            "gos_rt_lazy_iter_take_i64"
                        } else {
                            "gos_rt_lazy_iter_skip_i64"
                        };
                        (name, vec![("i64", n), ("ptr", upstream)])
                    }
                    IteratorAdapterKind::Map | IteratorAdapterKind::Filter => {
                        let env = match closure_or_arg {
                            Some(arg) => self.lower_operand(arg)?,
                            None => "null".to_string(),
                        };
                        let name = if matches!(adapter_kind, IteratorAdapterKind::Map) {
                            "gos_rt_lazy_iter_map_i64"
                        } else {
                            "gos_rt_lazy_iter_filter_i64"
                        };
                        (name, vec![("ptr", env), ("ptr", upstream)])
                    }
                    IteratorAdapterKind::Enumerate => {
                        ("gos_rt_lazy_iter_enumerate_i64", vec![("ptr", upstream)])
                    }
                    IteratorAdapterKind::Chain | IteratorAdapterKind::Zip => {
                        let rhs = match closure_or_arg {
                            Some(arg) => self.lower_operand(arg)?,
                            None => "null".to_string(),
                        };
                        let name = if matches!(adapter_kind, IteratorAdapterKind::Chain) {
                            "gos_rt_lazy_iter_chain_i64"
                        } else {
                            "gos_rt_lazy_iter_zip_i64"
                        };
                        (name, vec![("ptr", upstream), ("ptr", rhs)])
                    }
                };
                let value = self.emit_typed_iter_call(name, "ptr", &args);
                self.store_typed_iter_value(dst, "ptr", &value);
                Ok(true)
            }
            StatementKind::IterNext {
                dst_option,
                iter_place,
                ..
            } => {
                let iter = self.lower_place_read(iter_place);
                let value = self.emit_typed_iter_call(
                    "gos_rt_lazy_iter_next_i64",
                    "i128",
                    &[("ptr", iter)],
                );
                self.store_typed_iter_value(dst_option, "i128", &value);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    pub(crate) fn lower_block(
        &mut self,
        block: &gossamer_mir::BasicBlock,
    ) -> Result<(), BuildError> {
        writeln!(self.out, "bb{}:", block.id.as_u32()).unwrap();
        self.enter_frame_line(block.id.as_u32() as usize);
        self.emit_landing_pad(block.id.as_u32());
        if self.preempt_headers.contains(&block.id.as_u32()) {
            self.emit_preempt_poll();
        }
        let cleanup = gossamer_mir::plan_cleanup_with_summary(self.body, &self.capture_summary);
        for entry in cleanup.at_block_entry(block.id) {
            self.emit_cleanup_call(entry);
        }
        for (index, stmt) in block.stmts.iter().enumerate() {
            if self.appended_in_place.remove(&(block.id.as_u32(), index)) {
                continue;
            }
            self.emit_debug_location(stmt.span.start);
            self.emit_stack_frame_line(stmt.span.start);
            self.with_frame_line(|lowerer| lowerer.lower_stmt(stmt))?;
        }
        for entry in cleanup.at_block_exit(block.id) {
            self.emit_cleanup_call(entry);
        }
        self.current_block = Some(block.id.as_u32());
        if let Some(span) = block.terminator_span {
            self.emit_debug_location(span.start);
            self.emit_stack_frame_line(span.start);
        }
        if let Some(branch) = integer_ne_branch(self, block) {
            self.with_frame_line(|lowerer| lowerer.lower_eq_branch(&branch))?;
        } else {
            self.with_frame_line(|lowerer| lowerer.lower_terminator(&block.terminator))?;
        }
        self.current_block = None;
        let id = block.id.as_u32() as usize;
        if let (Some(lowered), Some(out)) = (
            self.frame_line_lowered.get_mut(id),
            self.frame_line_out.get_mut(id),
        ) {
            *lowered = true;
            *out = self.last_frame_line;
        }
        Ok(())
    }

    /// Sets the frame position a block starts from: the one every block that
    /// jumps to it ended on, when they all are lowered and agree, and none
    /// otherwise, so the block's first call writes its own. The entry block
    /// starts from the frame's entry position.
    fn enter_frame_line(&mut self, id: usize) {
        if id == 0 {
            return;
        }
        let preds = self.frame_line_preds.get(id).cloned().unwrap_or_default();
        let lowered = |pred: &usize| self.frame_line_lowered.get(*pred).copied().unwrap_or(false);
        let ends: Vec<Option<(u32, u32)>> = preds
            .iter()
            .map(|pred| self.frame_line_out.get(*pred).copied().flatten())
            .collect();
        self.last_frame_line = match ends.first() {
            Some(first) if preds.iter().all(lowered) && ends.iter().all(|end| end == first) => {
                *first
            }
            _ => None,
        };
    }

    /// Branches on `lhs == rhs` with the two successors exchanged, the form
    /// [`integer_ne_branch`] recognises in place of a branch on `lhs != rhs`.
    fn lower_eq_branch(&mut self, branch: &NeBranch<'_>) -> Result<(), BuildError> {
        let equal = self.lower_binary(BinOp::Eq, branch.lhs, branch.rhs, branch.flag)?;
        let flag_ty = render_ty(self.tcx, self.body.local_ty(branch.flag));
        writeln!(
            self.out,
            "  switch {flag_ty} {equal}, label %bb{equal_target} [\n    {flag_ty} 0, label %bb{unequal_target}\n  ]",
            equal_target = branch.when_equal.as_u32(),
            unequal_target = branch.when_unequal.as_u32(),
        )
        .unwrap();
        Ok(())
    }

    pub(crate) fn lower_stmt(&mut self, stmt: &Statement) -> Result<(), BuildError> {
        if self.lower_typed_iterator_stmt(stmt)? {
            return Ok(());
        }
        match &stmt.kind {
            StatementKind::Assign { place, rvalue } => {
                self.lower_assign(place, rvalue)?;
            }
            StatementKind::StorageLive(local) => {
                // Hint to LLVM's register allocator that the
                // alloca's storage becomes live. Treat unit /
                // zero-sized locals as no-ops since they have no
                // alloca, and the answer, whose storage is the caller's.
                if !is_unit(self.tcx, self.body.local_ty(*local))
                    && !self.answers_in_caller_storage(*local)
                {
                    let slot = local_slot(*local);
                    let bytes = self.local_storage_bytes(*local);
                    writeln!(
                        self.out,
                        "  call void @llvm.lifetime.start.p0(i64 {bytes}, ptr {slot})"
                    )
                    .unwrap();
                }
            }
            StatementKind::StorageDead(local) => {
                if !is_unit(self.tcx, self.body.local_ty(*local))
                    && !self.answers_in_caller_storage(*local)
                {
                    let slot = local_slot(*local);
                    let bytes = self.local_storage_bytes(*local);
                    writeln!(
                        self.out,
                        "  call void @llvm.lifetime.end.p0(i64 {bytes}, ptr {slot})"
                    )
                    .unwrap();
                }
            }
            StatementKind::StaticStore { target, value } => {
                // Store the value into the backing `static mut` global.
                let llvm_ty = render_ty(self.tcx, target.ty);
                self.register_static_global(target, &llvm_ty);
                self.register_static_drop(target);
                if is_aggregate(self.tcx, target.ty)
                    && let Some(bytes) = aggregate_storage_bytes(self.tcx, target.ty)
                {
                    let src = self.lower_operand(value)?;
                    let base = format!("@{}", super::rvalue::quoted_static(target));
                    self.static_aggregate_children(target.ty, &base, false, true);
                    writeln!(self.out,
                        "  call void @llvm.memcpy.p0.p0.i64(ptr {base}, ptr {src}, i64 {bytes}, i1 false)").unwrap();
                    self.static_aggregate_children(target.ty, &base, true, true);
                    return Ok(());
                }
                let val = self.lower_operand(value)?;
                // A constructor's answer is typed by its own destination
                // local, which need not be the cell's shape: a handle read as
                // a word still has to be stored as the pointer the cell holds.
                let operand_ty = self.operand_llvm_ty(value);
                let val = self.coerce_llvm_value(&val, &operand_ty, &llvm_ty);
                self.release_static_previous(target);
                writeln!(
                    self.out,
                    "  store {llvm_ty} {val}, ptr @{sym}",
                    sym = super::rvalue::quoted_static(target),
                )
                .unwrap();
            }
            StatementKind::IterSource { .. }
            | StatementKind::IterAdapter { .. }
            | StatementKind::IterNext { .. } => {
                unreachable!("typed iterator statements handled above")
            }
            StatementKind::Nop => {}
            StatementKind::SetDiscriminant { place, variant } => {
                // Stores the variant index at offset 0 of the
                // enum's backing place. Matches the Cranelift
                // convention: tag at slot 0, payload at +8.
                self.store_value_to_place(place, "i64", &variant.to_string());
            }
        }
        Ok(())
    }

    pub(crate) fn lower_assign(
        &mut self,
        place: &Place,
        rvalue: &Rvalue,
    ) -> Result<(), BuildError> {
        if let Rvalue::CallIntrinsic { name, args } = rvalue
            && let Some(op) = name.strip_prefix("gos_simd_")
        {
            return self.lower_whole_vector_op(op, args, place);
        }
        // A struct local holding its source's address takes the source's.
        if place.projection.is_empty()
            && self.node_aliases.contains(&place.local)
            && let Rvalue::Use(Operand::Copy(source)) = rvalue
        {
            let address = if source.projection.is_empty() {
                local_slot(source.local)
            } else {
                self.lower_place_address(source)
            };
            writeln!(
                self.out,
                "  store ptr {address}, ptr {slot}",
                slot = local_slot(place.local)
            )
            .unwrap();
            return Ok(());
        }
        // The entry probe's value is read only by the switch the pads hang
        // off, which lowers to its default.
        if let Rvalue::CallIntrinsic {
            name: "gos_unwind_probe",
            ..
        } = rvalue
        {
            return Ok(());
        }
        if place.projection.is_empty()
            && let Some(view) = self.payload_views.get(&place.local).cloned()
            && let Rvalue::CallIntrinsic {
                name: "gos_rt_result_payload",
                args,
            } = rvalue
        {
            // The binding keeps the payload block's address; its callees read
            // the words there.
            let r_ty = self.operand_llvm_ty(&args[0]);
            let r_raw = self.lower_operand(&args[0])?;
            let r = if r_ty == "i128" {
                r_raw
            } else {
                self.coerce_llvm_value(&r_raw, &r_ty, "i128")
            };
            let hi = self.fresh();
            writeln!(self.out, "  {hi} = lshr i128 {r}, 64").unwrap();
            let word = self.fresh();
            writeln!(self.out, "  {word} = trunc i128 {hi} to i64").unwrap();
            let addr = self.fresh();
            writeln!(self.out, "  {addr} = inttoptr i64 {word} to ptr").unwrap();
            writeln!(self.out, "  store ptr {addr}, ptr {view}").unwrap();
            return Ok(());
        }
        if let Rvalue::CallIntrinsic {
            name: "gos_rt_option_slot_take",
            args,
        } = rvalue
        {
            return self.lower_option_slot_take(args, place);
        }
        let dest_ty_mir = self.body.local_ty(place.local);
        if is_unit(self.tcx, dest_ty_mir) {
            // Even when the destination's MIR type is unit, the
            // rvalue may be a side-effecting intrinsic (gos_store
            // sinks, etc.). Funnel those into the raw-intrinsic
            // path so the IR records the side effect.
            if let Rvalue::CallIntrinsic { name, args } = rvalue
                && matches!(
                    *name,
                    "gos_load"
                        | "gos_store"
                        | "gos_store_i128"
                        | "gos_alloc"
                        | "gos_rc_alloc"
                        | "gos_rc_alloc_tagged"
                        | "gos_rc_alloc_reuse"
                        | "gos_fn_addr"
                        | "gos_enum_disc"
                        | "gos_enum_set_disc"
                        | "gos_enum_tag"
                        | "gos_enum_disc_tag"
                        | "gos_enum_untag"
                        | "gos_enum_load"
                        | "gos_enum_slot_ptr"
                        | "gos_enum_word_addr"
                        | "gos_enum_init_aggr"
                        | "gos_enum_init_aggr_take"
                )
            {
                return self.lower_raw_intrinsic(name, args, place, None);
            }
            // Guarded copy-blob walks from the aggregate drop pass:
            // arg0 is passed by SLOT ADDRESS (the walk reads the
            // aggregate's flat words in place) and arg1 names the
            // module-global meta blob - the generic runtime-call path
            // would lower both wrongly (value load; string constant).
            if let Rvalue::CallIntrinsic { name, args } = rvalue
                && takes_slot_address(name)
            {
                return self.lower_guarded_walk_intrinsic(name, args);
            }
            // Drop-style intrinsic calls (`gos_rt_map_free`,
            // `gos_rt_vec_free`, etc.) emitted by the MIR cleanup
            // pass come through with a unit-typed destination
            // because their result is `()`. Without this branch
            // the call would be dropped on the floor and the
            // container would leak until process exit. Route any
            // `gos_rt_*` intrinsic at the runtime-call path so
            // the IR records the side effect.
            if let Rvalue::CallIntrinsic { name, args } = rvalue
                && name.starts_with("gos_rt_")
            {
                // A C value written at a constant offset or class answers
                // `()`, and stores inline like its typed counterparts.
                if matches!(
                    *name,
                    "gos_rt_ffi_put" | "gos_rt_ffi_put_f32" | "gos_rt_ffi_put_f64"
                ) && self.try_inline_ffi_field(name, args)?.is_some()
                {
                    return Ok(());
                }
                if matches!(
                    *name,
                    "gos_rt_result_payload_release" | "gos_rt_result_ok_payload_release"
                ) && self.lower_result_release_guarded(name, args, place.local)?
                {
                    return Ok(());
                }
                if matches!(*name, "gos_rt_ffi_store_int" | "gos_rt_ffi_store_float")
                    && self.try_inline_ffi_scalar(name, args)?.is_some()
                {
                    return Ok(());
                }
                if *name == "gos_rt_ffi_zero" && self.try_inline_ffi_zero(args)? {
                    return Ok(());
                }
                if *name == "gos_rt_vec_unshare" {
                    let v = self.lower_operand(&args[0])?;
                    self.emit_vec_unshare_inline(&v);
                    return Ok(());
                }
                if *name == "gos_rt_vec_settle_narrow" {
                    self.lower_call_intrinsic(name, args, place.local)?;
                    return Ok(());
                }
                self.lower_runtime_call_intrinsic(name, args, place.local)?;
                return Ok(());
            }
            // A C function answering `void` is called for its effect.
            if let Rvalue::CallIntrinsic { name, args } = rvalue
                && gossamer_mir::ForeignCall::parse(name).is_some()
            {
                self.lower_foreign_call(name, args, place.local)?;
                return Ok(());
            }
            return Ok(());
        }
        // Aggregate constructions (`Aggregate`, `Repeat`) are
        // routed straight at the destination slot - they
        // populate the stack aggregate in-place rather than
        // producing a scalar value to store.
        match rvalue {
            // A constant table's storage already holds its words.
            Rvalue::Aggregate { .. }
                if place.projection.is_empty() && self.const_tables.contains_key(&place.local) =>
            {
                return Ok(());
            }
            Rvalue::Aggregate { operands, .. } => {
                return self.emit_aggregate_store(place, operands);
            }
            Rvalue::Repeat { value, count } => {
                return self.emit_repeat_store(place, value, *count);
            }
            // Rvalue-position raw heap intrinsics (the
            // `coerce_to_fn_trait_if_needed` MIR pass uses
            // these for the FnTrait env blob, and lifted
            // closures use them for env materialisation).
            // Reuse the same inline handler the terminator path
            // hits via `lower_call`.
            Rvalue::CallIntrinsic { name, args }
                if matches!(
                    *name,
                    "gos_load"
                        | "gos_store"
                        | "gos_store_i128"
                        | "gos_alloc"
                        | "gos_rc_alloc"
                        | "gos_rc_alloc_tagged"
                        | "gos_rc_alloc_reuse"
                        | "gos_fn_addr"
                        | "gos_enum_disc"
                        | "gos_enum_set_disc"
                        | "gos_enum_tag"
                        | "gos_enum_disc_tag"
                        | "gos_enum_untag"
                        | "gos_enum_load"
                        | "gos_enum_slot_ptr"
                        | "gos_enum_word_addr"
                        | "gos_enum_init_aggr"
                        | "gos_enum_init_aggr_take"
                ) =>
            {
                return self.lower_raw_intrinsic(name, args, place, None);
            }
            _ => {}
        }
        // Whole-aggregate copy: when the destination is an
        // aggregate local and the rvalue is a plain `Use(Copy)`
        // of another aggregate value (a bare local OR a
        // projected aggregate field - `let p = pts[i]`), memcpy
        // the flat storage rather than trying to load/store it
        // as a single scalar.
        let leaf_ty = self.place_leaf_ty(place);
        if is_aggregate(self.tcx, leaf_ty) {
            if let Rvalue::StaticLoad(sref) = rvalue {
                let bytes =
                    aggregate_storage_bytes(self.tcx, leaf_ty).expect("static aggregate layout");
                self.register_static_global(sref, &render_ty(self.tcx, sref.ty));
                let dst = self.lower_place_address(place);
                writeln!(
                    self.out,
                    "  call void @llvm.memcpy.p0.p0.i64(ptr {dst}, ptr @{}, i64 {bytes}, i1 false)",
                    super::rvalue::quoted_static(sref)
                )
                .unwrap();
                self.static_aggregate_children(leaf_ty, &dst, true, false);
                return Ok(());
            }
            if let Rvalue::Use(Operand::Copy(src_place)) = rvalue {
                let src_narrow = self.packed_integer_field(src_place);
                if src_narrow.is_some() || self.packed_integer_field(place).is_some() {
                    // A fieldless enum a packed struct holds narrow moves as
                    // the word it widens to, never as a word-sized copy of
                    // the field's bytes and its neighbours'.
                    let src_addr = if src_place.projection.is_empty() {
                        local_slot(src_place.local)
                    } else {
                        self.lower_place_address(src_place)
                    };
                    let word = self.fresh();
                    match src_narrow {
                        Some((storage, signed)) => {
                            let stored = self.fresh();
                            writeln!(self.out, "  {stored} = load {storage}, ptr {src_addr}")
                                .unwrap();
                            let widen = if signed { "sext" } else { "zext" };
                            writeln!(self.out, "  {word} = {widen} {storage} {stored} to i64")
                                .unwrap();
                        }
                        None => {
                            writeln!(self.out, "  {word} = load i64, ptr {src_addr}").unwrap();
                        }
                    }
                    self.store_value_to_place(place, "i64", &word);
                    return Ok(());
                }
                let src_leaf_ty = self.place_leaf_ty(src_place);
                if is_aggregate(self.tcx, src_leaf_ty) {
                    let bytes = crate::ty::aggregate_copy_bytes(self.tcx, leaf_ty);
                    let src_addr = if src_place.projection.is_empty() {
                        local_slot(src_place.local)
                    } else {
                        self.lower_place_address(src_place)
                    };
                    let dst_addr = if place.projection.is_empty() {
                        local_slot(place.local)
                    } else {
                        self.lower_place_address(place)
                    };
                    writeln!(
                        self.out,
                        "  call void @llvm.memcpy.p0.p0.i64(ptr {dst_addr}, ptr {src_addr}, i64 {bytes}, i1 false)"
                    )
                    .unwrap();
                    return Ok(());
                }
            }
        }
        let leaf_llvm = render_ty(self.tcx, leaf_ty);
        let value = self.lower_rvalue(rvalue, place.local)?;
        // The rvalue's LLVM type may differ from the destination
        // slot's leaf type for several shapes:
        //
        //   * `Use(FnRef)` returns a `ptr` literal; when the
        //     destination is an `i64` slot (goroutine-spawn path
        //     stores fn addresses as i64), coerce ptr → i64.
        //   * `Use(Const(Int(n)))` returns the integer literal
        //     `n` as an `i64`; when the destination is a float
        //     slot (closure capturing a float, struct field of
        //     type `f64`, etc.), the bare `store double 16` IR
        //     is rejected by `opt`/`llc`. Coerce i64 → double.
        //   * `Use(Const(Float(...)))` returns a `0xH…` literal
        //     typed `double`; when the destination is integer-
        //     shaped (rare; format-precision args route this
        //     way), coerce double → i64.
        //
        // Strict LLVM verification surfaces these mismatches, so
        // coerce here.
        let mut rvalue_llvm = self.rvalue_llvm_ty(rvalue);
        // A constant carries no width, and `lower_binary` / the unary path
        // compute at 128 bits for a 128-bit destination, so a value bound for
        // an `i128` / `u128` slot is already that wide.
        if matches!(self.tcx.kind(leaf_ty), Some(TyKind::Int(it)) if it.is_wide())
            && match rvalue {
                Rvalue::Use(Operand::Const(gossamer_mir::ConstValue::Int(_)))
                | Rvalue::UnaryOp { .. } => true,
                Rvalue::BinaryOp { op, .. } => !matches!(
                    op,
                    gossamer_mir::BinOp::Eq
                        | gossamer_mir::BinOp::Ne
                        | gossamer_mir::BinOp::Lt
                        | gossamer_mir::BinOp::Le
                        | gossamer_mir::BinOp::Gt
                        | gossamer_mir::BinOp::Ge
                ),
                _ => false,
            }
        {
            rvalue_llvm = "i128".to_string();
        }
        // When the rvalue is void (e.g. `Use(Copy(_tmp))` where the
        // source local was assigned the result of a void-returning
        // runtime call), `lower_place_read` returns an empty string.
        // Coercing `bitcast void <empty> to ptr` is invalid IR.
        // Synthesise a null sentinel matching the destination's
        // leaf type so the slot has a well-defined bit pattern when
        // the return path or any later use reads it.
        let (rvalue_llvm, value) = if rvalue_llvm == "void" || value.is_empty() {
            let sentinel = match leaf_llvm.as_str() {
                "ptr" => "null".to_string(),
                "double" | "float" => "0.0".to_string(),
                _ => "0".to_string(),
            };
            (leaf_llvm.clone(), sentinel)
        } else {
            (rvalue_llvm, value)
        };
        let value = if rvalue_llvm != leaf_llvm && !rvalue_llvm.is_empty() && leaf_llvm != "void" {
            self.coerce_llvm_value(&value, &rvalue_llvm, &leaf_llvm)
        } else {
            value
        };
        let addr = if place.projection.is_empty() {
            local_slot(place.local)
        } else {
            self.lower_place_address(place)
        };
        // When a runtime call returns a heap pointer to an
        // aggregate (e.g. `gos_rt_result_payload` returning a
        // heap-allocated Bag / ExecOutput / tuple), the destination
        // is an inline `[N x i64]` alloca. A bare `store ptr` only
        // writes the blob address into slot 0; subsequent field
        // reads then load the blob pointer instead of the actual
        // field value. Memcpy the full struct instead. This applies
        // to every aggregate slot count, including N==1: a 1-slot
        // `Bag { items: Vec<String> }` value-semantically holds a
        // Vec ptr at offset 0, NOT the Bag's address itself.
        let dest_slots = slot_count(self.tcx, dest_ty_mir);
        // A single word stored into a *multi-slot* aggregate is a pointer to a
        // heap copy of that aggregate (a genuine multi-slot value is
        // materialised slot-by-slot, never as one word), so its contents are
        // copied in. Covers a boxed pointer carried as `i64`, such as
        // a struct payload passed as one word.
        let heap_aggregate_store = place.projection.is_empty()
            && is_aggregate(self.tcx, dest_ty_mir)
            && dest_slots.is_some_and(|n| n >= 1)
            && (leaf_llvm == "ptr" || (leaf_llvm == "i64" && dest_slots.is_some_and(|n| n >= 2)));
        if heap_aggregate_store {
            let bytes = crate::ty::aggregate_copy_bytes(self.tcx, dest_ty_mir);
            let src_ptr = if leaf_llvm == "ptr" {
                value.clone()
            } else {
                let p = self.fresh();
                writeln!(self.out, "  {p} = inttoptr i64 {value} to ptr").unwrap();
                p
            };
            writeln!(
                self.out,
                "  call void @llvm.memcpy.p0.p0.i64(ptr {addr}, ptr {src_ptr}, i64 {bytes}, i1 false)"
            )
            .unwrap();
        } else if self.packed_integer_field(place).is_some() {
            self.store_value_to_place(place, &leaf_llvm, &value);
        } else {
            let tbaa = self.place_payload_tbaa(place);
            writeln!(self.out, "  store {leaf_llvm} {value}, ptr {addr}{tbaa}").unwrap();
        }
        Ok(())
    }

    pub(crate) fn lower_terminator(&mut self, term: &Terminator) -> Result<(), BuildError> {
        match term {
            Terminator::Return => {
                // The frame this body pushed on entry leaves the panic
                // report's call stack on every return path.
                self.emit_stack_frame_pop();
                // Emit cleanup calls for owning heap-typed locals before
                // the actual `ret`. Mirrors the Cranelift Return path -
                // see `gossamer_mir::plan_cleanup` for the analysis.
                let cleanup =
                    gossamer_mir::plan_cleanup_with_summary(self.body, &self.capture_summary);
                for entry in cleanup.at_return() {
                    self.emit_cleanup_call(entry);
                }
                let ret_ty = self.body.local_ty(Local::RETURN);
                let ret_llvm = render_ty(self.tcx, ret_ty);
                if is_unit(self.tcx, ret_ty) {
                    self.emit_heap_spill_frees();
                    writeln!(self.out, "  ret void").unwrap();
                } else if is_aggregate(self.tcx, ret_ty) {
                    if self.body_uses_sret().is_some() {
                        // The answer was built in the caller's storage.
                        self.emit_heap_spill_frees();
                        writeln!(self.out, "  ret void").unwrap();
                    } else if let Some(slots) = slot_count(self.tcx, ret_ty) {
                        // Inline aggregate (struct / tuple / array): the
                        // callee's `%l0` is a stack alloca whose storage
                        // dies when the frame pops. Heap-allocate so the
                        // returned pointer outlives the call, copy the
                        // inline field data over, and return the heap
                        // pointer.
                        let bytes = u64::from(slots.max(1)) * 8;
                        declare_rt(&mut self.runtime_refs, "gos_rt_gc_alloc");
                        // `noalias`: a fresh allocation, so the memcpy below
                        // cannot be writing through any other live pointer.
                        let heap = self.fresh();
                        writeln!(
                            self.out,
                            "  {heap} = call noalias ptr @gos_rt_gc_alloc(i64 {bytes})"
                        )
                        .unwrap();
                        writeln!(
                            self.out,
                            "  call void @llvm.memcpy.p0.p0.i64(ptr {heap}, ptr {slot}, i64 {bytes}, i1 false)",
                            slot = local_slot(Local::RETURN)
                        )
                        .unwrap();
                        self.emit_heap_spill_frees();
                        writeln!(self.out, "  ret ptr {heap}").unwrap();
                    } else {
                        // Handle-Adt (recursive enum, opaque sentinel
                        // struct): the RETURN slot already holds an
                        // 8-byte heap handle. Return it directly. The
                        // inline-aggregate path above would gc_alloc a
                        // copy of the slot and return a pointer *to* the
                        // handle (double indirection), so the caller
                        // decoded a wild discriminant - e.g. an enum
                        // produced by `fn f() -> E` then pushed into a
                        // Vec read back as garbage.
                        let tmp = self.fresh();
                        writeln!(
                            self.out,
                            "  {tmp} = load ptr, ptr {slot}",
                            slot = local_slot(Local::RETURN)
                        )
                        .unwrap();
                        self.emit_heap_spill_frees();
                        writeln!(self.out, "  ret ptr {tmp}").unwrap();
                    }
                } else {
                    let tmp = self.fresh();
                    writeln!(
                        self.out,
                        "  {tmp} = load {ret_llvm}, ptr {slot}",
                        slot = local_slot(Local::RETURN)
                    )
                    .unwrap();
                    self.emit_heap_spill_frees();
                    writeln!(self.out, "  ret {ret_llvm} {tmp}").unwrap();
                }
                Ok(())
            }
            Terminator::Goto { target } => {
                let closes_unrolled = self
                    .current_block
                    .is_some_and(|block| self.unroll_latches.contains(&block));
                let mark = if closes_unrolled { UNROLL_FULL } else { "" };
                writeln!(self.out, "  br label %bb{}{mark}", target.as_u32()).unwrap();
                Ok(())
            }
            Terminator::SwitchInt {
                discriminant,
                arms,
                default,
            } => {
                if self.is_unwind_probe(discriminant) {
                    writeln!(self.out, "  br label %bb{}", default.as_u32()).unwrap();
                    return Ok(());
                }
                let v = self.lower_operand(discriminant)?;
                let mut ty = render_ty(self.tcx, self.operand_ty(discriminant));
                let mut v = v;
                // A pointer discriminant (a truthiness / null check on a heap
                // handle, e.g. `if json_get(e, "is_file")`) cannot drive an
                // LLVM `switch` - its condition must be an integer. Reinterpret
                // the pointer's bits as i64; the case labels are integer
                // literals (`0` for the null / false arm) that compare directly.
                if ty == "ptr" {
                    let int_v = self.fresh();
                    writeln!(self.out, "  {int_v} = ptrtoint ptr {v} to i64").unwrap();
                    v = int_v;
                    ty = "i64".to_string();
                }
                writeln!(
                    self.out,
                    "  switch {ty} {v}, label %bb{default} [",
                    default = default.as_u32()
                )
                .unwrap();
                for (cst, target) in arms {
                    writeln!(self.out, "    {ty} {cst}, label %bb{}", target.as_u32()).unwrap();
                }
                writeln!(self.out, "  ]").unwrap();
                Ok(())
            }
            Terminator::Unreachable => {
                writeln!(self.out, "  unreachable").unwrap();
                Ok(())
            }
            Terminator::Resume => {
                self.lower_resume();
                Ok(())
            }
            Terminator::Panic { message } => {
                self.lower_panic(message);
                Ok(())
            }
            Terminator::Drop { target, .. } => {
                // Gossamer runtime manages drops through the GC
                // hooks; the MIR `Drop` terminator is a
                // sequencing point that the LLVM backend can
                // treat as a plain `Goto` without calling any
                // destructor (no-op drop).
                writeln!(self.out, "  br label %bb{}", target.as_u32()).unwrap();
                Ok(())
            }
            Terminator::Assert {
                cond,
                expected,
                target,
                msg,
            } => self.lower_assert(cond, *expected, *target, msg),
            Terminator::Call {
                callee,
                args,
                destination,
                target,
            } => self.lower_call(callee, args, destination, target.as_ref()),
        }
    }
}

/// Whether the runtime helper `name` takes its first argument by the address
/// of the slot it names - a copy-blob walk reading the words in place, or a
/// field helper writing the slot back - rather than by value.
pub(crate) fn takes_slot_address(name: &str) -> bool {
    matches!(
        name,
        "gos_rt_aggr_release_children"
            | "gos_rt_aggr_retain_children"
            | "gos_rt_aggr_mark_shared_children"
            | "gos_rt_aggr_pin_children"
            | "gos_rt_aggr_zero_guarded"
            | "gos_rt_option_slot_retain"
            | "gos_rt_option_slot_retain_ok"
            | "gos_rt_option_slot_retain_err"
            | "gos_rt_option_slot_release"
            | "gos_rt_option_slot_release_ok"
            | "gos_rt_option_slot_release_err"
            | "gos_rt_option_slot_take"
            | "gos_rt_vec_set_elem_meta"
            | "gos_rt_lazy_iter_set_elem_meta"
            | "gos_rt_chan_set_result_meta"
            | "gos_rt_vec_set_slot_children"
            | "gos_rt_map_set_blob_values"
            | "gos_rt_map_set_vec_values"
            | "gos_rt_map_set_str_values"
            | "gos_rt_map_set_map_values"
            | "gos_rt_map_set_set_values"
            | "gos_rt_map_set_deque_values"
            | "gos_rt_map_set_json_values"
            | "gos_rt_map_set_heap_values"
            | "gos_rt_map_set_weak_values"
            | "gos_rt_map_set_float_keys"
            | "gos_rt_map_set_ordered"
            | "gos_rt_map_set_ordered_by"
            | "gos_rt_set_ordered_by"
            | "gos_rt_map_field_release"
            | "gos_rt_map_field_clone"
            | "gos_rt_json_field_clone"
            | "gos_rt_json_field_release"
            | "gos_rt_set_field_release"
            | "gos_rt_set_field_clone"
            | "gos_rt_deque_field_release"
            | "gos_rt_deque_field_clone"
            | "gos_rt_bheap_field_release"
            | "gos_rt_bheap_field_clone"
    )
}

/// A block ending in `flag = lhs != rhs` on integers and a branch on `flag`.
struct NeBranch<'b> {
    flag: Local,
    lhs: &'b Operand,
    rhs: &'b Operand,
    when_equal: gossamer_mir::BlockId,
    when_unequal: gossamer_mir::BlockId,
}

/// The branch `block` ends with when it tests an integer `!=` it has just
/// computed, so the backend can branch on `==` with its successors swapped.
///
/// LLVM's canonical form for a branch on an integer inequality is an
/// equality test with exchanged successors; `instcombine` rewrites a branch
/// on `(x & 1) != 0` into one on `trunc x to i1`, which idiom recognisers
/// (the reflected-CRC table among them) do not match, while the equality
/// form keeps its `and`/`icmp eq` shape. The flag's own assignment stays,
/// so any other reader of it sees the `!=` it was given.
fn integer_ne_branch<'b>(lowerer: &Lowerer<'_>, block: &'b BasicBlock) -> Option<NeBranch<'b>> {
    let Terminator::SwitchInt {
        discriminant,
        arms,
        default,
    } = &block.terminator
    else {
        return None;
    };
    let Operand::Copy(tested) = discriminant else {
        return None;
    };
    let [(0, when_false)] = arms.as_slice() else {
        return None;
    };
    if !tested.projection.is_empty() || lowerer.is_unwind_probe(discriminant) {
        return None;
    }
    let StatementKind::Assign {
        place,
        rvalue:
            Rvalue::BinaryOp {
                op: BinOp::Ne,
                lhs,
                rhs,
            },
    } = &block.stmts.last()?.kind
    else {
        return None;
    };
    if place.local != tested.local || !place.projection.is_empty() {
        return None;
    }
    let is_int = |o: &Operand| {
        matches!(
            numeric_kind(lowerer.tcx, lowerer.operand_ty(o)),
            NumericKind::Int(_)
        )
    };
    if !is_int(lhs) || !is_int(rhs) {
        return None;
    }
    Some(NeBranch {
        flag: tested.local,
        lhs,
        rhs,
        when_equal: *when_false,
        when_unequal: *default,
    })
}
