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
    BasicBlock, BinOp, Body, ConstValue, Local, Operand, Place, Projection, RawIntrinsic, Rvalue,
    Statement, StatementKind, Terminator, UnOp,
};
use gossamer_types::{FloatTy, IntTy, Ty, TyCtxt, TyKind};

impl<'a> Lowerer<'a> {
    pub(crate) fn lower_rvalue(
        &mut self,
        rvalue: &Rvalue,
        dest_local: Local,
    ) -> Result<String, BuildError> {
        match rvalue {
            Rvalue::Use(op) => self.lower_operand(op),
            Rvalue::UnaryOp { op, operand } => self.lower_unary(*op, operand, dest_local),
            Rvalue::BinaryOp { op, lhs, rhs } => self.lower_binary(*op, lhs, rhs, dest_local),
            Rvalue::Cast { operand, target } => self.lower_cast(operand, *target, dest_local),
            Rvalue::CallIntrinsic { name, args } => {
                self.lower_call_intrinsic(name, args, dest_local)
            }
            Rvalue::Ref { place, mutable } => {
                // `&place` returns the address of the projection walk.
                // A bare reference local already stores the referent pointer,
                // so forward that value instead of taking the address of the
                // stack slot that happens to hold the reference.
                // A runtime handle (a channel end, an atomic, a mutex, a
                // file) is referred to by the handle itself, which its
                // methods take, as a collection is.
                let leaf_ty = self.place_leaf_ty(place);
                // A `Set` local's MIR type is the opaque word its constructor
                // answers, so the reference's own type names the container.
                let referent = match self.tcx.kind(self.body.local_ty(dest_local)) {
                    Some(TyKind::Ref { inner, .. }) => *inner,
                    _ => leaf_ty,
                };
                let leaf_ty = if self.tcx.is_container_handle(referent) {
                    referent
                } else {
                    leaf_ty
                };
                let leaf_is_heap_value = matches!(
                    self.tcx.kind(leaf_ty),
                    Some(
                        TyKind::String | TyKind::Slice(_) | TyKind::Vec(_) | TyKind::HashMap { .. }
                    )
                ) || self.tcx.is_managed_handle(leaf_ty)
                    || self.tcx.is_container_handle(leaf_ty);
                // A `&mut String` or `&mut json::Value` names the slot a
                // callee rebinds, a bare local's or a field's or element's
                // alike: the value is replaced whole, never edited where it
                // lies.
                let bare_mut_string = *mutable
                    && matches!(
                        self.tcx.kind(self.place_leaf_ty(place)),
                        Some(TyKind::String | TyKind::JsonValue)
                    );
                // A local whose slot holds a pointer to its value - which is
                // what the place-read walk auto-derefs - names the referent
                // through that pointer, not through the slot holding it.
                let pointer_local = place.projection.is_empty()
                    && Self::is_pointer_local_ty(self.tcx, self.body.local_ty(place.local));
                // A `&mut` payload enum is the receiver a callee rebinds whole
                // (`*self = Variant(..)`), so it names the caller's slot and
                // the store lands where the caller reads its binding back.
                let bare_mut_enum = *mutable
                    && ((place.projection.is_empty()
                        && self.tcx.is_payload_enum(self.body.local_ty(place.local)))
                        || (!self.tcx.is_payload_enum(leaf_ty)
                            && self.tcx.mut_ref_names_variable(leaf_ty)));
                if !bare_mut_string
                    && !bare_mut_enum
                    && (leaf_is_heap_value
                        || pointer_local
                        || place.projection.is_empty()
                            && self.tcx.is_payload_enum(self.body.local_ty(place.local)))
                {
                    let value = self.lower_place_read(place);
                    // A container handle a slot keeps as an integer word is
                    // still the handle the reference carries.
                    if self.tcx.is_container_handle(leaf_ty)
                        && render_ty(self.tcx, self.place_leaf_ty(place)) == "i64"
                    {
                        let handle = self.fresh();
                        writeln!(self.out, "  {handle} = inttoptr i64 {value} to ptr").ok();
                        return Ok(handle);
                    }
                    Ok(value)
                } else if place.projection.is_empty() {
                    Ok(local_slot(place.local))
                } else {
                    Ok(self.lower_place_address(place))
                }
            }
            Rvalue::Len(place) => {
                // `Rvalue::Len` reports the length of a
                // runtime-managed sequence. Stack-allocated
                // arrays have static lengths the compiler
                // folds from the type; heap-backed
                // `Vec`/`Slice`/`String` values go through
                // `gos_rt_len`.
                let ty = self.place_leaf_ty(place);
                if let Some(TyKind::Array { len, .. }) = self.tcx.kind(ty) {
                    return Ok(format!("{}", len.to_usize()));
                }
                // A bare local of Vec/Slice type with a non-String
                // element reads its length straight from the leading
                // i64 of the GosVec header (NULL -> 0), which removes
                // a per-iteration FFI call from every
                // `while i < xs.len()` loop. `Vec<String>` stays on
                // `gos_rt_len`: `env::args()` hands out a sentinel
                // pointer whose length lives in `ARGS_LEN`, not at
                // `*p`. Projected places keep the call as well.
                if place.projection.is_empty() {
                    let mut peeled = ty;
                    while let Some(TyKind::Ref { inner, .. }) = self.tcx.kind(peeled) {
                        peeled = *inner;
                    }
                    let elem = match self.tcx.kind(peeled) {
                        Some(TyKind::Vec(e) | TyKind::Slice(e)) => Some(*e),
                        _ => None,
                    };
                    let inlineable =
                        elem.is_some_and(|e| !matches!(self.tcx.kind(e), Some(TyKind::String)));
                    if inlineable {
                        let ptr = self.fresh();
                        writeln!(
                            self.out,
                            "  {ptr} = load ptr, ptr {slot}",
                            slot = local_slot(place.local),
                        )
                        .unwrap();
                        let s = self.next_ssa;
                        self.next_ssa += 1;
                        let (lz, ll, lc) = (
                            format!("len_z_{s}"),
                            format!("len_l_{s}"),
                            format!("len_c_{s}"),
                        );
                        let isnull = self.fresh();
                        writeln!(self.out, "  {isnull} = icmp eq ptr {ptr}, null").unwrap();
                        writeln!(self.out, "  br i1 {isnull}, label %{lz}, label %{ll}").unwrap();
                        writeln!(self.out, "{ll}:").unwrap();
                        let n = self.fresh();
                        writeln!(self.out, "  {n} = load i64, ptr {ptr}").unwrap();
                        writeln!(self.out, "  br label %{lc}").unwrap();
                        writeln!(self.out, "{lz}:").unwrap();
                        writeln!(self.out, "  br label %{lc}").unwrap();
                        writeln!(self.out, "{lc}:").unwrap();
                        let res = self.fresh();
                        writeln!(self.out, "  {res} = phi i64 [ {n}, %{ll} ], [ 0, %{lz} ]")
                            .unwrap();
                        return Ok(res);
                    }
                }
                // For heap-backed shapes the operand is the
                // opaque pointer; call the runtime.
                declare_rt(&mut self.runtime_refs, "gos_rt_len");
                let ptr = if place.projection.is_empty() {
                    let tmp = self.fresh();
                    writeln!(
                        self.out,
                        "  {tmp} = load ptr, ptr {slot}",
                        slot = local_slot(place.local),
                    )
                    .unwrap();
                    tmp
                } else {
                    self.lower_place_address(place)
                };
                let tmp = self.fresh();
                writeln!(self.out, "  {tmp} = call i64 @gos_rt_len(ptr {ptr})").unwrap();
                Ok(tmp)
            }
            Rvalue::Aggregate { .. } | Rvalue::Repeat { .. } => {
                // These rvalues are only legal on the right-hand
                // side of an `Assign` statement, and
                // `lower_assign` routes them directly to the
                // dedicated in-place aggregate store. Reaching
                // them here means the MIR used them as an
                // operand, which the MVP doesn't cover.
                Err(BuildError::InternalLoweringBug(
                    "Aggregate / Repeat as non-assignment rvalue",
                ))
            }
            Rvalue::StaticLoad(sref) => {
                let llvm_ty = render_ty(self.tcx, sref.ty);
                self.register_static_global(sref, &llvm_ty);
                if sref.lent {
                    return Ok(format!("@{}", quoted_static(sref)));
                }
                let tmp = self.fresh();
                writeln!(
                    self.out,
                    "  {tmp} = load {llvm_ty}, ptr @{sym}",
                    sym = quoted_static(sref),
                )
                .unwrap();
                Ok(tmp)
            }
        }
    }

    /// Applies the field ownership operations to persistent inline storage.
    pub(crate) fn static_aggregate_children(
        &mut self,
        ty: Ty,
        base: &str,
        retain: bool,
        guarded: bool,
    ) {
        let fields = gossamer_mir::aggregate_ownership_fields(self.tcx, ty);
        self.static_children(ty, base, retain, guarded, fields);
    }

    fn static_children(
        &mut self,
        ty: Ty,
        base: &str,
        retain: bool,
        guarded: bool,
        fields: Vec<gossamer_mir::AggregateOwnershipField>,
    ) {
        for field in fields {
            let mut leaf_ty = ty;
            let mut byte = 0;
            for index in field.path {
                byte += field_byte_offset(self.tcx, leaf_ty, index);
                leaf_ty = match self.tcx.kind_of(leaf_ty) {
                    TyKind::Tuple(fields) => fields[index as usize],
                    TyKind::Array { elem, .. } => *elem,
                    TyKind::Adt { def, substs } => self
                        .tcx
                        .adt_field_tys(*def, substs)
                        .expect("aggregate field layout")[index as usize],
                    _ => unreachable!("ownership field belongs to an aggregate"),
                };
            }
            let addr = self.fresh();
            writeln!(
                self.out,
                "  {addr} = getelementptr i8, ptr {base}, i64 {byte}"
            )
            .unwrap();
            let helper = if retain { field.retain } else { field.release };
            declare_rt(&mut self.runtime_refs, helper);
            if field.by_address {
                writeln!(self.out, "  call void @{helper}(ptr {addr})").unwrap();
            } else if let Some((ok, err)) = field.carrier {
                let value = self.fresh();
                writeln!(self.out, "  {value} = load i128, ptr {addr}, align 8").unwrap();
                let carrier = self.fat_i128_call_arg(&value);
                writeln!(
                    self.out,
                    "  call void @{helper}({carrier}, i64 {ok}, i64 {err})"
                )
                .unwrap();
            } else {
                let value = self.fresh();
                writeln!(self.out, "  {value} = load ptr, ptr {addr}").unwrap();
                let abi = gossamer_abi::lookup(helper).expect("ownership helper ABI");
                if abi.sig.params[0] == gossamer_abi::AbiType::I64 {
                    let word = self.fresh();
                    writeln!(self.out, "  {word} = ptrtoint ptr {value} to i64").unwrap();
                    writeln!(self.out, "  call void @{helper}(i64 {word})").unwrap();
                } else {
                    writeln!(self.out, "  call void @{helper}(ptr {value})").unwrap();
                }
            }
        }
        if guarded
            && let Some(symbol) = self.tcx.aggr_copy_meta(ty)
            && self.tcx.rc_meta(symbol).is_some_and(|meta| meta.len() > 2)
        {
            let helper = if retain {
                "gos_rt_aggr_retain_children"
            } else {
                "gos_rt_aggr_release_children"
            };
            declare_rt(&mut self.runtime_refs, helper);
            writeln!(
                self.out,
                "  call void @{helper}(ptr {base}, ptr @\"{symbol}\")"
            )
            .unwrap();
        }
    }

    /// A cell owns its last stored value until the program shuts down. Register
    /// one callback that reads that value instead of leaking persistent owners.
    pub(crate) fn register_static_drop(&mut self, sref: &gossamer_mir::StaticRef) {
        let fields = gossamer_mir::value_ownership_fields(self.tcx, sref.ty);
        let root = fields.iter().any(|field| field.path.is_empty());
        let guarded = !root
            && self
                .tcx
                .aggr_copy_meta(sref.ty)
                .and_then(|symbol| self.tcx.rc_meta(symbol))
                .is_some_and(|meta| meta.len() > 2);
        let option_slot = gossamer_mir::is_option_slot_holder(self.tcx, sref.ty);
        if fields.is_empty() && !guarded && !option_slot {
            return;
        }
        let callback_name = format!("{}__drop", sref.link_name);
        let callback = format!("\"{callback_name}\"");
        let base = format!("@{}", quoted_static(sref));
        let saved = std::mem::take(&mut self.out);
        let saved_ssa = std::mem::replace(&mut self.next_ssa, 0);
        // The finalizer is a function of its own, so the slots its calls
        // spill into belong in its entry block, not the enclosing body's.
        let saved_allocas = std::mem::take(&mut self.entry_allocas);
        let comdat =
            if let Some(decl) = crate::emit::coff_comdat_decl("linkonce_odr", &callback_name) {
                self.runtime_refs.insert(decl);
                " comdat"
            } else {
                ""
            };
        writeln!(
            self.out,
            "define linkonce_odr void @{callback}(){comdat} {{\nentry:"
        )
        .unwrap();
        self.static_children(sref.ty, &base, false, guarded, fields);
        self.release_static_option_slot(sref);
        let llvm_ty = render_ty(self.tcx, sref.ty);
        if is_aggregate(self.tcx, sref.ty) {
            if let Some(bytes) = aggregate_storage_bytes(self.tcx, sref.ty) {
                writeln!(
                    self.out,
                    "  store [{bytes} x i8] zeroinitializer, ptr {base}, align 8"
                )
                .unwrap();
            }
        } else {
            let zero = if llvm_ty == "ptr" { "null" } else { "0" };
            writeln!(self.out, "  store {llvm_ty} {zero}, ptr {base}").unwrap();
        }
        writeln!(self.out, "  ret void\n}}").unwrap();
        let body = std::mem::replace(&mut self.out, saved);
        let allocas = std::mem::replace(&mut self.entry_allocas, saved_allocas).concat();
        let definition = body.replacen("entry:\n", &format!("entry:\n{allocas}"), 1);
        self.next_ssa = saved_ssa;
        self.runtime_refs.insert(definition);
        declare_rt(&mut self.runtime_refs, "gos_rt_register_static_drop");
        writeln!(
            self.out,
            "  call void @gos_rt_register_static_drop(ptr {base}, ptr @{callback})"
        )
        .unwrap();
    }

    pub(crate) fn release_static_previous(&mut self, sref: &gossamer_mir::StaticRef) {
        let fields = gossamer_mir::value_ownership_fields(self.tcx, sref.ty);
        if fields.iter().any(|field| field.path.is_empty()) {
            self.static_children(
                sref.ty,
                &format!("@{}", quoted_static(sref)),
                false,
                false,
                fields,
            );
        }
        self.release_static_option_slot(sref);
    }

    /// Releases the copy-blob payload share a carrier static holds, for a
    /// cell whose type `gossamer_mir::is_option_slot_holder` accepts.
    fn release_static_option_slot(&mut self, sref: &gossamer_mir::StaticRef) {
        if !gossamer_mir::is_option_slot_holder(self.tcx, sref.ty) {
            return;
        }
        let (_, release) = gossamer_mir::option_slot_helpers(self.tcx, sref.ty);
        declare_rt(&mut self.runtime_refs, release);
        writeln!(
            self.out,
            "  call void @{release}(ptr @{})",
            quoted_static(sref)
        )
        .unwrap();
    }

    /// Registers the backing module global for a `static mut`. The
    /// definition uses `linkonce_odr` linkage so the same global emitted
    /// from every object that references the static coalesces to one
    /// shared cell at link time. `runtime_refs` is a `BTreeSet`, so the
    /// duplicate definitions a single module emits dedup to one line.
    pub(crate) fn register_static_global(&mut self, sref: &gossamer_mir::StaticRef, llvm_ty: &str) {
        // A pointer-shaped cell starts empty; the entry's prologue writes the
        // storage the declaration names before anything reads it.
        let aggregate_bytes = is_aggregate(self.tcx, sref.ty)
            .then(|| aggregate_storage_bytes(self.tcx, sref.ty))
            .flatten();
        let storage_ty = aggregate_bytes.map(|bytes| format!("[{bytes} x i8]"));
        let llvm_ty = storage_ty.as_deref().unwrap_or(llvm_ty);
        let init = if aggregate_bytes.is_some() {
            "zeroinitializer".to_string()
        } else if llvm_ty == "ptr" {
            "null".to_string()
        } else {
            render_const(&sref.init)
        };
        let comdat = match crate::emit::coff_comdat_decl("linkonce_odr", &sref.link_name) {
            Some(decl) => {
                self.runtime_refs.insert(decl);
                ", comdat"
            }
            None => "",
        };
        let alignment = if aggregate_bytes.is_some() {
            ", align 8"
        } else {
            ""
        };
        self.runtime_refs.insert(format!(
            "@{sym} = linkonce_odr global {llvm_ty} {init}{comdat}{alignment}",
            sym = quoted_static(sref),
        ));
    }

    /// MIR's `CallIntrinsic` is used for stdlib math and
    /// conversion calls the lowerer wants inline (no separate
    /// Call terminator). The MVP covers the single-argument
    /// f64 functions the nbody-shape programs call through
    /// `std::math::sqrt` etc. - each maps to an LLVM intrinsic
    /// (`llvm.sqrt.f64`, `llvm.sin.f64`, …) which `llc -O3`
    /// lowers to the matching SSE/AVX instruction.
    /// Generic `gos_rt_*` runtime-call intrinsic in `Rvalue`
    /// position. Mirrors the Cranelift backend's behaviour:
    /// emit a typed `call` against the named runtime symbol,
    /// returning the result as the destination local's value.
    /// Inlines the pure Result/Option i128 carrier bit-ops
    /// (`gos_rt_result_new` / `_disc` / `_payload` / `_payload_f64`). Returns
    /// `Some(ssa)` (coerced to `dest_ty`) when `name` is one of them, else
    /// `None` so the caller emits the ordinary runtime call. The aggregate
    /// payload extractor `gos_rt_result_payload_i128` and the constructor
    /// `gos_rt_result_new_f64` are left on the call path (the former dereferences
    /// a heap pointer; the latter is rare).
    /// The address an `Option` field held in one word is read and written
    /// through, from the operand MIR hands the niche intrinsics.
    fn niche_slot_address(&mut self, arg: &Operand) -> Result<String, BuildError> {
        let ty = self.operand_llvm_ty(arg);
        let raw = self.lower_operand(arg)?;
        Ok(if ty == "ptr" {
            raw
        } else {
            self.coerce_llvm_value(&raw, &ty, "ptr")
        })
    }

    /// A 128-bit payload of the carrier type `carrier`, boxed into a counted
    /// copy whose address is the payload word: the `Option` / `Result` arm
    /// `disc` selects, when that arm is `i128` / `u128`. `None` for any other
    /// payload.
    fn box_wide_payload(
        &mut self,
        disc: &Operand,
        payload: &Operand,
        carrier: Ty,
    ) -> Result<Option<String>, BuildError> {
        let payload_ty = match payload {
            Operand::Copy(place) if place.projection.is_empty() => {
                Some(self.body.local_ty(place.local))
            }
            _ => {
                let Some(TyKind::Adt { def, substs }) = self.tcx.kind(carrier) else {
                    return Ok(None);
                };
                let types = substs.types();
                // A constant discriminant names the arm; `Some` and `Ok` are 0.
                let arm = match disc {
                    Operand::Const(ConstValue::Int(n)) => usize::try_from(*n).unwrap_or(0),
                    _ => 0,
                };
                match def.local {
                    n if n == u32::MAX - 1 && arm == 0 => types.first().copied(),
                    n if n == u32::MAX => types.get(arm.min(1)).copied(),
                    _ => None,
                }
            }
        };
        let Some(payload_ty) = payload_ty.filter(|ty| self.tcx.is_wide_int(*ty)) else {
            return Ok(None);
        };
        let Some(meta) = self.tcx.aggr_copy_meta(payload_ty).map(str::to_owned) else {
            return Ok(None);
        };
        let value = self.lower_operand(payload)?;
        let allocator = self.rc_alloc_entry(false, Some(&meta));
        let heap = self.emit_rc_alloc(allocator, 16, &format!("@\"{meta}\""), "null");
        writeln!(self.out, "  store i128 {value}, ptr {heap}, align 8").unwrap();
        let word = self.fresh();
        writeln!(self.out, "  {word} = ptrtoint ptr {heap} to i64").unwrap();
        Ok(Some(word))
    }

    fn try_inline_result_carrier(
        &mut self,
        name: &str,
        args: &[Operand],
        dest_ty: &str,
        dest_ty_mir: Ty,
    ) -> Result<Option<String>, BuildError> {
        // Coerce an SSA value to `dest_ty` (a no-op when it already matches,
        // or when the result is discarded into a `void` / unit destination -
        // coercing to `void` would emit an invalid `bitcast .. to void`).
        let coerce_dest = |this: &mut Self, val: String, natural: &str| -> String {
            if dest_ty == natural || dest_ty == "void" || dest_ty.is_empty() {
                val
            } else {
                this.coerce_llvm_value(&val, natural, dest_ty)
            }
        };
        match name {
            // An `Option` field held in one word: zero is `None`, any other
            // word is the `Some` payload.
            "gos_rt_niche_option_load" if args.len() == 1 => {
                let addr = self.niche_slot_address(&args[0])?;
                let (word, none, disc, wide, high, carrier) = (
                    self.fresh(),
                    self.fresh(),
                    self.fresh(),
                    self.fresh(),
                    self.fresh(),
                    self.fresh(),
                );
                writeln!(self.out, "  {word} = load i64, ptr {addr}, align 8").unwrap();
                writeln!(self.out, "  {none} = icmp eq i64 {word}, 0").unwrap();
                writeln!(self.out, "  {disc} = zext i1 {none} to i128").unwrap();
                writeln!(self.out, "  {wide} = zext i64 {word} to i128").unwrap();
                writeln!(self.out, "  {high} = shl i128 {wide}, 64").unwrap();
                writeln!(self.out, "  {carrier} = or i128 {high}, {disc}").unwrap();
                Ok(Some(coerce_dest(self, carrier, "i128")))
            }
            "gos_rt_niche_option_store" if args.len() == 2 => {
                let addr = self.niche_slot_address(&args[0])?;
                let c_ty = self.operand_llvm_ty(&args[1]);
                let c_raw = self.lower_operand(&args[1])?;
                let carrier = if c_ty == "i128" {
                    c_raw
                } else {
                    self.coerce_llvm_value(&c_raw, &c_ty, "i128")
                };
                let (disc, shifted, payload, some, word) = (
                    self.fresh(),
                    self.fresh(),
                    self.fresh(),
                    self.fresh(),
                    self.fresh(),
                );
                writeln!(self.out, "  {disc} = trunc i128 {carrier} to i64").unwrap();
                writeln!(self.out, "  {shifted} = lshr i128 {carrier}, 64").unwrap();
                writeln!(self.out, "  {payload} = trunc i128 {shifted} to i64").unwrap();
                writeln!(self.out, "  {some} = icmp eq i64 {disc}, 0").unwrap();
                writeln!(
                    self.out,
                    "  {word} = select i1 {some}, i64 {payload}, i64 0"
                )
                .unwrap();
                writeln!(self.out, "  store i64 {word}, ptr {addr}, align 8").unwrap();
                Ok(Some(coerce_dest(self, "0".to_string(), "i64")))
            }
            "gos_rt_result_new" | "gos_rt_result_new_owned" if args.len() == 2 => {
                // A Unit / `void` operand (`Ok(())`, `Some(())`) carries no
                // bits: pack it as 0, matching the runtime-call arg path's
                // void guard. Coercing a `void` value would emit an invalid
                // `bitcast void to i64`.
                let to_i64_word = |this: &mut Self, arg: &Operand| -> Result<String, BuildError> {
                    let ty = this.operand_llvm_ty(arg);
                    if ty == "void" || ty.is_empty() {
                        return Ok("0".to_string());
                    }
                    let raw = this.lower_operand(arg)?;
                    Ok(if ty == "i64" {
                        raw
                    } else {
                        this.coerce_llvm_value(&raw, &ty, "i64")
                    })
                };
                let disc = to_i64_word(self, &args[0])?;
                // Aggregate payloads (by-value struct / tuple / inline enum)
                // must be heap-copied so the packed pointer outlives the
                // constructing frame - identical to the runtime-call arg path.
                // The owning spelling says the payload's own walk over its
                // children was removed, so the box takes the share those words
                // already carried instead of minting one.
                let owned = name == "gos_rt_result_new_owned";
                // A payload with no fields carries no bits, as `()` does.
                let payload = if self.is_field_free_operand(&args[1]) {
                    "0".to_string()
                } else if let Some(boxed) =
                    self.box_wide_payload(&args[0], &args[1], dest_ty_mir)?
                {
                    boxed
                } else if let Some(hv) = self
                    .maybe_heap_copy_value_enum(&args[1])
                    .or_else(|| self.maybe_heap_copy_aggregate_moved(&args[1], owned))
                {
                    hv
                } else {
                    to_i64_word(self, &args[1])?
                };
                let disc128 = self.fresh();
                writeln!(self.out, "  {disc128} = zext i64 {disc} to i128").unwrap();
                let pay128 = self.fresh();
                writeln!(self.out, "  {pay128} = zext i64 {payload} to i128").unwrap();
                let payhi = self.fresh();
                writeln!(self.out, "  {payhi} = shl i128 {pay128}, 64").unwrap();
                let packed = self.fresh();
                writeln!(self.out, "  {packed} = or i128 {payhi}, {disc128}").unwrap();
                Ok(Some(coerce_dest(self, packed, "i128")))
            }
            // `gos_rt_weak_opt_payload` is the payload extract of a
            // `w.upgrade()` result pinned in the frame's shadow local:
            // identical bit-op to `gos_rt_result_payload` (the None payload
            // word is 0, so the extract already reads as null for None); the
            // distinct MIR name only marks the destination as owned in the
            // drop pass.
            "gos_rt_result_disc"
            | "gos_rt_result_payload"
            | "gos_rt_weak_opt_payload"
            | "gos_rt_result_payload_f64"
                if args.len() == 1 =>
            {
                let r_ty = self.operand_llvm_ty(&args[0]);
                let r_raw = self.lower_operand(&args[0])?;
                let r = if r_ty == "i128" {
                    r_raw
                } else {
                    self.coerce_llvm_value(&r_raw, &r_ty, "i128")
                };
                if name == "gos_rt_result_disc" {
                    // Low 64 bits.
                    let d = self.fresh();
                    writeln!(self.out, "  {d} = trunc i128 {r} to i64").unwrap();
                    return Ok(Some(coerce_dest(self, d, "i64")));
                }
                // High 64 bits.
                let hi = self.fresh();
                writeln!(self.out, "  {hi} = lshr i128 {r}, 64").unwrap();
                let p64 = self.fresh();
                writeln!(self.out, "  {p64} = trunc i128 {hi} to i64").unwrap();
                // A float payload is carried as its bit pattern, so the word
                // is reinterpreted whenever the destination is a float. A
                // generic template names the plain extractor before its
                // payload type is known, and its specialised copy reads into
                // the float local that instantiation declares.
                // A 128-bit payload is boxed, and the word is the box's
                // address; `None` carries a null word, which reads as zero. A
                // nested carrier reads through `gos_rt_result_payload_i128`,
                // so an `i128` destination here is a 128-bit integer.
                if dest_ty == "i128" && name == "gos_rt_result_payload" {
                    let boxed = self.fresh();
                    writeln!(self.out, "  {boxed} = inttoptr i64 {p64} to ptr").unwrap();
                    let present = self.fresh();
                    writeln!(self.out, "  {present} = icmp ne i64 {p64}, 0").unwrap();
                    let safe = self.fresh();
                    writeln!(
                        self.out,
                        "  {safe} = select i1 {present}, ptr {boxed}, ptr @gos_rt_wide_zero"
                    )
                    .unwrap();
                    self.runtime_refs.insert(
                        "@gos_rt_wide_zero = external dso_local global [2 x i64]".to_string(),
                    );
                    let wide = self.fresh();
                    writeln!(self.out, "  {wide} = load i128, ptr {safe}, align 8").unwrap();
                    return Ok(Some(coerce_dest(self, wide, "i128")));
                }
                if name == "gos_rt_result_payload_f64" || matches!(dest_ty, "double" | "float") {
                    let f = self.fresh();
                    writeln!(self.out, "  {f} = bitcast i64 {p64} to double").unwrap();
                    return Ok(Some(coerce_dest(self, f, "double")));
                }
                Ok(Some(coerce_dest(self, p64, "i64")))
            }
            // `.unwrap()` is the discriminant test and the payload word, with
            // a panic on the empty arm. The shim reaching it costs an FFI
            // call and a two-register i128 argument for that, which a walk
            // over a linked structure pays once per step.
            "gos_rt_option_unwrap" | "gos_rt_result_unwrap" if args.len() == 1 => {
                let r_ty = self.operand_llvm_ty(&args[0]);
                let r_raw = self.lower_operand(&args[0])?;
                let r = if r_ty == "i128" {
                    r_raw
                } else {
                    self.coerce_llvm_value(&r_raw, &r_ty, "i128")
                };
                let message = if name == "gos_rt_option_unwrap" {
                    "called `Option::unwrap()` on a `None` value"
                } else {
                    "called `Result::unwrap()` on an `Err` value"
                };
                let p64 = self.emit_carrier_unwrap(&r, message);
                Ok(Some(coerce_dest(self, p64, "i64")))
            }
            _ => Ok(None),
        }
    }

    /// Lowers `destination = unwrap(carrier)` reached as a call terminator.
    ///
    /// The payload word is produced inline; the destination is then filled the
    /// way the call path fills it from the shim's answer: a multi-slot
    /// aggregate copies its slots out of the payload's address, an aggregate
    /// held as one handle stores the handle, and anything else takes the word
    /// at the destination's type.
    pub(crate) fn lower_carrier_unwrap_terminator(
        &mut self,
        name: &str,
        args: &[Operand],
        destination: &Place,
        target: Option<&gossamer_mir::BlockId>,
    ) -> Result<(), BuildError> {
        let r_ty = self.operand_llvm_ty(&args[0]);
        let r_raw = self.lower_operand(&args[0])?;
        let r = if r_ty == "i128" {
            r_raw
        } else {
            self.coerce_llvm_value(&r_raw, &r_ty, "i128")
        };
        let message = if name == "gos_rt_option_unwrap" {
            "called `Option::unwrap()` on a `None` value"
        } else {
            "called `Result::unwrap()` on an `Err` value"
        };
        let word = self.emit_carrier_unwrap(&r, message);
        let dest_ty_mir = self.place_leaf_ty(destination);
        let dest_ty = render_ty(self.tcx, dest_ty_mir);
        if is_unit(self.tcx, dest_ty_mir) || dest_ty == "void" {
            // Nothing to store.
        } else if is_aggregate(self.tcx, dest_ty_mir) {
            let as_ptr = self.fresh();
            writeln!(self.out, "  {as_ptr} = inttoptr i64 {word} to ptr").unwrap();
            if destination.projection.is_empty() && self.node_aliases.contains(&destination.local) {
                // The payload stays where it is: the local holds its address.
                writeln!(
                    self.out,
                    "  store ptr {as_ptr}, ptr {slot}",
                    slot = local_slot(destination.local)
                )
                .unwrap();
            } else if let Some(slots) = slot_count(self.tcx, dest_ty_mir) {
                // A payload of no words (an empty struct) has no box behind
                // its word, and nothing to copy.
                if slots > 0 {
                    let slot = if destination.projection.is_empty() {
                        local_slot(destination.local)
                    } else {
                        self.lower_place_address(destination)
                    };
                    let bytes = u64::from(slots) * 8;
                    writeln!(
                        self.out,
                        "  call void @llvm.memcpy.p0.p0.i64(ptr {slot}, ptr {as_ptr}, i64 {bytes}, i1 false)"
                    )
                    .unwrap();
                }
            } else {
                self.store_value_to_place(destination, "ptr", &as_ptr);
            }
        } else if dest_ty == "double" || dest_ty == "float" {
            let bits = self.fresh();
            writeln!(self.out, "  {bits} = bitcast i64 {word} to {dest_ty}").unwrap();
            self.store_value_to_place(destination, &dest_ty, &bits);
        } else if dest_ty == "i64" {
            self.store_value_to_place(destination, "i64", &word);
        } else {
            let coerced = self.coerce_llvm_value(&word, "i64", &dest_ty);
            self.store_value_to_place(destination, &dest_ty, &coerced);
        }
        emit_terminator_branch(&mut self.out, target);
        Ok(())
    }

    /// Emits the payload of a carrier that must hold one, panicking with
    /// `message` on the empty arm exactly as the shim does.
    fn emit_carrier_unwrap(&mut self, carrier: &str, message: &str) -> String {
        declare_rt(&mut self.runtime_refs, "gos_rt_panic");
        let s = self.next_ssa;
        self.next_ssa += 1;
        let (empty, held) = (format!("uw_empty_{s}"), format!("uw_held_{s}"));
        let disc = self.fresh();
        writeln!(self.out, "  {disc} = trunc i128 {carrier} to i64").unwrap();
        let bad = self.fresh();
        writeln!(self.out, "  {bad} = icmp ne i64 {disc}, 0").unwrap();
        writeln!(self.out, "  br i1 {bad}, label %{empty}, label %{held}").unwrap();
        let cold_start = self.out.len();
        writeln!(self.out, "{empty}:").unwrap();
        self.emit_panic_site_line();
        let (label, _) = self.strings.borrow_mut().intern(message);
        writeln!(self.out, "  call void @gos_rt_panic(ptr {label})").unwrap();
        writeln!(self.out, "  unreachable").unwrap();
        self.mark_cold(cold_start);
        writeln!(self.out, "{held}:").unwrap();
        let hi = self.fresh();
        writeln!(self.out, "  {hi} = lshr i128 {carrier}, 64").unwrap();
        let p64 = self.fresh();
        writeln!(self.out, "  {p64} = trunc i128 {hi} to i64").unwrap();
        p64
    }

    /// `x.abs()` for an `i64`, saturating as `gos_rt_math_abs_i64` does:
    /// `i64::MIN` answers `i64::MAX`. Three instructions, where a call would
    /// cost a frame per use in an arithmetic loop.
    pub(crate) fn inline_saturating_abs_i64(&mut self, word: &str) -> String {
        self.runtime_refs
            .insert("declare i64 @llvm.abs.i64(i64, i1)".to_string());
        let abs = self.fresh();
        let is_min = self.fresh();
        let out = self.fresh();
        writeln!(
            self.out,
            "  {abs} = call i64 @llvm.abs.i64(i64 {word}, i1 false)"
        )
        .unwrap();
        writeln!(
            self.out,
            "  {is_min} = icmp eq i64 {word}, -9223372036854775808"
        )
        .unwrap();
        writeln!(
            self.out,
            "  {out} = select i1 {is_min}, i64 9223372036854775807, i64 {abs}"
        )
        .unwrap();
        out
    }

    pub(crate) fn lower_runtime_call_intrinsic(
        &mut self,
        name: &str,
        args: &[Operand],
        dest_local: Local,
    ) -> Result<String, BuildError> {
        if name == "gos_rt_math_abs_i64" && args.len() == 1 {
            let raw = self.lower_operand(&args[0])?;
            let ty = self.operand_llvm_ty(&args[0]);
            let word = self.coerce_llvm_value(&raw, &ty, "i64");
            let abs = self.inline_saturating_abs_i64(&word);
            let dest_ty = render_ty(self.tcx, self.body.local_ty(dest_local));
            return Ok(self.coerce_llvm_value(&abs, "i64", &dest_ty));
        }
        // A handle's retain or release is a no-op on null, and a frame's exit
        // sweep reaches the bindings of every arm it did not take with nothing
        // in them: test inline, and call only for a live handle.
        let counts_one_handle = matches!(
            name,
            "gos_rt_rc_release"
                | "gos_rt_rc_retain"
                | "gos_rt_vec_free"
                | "gos_rt_vec_retain"
                | "gos_rt_str_free_typed"
                | "gos_rt_str_retain_typed"
        );
        if counts_one_handle
            && let [arg @ Operand::Copy(_)] = args
            && matches!(self.operand_llvm_ty(arg).as_str(), "ptr" | "i64")
        {
            let ty = self.operand_llvm_ty(arg);
            let handle = self.lower_operand(arg)?;
            let zero = if ty == "ptr" { "null" } else { "0" };
            let is_null = self.fresh();
            writeln!(self.out, "  {is_null} = icmp eq {ty} {handle}, {zero}").unwrap();
            let live_l = self.fresh_label("handle_live");
            let done_l = self.fresh_label("handle_done");
            writeln!(
                self.out,
                "  br i1 {is_null}, label %{done_l}, label %{live_l}"
            )
            .unwrap();
            writeln!(self.out, "{live_l}:").unwrap();
            if matches!(name, "gos_rt_rc_retain" | "gos_rt_rc_release") {
                let word = self.coerce_llvm_value(&handle, &ty, "i64");
                self.emit_rc_count_inline(name == "gos_rt_rc_retain", &word, &done_l);
            }
            let result = self.emit_runtime_call_intrinsic(name, args, dest_local)?;
            writeln!(self.out, "  br label %{done_l}").unwrap();
            writeln!(self.out, "{done_l}:").unwrap();
            return Ok(result);
        }
        self.emit_runtime_call_intrinsic(name, args, dest_local)
    }

    /// A retain or release of the non-null counted pointer `word` taken
    /// inline where the runtime would only adjust the count, branching to
    /// `done` after it; every other case falls through to the runtime call
    /// that follows.
    ///
    /// The inline path stands aside for a string (an odd pointer), for armed
    /// instrumentation (the call records the count), for a region object
    /// (counted by neither), for a shared or immortal object, and, on a
    /// release, for the last reference or a survivor whose layout a cycle can
    /// pass through (the call buffers it as a candidate).
    fn emit_rc_count_inline(&mut self, retain: bool, word: &str, done: &str) {
        use gossamer_abi::rc::header;
        for decl in [
            "@gos_rt_instrumentation = external dso_local global i8",
            "@gos_rt_region_arena_base = external dso_local global i64",
            "@gos_rt_region_arena_len = external dso_local global i64",
            "@gos_rt_meta_acyclic = external dso_local global i64",
        ] {
            self.runtime_refs.insert(decl.to_string());
        }
        let slow = self.fresh_label("rc_slow");
        let check = self.fresh_label("rc_check");
        let counted = self.fresh_label("rc_counted");
        let fast = self.fresh_label("rc_fast");
        let tag = self.fresh();
        let odd = self.fresh();
        let armed = self.fresh();
        let armed_b = self.fresh();
        let aside = self.fresh();
        writeln!(self.out, "  {tag} = and i64 {word}, 1").unwrap();
        writeln!(self.out, "  {odd} = icmp ne i64 {tag}, 0").unwrap();
        writeln!(
            self.out,
            "  {armed} = load atomic i8, ptr @gos_rt_instrumentation monotonic, align 1"
        )
        .unwrap();
        writeln!(self.out, "  {armed_b} = icmp ne i8 {armed}, 0").unwrap();
        writeln!(self.out, "  {aside} = or i1 {odd}, {armed_b}").unwrap();
        writeln!(self.out, "  br i1 {aside}, label %{slow}, label %{check}").unwrap();
        writeln!(self.out, "{check}:").unwrap();
        // The base is published after its length, so a reader that sees a
        // base sees the length that goes with it; no base means no arena. A
        // tagged word with no pointer under its tag (a unit variant) counts
        // nothing either.
        let payload = self.fresh();
        let base = self.fresh();
        let len = self.fresh();
        let off = self.fresh();
        let within = self.fresh();
        let based = self.fresh();
        let region = self.fresh();
        writeln!(self.out, "  {payload} = and i64 {word}, -8").unwrap();
        writeln!(
            self.out,
            "  {base} = load atomic i64, ptr @gos_rt_region_arena_base acquire, align 8"
        )
        .unwrap();
        writeln!(
            self.out,
            "  {len} = load atomic i64, ptr @gos_rt_region_arena_len monotonic, align 8"
        )
        .unwrap();
        writeln!(self.out, "  {off} = sub i64 {payload}, {base}").unwrap();
        writeln!(self.out, "  {within} = icmp ult i64 {off}, {len}").unwrap();
        writeln!(self.out, "  {based} = icmp ne i64 {base}, 0").unwrap();
        writeln!(self.out, "  {region} = and i1 {within}, {based}").unwrap();
        let bare = self.fresh();
        let uncounted = self.fresh();
        writeln!(self.out, "  {bare} = icmp eq i64 {payload}, 0").unwrap();
        writeln!(self.out, "  {uncounted} = or i1 {region}, {bare}").unwrap();
        writeln!(
            self.out,
            "  br i1 {uncounted}, label %{done}, label %{counted}"
        )
        .unwrap();
        writeln!(self.out, "{counted}:").unwrap();
        let count_at = self.fresh();
        let count_ptr = self.fresh();
        let strong = self.fresh();
        let flags = self.fresh();
        let local = self.fresh();
        let count = self.fresh();
        writeln!(
            self.out,
            "  {count_at} = add i64 {payload}, {}",
            header::STRONG_OFFSET
        )
        .unwrap();
        writeln!(self.out, "  {count_ptr} = inttoptr i64 {count_at} to ptr").unwrap();
        writeln!(
            self.out,
            "  {strong} = load atomic i32, ptr {count_ptr} monotonic, align 4"
        )
        .unwrap();
        writeln!(
            self.out,
            "  {flags} = and i32 {strong}, {}",
            header::SHARED_BIT | header::REGION_BIT
        )
        .unwrap();
        writeln!(self.out, "  {local} = icmp eq i32 {flags}, 0").unwrap();
        writeln!(
            self.out,
            "  {count} = and i32 {strong}, {}",
            header::STRONG_COUNT_MASK
        )
        .unwrap();
        let next = self.fresh();
        if retain {
            // Below the pinned counts by two, the bump stays an ordinary count.
            let room = self.fresh();
            let take = self.fresh();
            let buffered = self.fresh();
            let bumped = self.fresh();
            writeln!(
                self.out,
                "  {room} = icmp ult i32 {count}, {}",
                header::STRONG_PINNED_MIN - 1
            )
            .unwrap();
            writeln!(self.out, "  {take} = and i1 {local}, {room}").unwrap();
            writeln!(self.out, "  br i1 {take}, label %{fast}, label %{slow}").unwrap();
            writeln!(self.out, "{fast}:").unwrap();
            // As the runtime's increment: the count up, the color back to
            // black, the buffered bit kept.
            writeln!(
                self.out,
                "  {buffered} = and i32 {strong}, {}",
                header::BUFFERED_BIT
            )
            .unwrap();
            writeln!(self.out, "  {bumped} = add i32 {count}, 1").unwrap();
            writeln!(self.out, "  {next} = or i32 {buffered}, {bumped}").unwrap();
        } else {
            // A survivor of an ordinary count whose layout no cycle can pass
            // through, or a leaf, needs nothing past the decrement.
            let several = self.fresh();
            let mortal = self.fresh();
            let meta_at = self.fresh();
            let meta_ptr = self.fresh();
            let meta = self.fresh();
            let id = self.fresh();
            let word_ix = self.fresh();
            let bit_ix = self.fresh();
            let word_ptr = self.fresh();
            let bits = self.fresh();
            let mask = self.fresh();
            let hit = self.fresh();
            let acyclic = self.fresh();
            let leaf = self.fresh();
            let settled = self.fresh();
            let counted_ok = self.fresh();
            let take = self.fresh();
            writeln!(self.out, "  {several} = icmp ugt i32 {count}, 1").unwrap();
            writeln!(
                self.out,
                "  {mortal} = icmp ult i32 {count}, {}",
                header::STRONG_PINNED_MIN
            )
            .unwrap();
            writeln!(
                self.out,
                "  {meta_at} = add i64 {payload}, {}",
                header::META_ID_OFFSET
            )
            .unwrap();
            writeln!(self.out, "  {meta_ptr} = inttoptr i64 {meta_at} to ptr").unwrap();
            writeln!(self.out, "  {meta} = load i16, ptr {meta_ptr}, align 2").unwrap();
            writeln!(self.out, "  {id} = zext i16 {meta} to i64").unwrap();
            writeln!(
                self.out,
                "  {word_ix} = lshr i64 {id}, {}",
                header::ACYCLIC_WORD_BITS.trailing_zeros()
            )
            .unwrap();
            writeln!(
                self.out,
                "  {bit_ix} = and i64 {id}, {}",
                header::ACYCLIC_WORD_BITS - 1
            )
            .unwrap();
            writeln!(
                self.out,
                "  {word_ptr} = getelementptr i64, ptr @gos_rt_meta_acyclic, i64 {word_ix}"
            )
            .unwrap();
            writeln!(
                self.out,
                "  {bits} = load atomic i64, ptr {word_ptr} monotonic, align 8"
            )
            .unwrap();
            writeln!(self.out, "  {mask} = shl i64 1, {bit_ix}").unwrap();
            writeln!(self.out, "  {hit} = and i64 {bits}, {mask}").unwrap();
            writeln!(self.out, "  {acyclic} = icmp ne i64 {hit}, 0").unwrap();
            writeln!(self.out, "  {leaf} = icmp eq i64 {id}, 0").unwrap();
            writeln!(self.out, "  {settled} = or i1 {acyclic}, {leaf}").unwrap();
            writeln!(self.out, "  {counted_ok} = and i1 {several}, {mortal}").unwrap();
            let both = self.fresh();
            writeln!(self.out, "  {both} = and i1 {local}, {counted_ok}").unwrap();
            writeln!(self.out, "  {take} = and i1 {both}, {settled}").unwrap();
            writeln!(self.out, "  br i1 {take}, label %{fast}, label %{slow}").unwrap();
            writeln!(self.out, "{fast}:").unwrap();
            writeln!(self.out, "  {next} = sub i32 {strong}, 1").unwrap();
        }
        writeln!(
            self.out,
            "  store atomic i32 {next}, ptr {count_ptr} monotonic, align 4"
        )
        .unwrap();
        writeln!(self.out, "  br label %{done}").unwrap();
        writeln!(self.out, "{slow}:").unwrap();
    }

    /// The runtime call [`Self::lower_runtime_call_intrinsic`] makes.
    fn emit_runtime_call_intrinsic(
        &mut self,
        name: &str,
        args: &[Operand],
        dest_local: Local,
    ) -> Result<String, BuildError> {
        let dest_ty = render_ty(self.tcx, self.body.local_ty(dest_local));
        // Inline the Result/Option i128 carrier bit-ops. The runtime encodes a
        // `Result<T, E>` / `Option<T>` as a 2-word by-value i128 with the
        // discriminant in the low 64 bits and the payload in the high 64 bits
        // (`c_abi/vec.rs::pack_result`). The `new`/`disc`/`payload` shims are
        // pure register pack/unpack, so `?`-heavy code stops paying an FFI call
        // per propagation. Inlining also sidesteps the Win64 i128 by-pointer /
        // `<16 x i8>` calling convention entirely - no ABI boundary is crossed.
        if let Some(inlined) =
            self.try_inline_result_carrier(name, args, &dest_ty, self.body.local_ty(dest_local))?
        {
            return Ok(inlined);
        }
        if name == "gos_rt_bits_trailing_zeros" && args.len() == 1 {
            let raw = self.lower_operand(&args[0])?;
            let ty = self.operand_llvm_ty(&args[0]);
            let word = self.coerce_llvm_value(&raw, &ty, "i64");
            self.runtime_refs
                .insert("declare i64 @llvm.cttz.i64(i64, i1)".to_string());
            let count = self.fresh();
            writeln!(
                self.out,
                "  {count} = call i64 @llvm.cttz.i64(i64 {word}, i1 false)"
            )
            .unwrap();
            return Ok(self.coerce_llvm_value(&count, "i64", &dest_ty));
        }
        if matches!(name, "gos_rt_f64_mul_add" | "gos_rt_f32_mul_add") && args.len() == 3 {
            let value = self.inline_mul_add(name == "gos_rt_f32_mul_add", args)?;
            return Ok(self.coerce_llvm_value(&value, "double", &dest_ty));
        }
        // Pull canonical parameter types from the runtime registry
        // when the symbol is registered. This sidesteps two related
        // miscompiles: (a) a Unit / `void` operand becoming a `void`
        // call-site argument (LLVM rejects this), and (b) two
        // distinct calls for the same symbol producing two divergent
        // `declare` lines (LLVM rejects redefinition).
        let registry_param_llvm: Vec<String> = gossamer_abi::lookup(name)
            .map(|e| {
                e.sig
                    .params
                    .iter()
                    .map(|p| p.llvm_ir().to_string())
                    .collect()
            })
            .unwrap_or_default();
        // `gos_rt_chan_send` / `gos_rt_chan_try_send` expect their
        // second argument to be `*const u8` - a pointer to a
        // memory slot holding the value bytes (the runtime
        // memcpys `chan.elem_bytes` from there). A naive
        // `inttoptr i64 N to ptr` produces a wild pointer that
        // segfaults inside `push_back`. Stack-spill the value
        // and pass the slot address, matching the Cranelift
        // backend.
        let chan_send_spill = matches!(
            name,
            "gos_rt_chan_send"
                | "gos_rt_chan_send_take"
                | "gos_rt_chan_try_send"
                | "gos_rt_chan_send_select_arm"
        );
        // `gos_rt_result_new(disc, payload)` stores `payload` as an
        // i64. For aggregate payloads (struct literals, tuples,
        // arrays built on this function's stack), the operand's
        // value in the flat-slot ABI is its stack alloca address -
        // which becomes dangling the moment the caller's frame
        // pops. Heap-copy the aggregate before passing so the
        // pointer outlives the function return.
        let result_new_heap_copy = matches!(name, "gos_rt_result_new" | "gos_rt_result_new_owned");
        // HashMap insert with struct value - same rationale as
        // `gos_rt_result_new`: the value lives on the inserting
        // frame's stack and goes dangling once that frame returns.
        let map_insert_heap_copy = matches!(
            name,
            "gos_rt_map_insert_i64_i64"
                | "gos_rt_map_insert_str_i64"
                | "gos_rt_map_insert_typed_str_i64"
                | "gos_rt_map_insert_i64_i64_opt"
                | "gos_rt_map_insert_str_i64_opt"
                | "gos_rt_map_insert_typed_str_i64_opt"
        );
        // The same rationale for the content-keyed inserts, whose value
        // is one argument later because the key's layout descriptor
        // travels between them. A stored value that still points at the
        // inserting frame's slot is re-written by the next iteration, so
        // every entry reads as the last one inserted.
        let skey_insert_heap_copy = matches!(
            name,
            "gos_rt_map_insert_skey"
                | "gos_rt_map_insert_skey_opt"
                | "gos_rt_map_insert_ekey_opt"
                // `or_insert` stores its default when the slot is
                // absent, so that default is a stored value too.
                | "gos_rt_map_or_insert_skey"
                | "gos_rt_map_or_insert_ekey"
        );
        // `gos_rt_enum_box_aggr(size, meta, src)`, its share-taking form, and
        // its weak-cell sibling `gos_rt_rc_weak_cell`: the second argument names a module-global
        // `RC_KIND_STRUCT` meta blob (the cell's child layout), and the third
        // is the source aggregate's stack slot ADDRESS - not the value its
        // first word holds.
        let enum_box_aggr = matches!(
            name,
            "gos_rt_enum_box_aggr" | "gos_rt_enum_box_aggr_take" | "gos_rt_rc_weak_cell"
        );
        // An ordered container's push takes the address of the element's
        // slots: the store copies its own stride from it, and the sift
        // compares through the descriptor that follows.
        let heap_push_by_address = gossamer_abi::takes_elem_by_address(name);
        // A content-keyed map or set reads the key's slots through the
        // descriptor that travels with the call, so the key is passed by
        // address - an aggregate's own storage, or a fresh slot holding a
        // two-word `Option` carrier.
        let skey_by_address = gossamer_abi::takes_key_by_address(name);

        let mut arg_text = String::new();
        // A map insert whose value is an aggregate copies it into a
        // reference-counted blob at the call site, at strong 1 - the frame's
        // own share, which the MIR passes cannot see to pair a release for.
        // Recorded here so it is given back right after the call stores it.
        let mut minted_blob: Option<String> = None;
        for (i, arg) in args.iter().enumerate() {
            if i > 0 {
                arg_text.push_str(", ");
            }
            if enum_box_aggr && i == 1 {
                let meta = match arg {
                    Operand::Const(ConstValue::Str(sym)) if !sym.is_empty() => {
                        format!("@\"{sym}\"")
                    }
                    _ => "null".to_string(),
                };
                let _ = write!(arg_text, "ptr {meta}");
                continue;
            }
            if enum_box_aggr
                && i == 2
                && let Operand::Copy(place) = arg
                && place.projection.is_empty()
            {
                let slot = local_slot(place.local);
                let _ = write!(arg_text, "ptr {slot}");
                continue;
            }
            if (heap_push_by_address || skey_by_address) && i == 1 {
                let addr = if skey_by_address {
                    self.skey_slot_address(arg)?
                } else {
                    self.elem_slot_address(arg)?
                };
                let _ = write!(arg_text, "ptr {addr}");
                continue;
            }
            let a_ty = self.operand_llvm_ty(arg);
            let a_v = self.lower_operand(arg)?;
            if result_new_heap_copy && i == 1 && self.is_field_free_operand(arg) {
                arg_text.push_str("i64 0");
                continue;
            }
            if result_new_heap_copy
                && i == 1
                && let Some(heap_v) = self
                    .maybe_heap_copy_value_enum(arg)
                    .or_else(|| self.maybe_heap_copy_aggregate(arg))
            {
                let _ = write!(arg_text, "i64 {heap_v}");
                continue;
            }
            if map_insert_heap_copy
                && i == 2
                && let Some(heap_v) = self
                    .maybe_heap_copy_value_enum(arg)
                    .or_else(|| self.maybe_heap_copy_aggregate_for_map(arg))
            {
                let _ = write!(arg_text, "i64 {heap_v}");
                minted_blob = Some(heap_v);
                continue;
            }
            if skey_insert_heap_copy
                && i == 3
                && let Some(heap_v) = self
                    .maybe_heap_copy_value_enum(arg)
                    .or_else(|| self.maybe_heap_copy_aggregate_for_map(arg))
            {
                let _ = write!(arg_text, "i64 {heap_v}");
                minted_blob = Some(heap_v);
                continue;
            }
            if chan_send_spill && i == 1 {
                // A by-value aggregate (struct / tuple / array) lives in
                // the sending frame's stack alloca; storing its address
                // into the channel hands the receiver - on its own
                // goroutine stack - a pointer that dangles the moment the
                // sender's frame is reused. Copy it into a counted block so
                // the channel carries a stable pointer the receiver owns. The
                // block is laid out by the structural meta, as a map entry's
                // is, so it holds its own share of every heap field and the
                // receiver's release of the block gives them back.
                // An `Option` or `Result` element is a two-word carrier, which
                // no 8-byte channel slot holds. It boxes the way a value enum
                // does everywhere else a single word must carry one, so the
                // element word is the address of the carrier.
                // A taken element's copy adopts the fields' shares the
                // sender no longer releases.
                let taken = name == "gos_rt_chan_send_take";
                if let Some(heap_v) = self
                    .maybe_heap_copy_aggregate_moved(arg, taken)
                    .or_else(|| self.maybe_heap_copy_value_enum(arg))
                {
                    let slot = self.entry_alloca("i64");
                    writeln!(self.out, "  store i64 {heap_v}, ptr {slot}").unwrap();
                    let _ = write!(arg_text, "ptr {slot}");
                    continue;
                }
                // Spill the value into a fresh 8-byte stack slot
                // (the channel element width is at most one
                // word in the current runtime ABI) and pass the
                // slot address. The `a_ty` could be ptr / i64 /
                // double / i32 / i1; widen scalars to i64 so the
                // slot's 8 bytes are fully initialised.
                let slot = self.entry_alloca("i64");
                let stored_ty;
                let stored_val;
                if a_ty == "ptr" {
                    stored_ty = "ptr".to_string();
                    stored_val = a_v.clone();
                } else if a_ty == "double" || a_ty == "float" {
                    stored_ty = "double".to_string();
                    stored_val = a_v.clone();
                } else if a_ty.starts_with('i') && a_ty != "i64" {
                    let widened = self.fresh();
                    writeln!(self.out, "  {widened} = zext {a_ty} {a_v} to i64").unwrap();
                    stored_ty = "i64".to_string();
                    stored_val = widened;
                } else {
                    stored_ty = "i64".to_string();
                    stored_val = a_v.clone();
                }
                writeln!(self.out, "  store {stored_ty} {stored_val}, ptr {slot}").unwrap();
                let _ = write!(arg_text, "ptr {slot}");
                continue;
            }
            if let Some(want_ty) = registry_param_llvm.get(i) {
                // Win64: a 2-word `i128` (by-value Result/Option) crosses
                // the `extern "C"` boundary by pointer, not in a register
                // pair - that is how rustc lowers an `i128` parameter on
                // `x86_64-pc-windows`. Spill the value into a 16-byte-aligned
                // slot and pass its address, matching the runtime's ABI. On
                // SysV (Linux/macOS) `i128` is register-passed identically by
                // llc and rustc, so this branch is skipped there.
                if crate::emit::target_is_windows() && want_ty == "i128" {
                    let v = if a_ty == "i128" {
                        a_v.clone()
                    } else {
                        self.coerce_llvm_value(&a_v, &a_ty, "i128")
                    };
                    let fat = self.fat_i128_call_arg(&v);
                    let _ = write!(arg_text, "{fat}");
                    continue;
                }
                if a_ty == "void" || a_ty.is_empty() {
                    let zero = match want_ty.as_str() {
                        "ptr" => "null".to_string(),
                        "double" => "0.0".to_string(),
                        _ => "0".to_string(),
                    };
                    let _ = write!(arg_text, "{want_ty} {zero}");
                    continue;
                }
                if &a_ty != want_ty {
                    let coerced = self.runtime_word_arg(&a_v, &a_ty, want_ty);
                    let _ = write!(arg_text, "{want_ty} {coerced}");
                    continue;
                }
            }
            let _ = write!(arg_text, "{a_ty} {a_v}");
        }
        // Build a `declare` stub matching the call's actual
        // shape so the module header carries a single coherent
        // declaration. The runtime fn's signature is whatever
        // we just emitted at the call site - record it here.
        // Prefer the registry signature when available so two
        // different call sites for the same symbol always agree.
        let mut decl_args = String::new();
        if !registry_param_llvm.is_empty() {
            // Win64: declare i128 (Fat) params as `ptr` so the declaration
            // matches the by-pointer call emitted above (and rustc's ABI).
            decl_args = registry_param_llvm
                .iter()
                .map(|t| {
                    if crate::emit::target_is_windows() && t == "i128" {
                        "ptr".to_string()
                    } else {
                        t.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
        } else {
            for (i, arg) in args.iter().enumerate() {
                if i > 0 {
                    decl_args.push_str(", ");
                }
                let t = self.operand_llvm_ty(arg);
                let t = if t == "void" || t.is_empty() {
                    "i64".to_string()
                } else {
                    t
                };
                let _ = write!(decl_args, "{t}");
            }
        }
        let registry_ret_llvm: Option<String> =
            gossamer_abi::lookup(name).map(|e| e.sig.ret.llvm_ir().to_string());
        // Win64: an `i128` (Fat) return crosses the boundary in a 16-byte
        // vector register, which rustc models as `<16 x i8>`; llc returns a
        // bare `i128` in a GP register pair instead, so the two disagree. We
        // declare + call the runtime symbol as `<16 x i8>` to match rustc,
        // then `bitcast` the result back to the `i128` the rest of the body
        // expects. Skipped on SysV, where bare `i128` already agrees.
        let win_fat_ret = super::misc::needs_win64_fat_ret(
            crate::emit::target_is_windows(),
            registry_ret_llvm.as_deref(),
        );
        // The logical return type the surrounding code consumes (always the
        // registry/MIR type); `decl_ret` below is the *wire* type used for the
        // declaration and call instruction.
        let logical_ret = if let Some(r) = &registry_ret_llvm {
            r.clone()
        } else if dest_ty == "void" || is_unit(self.tcx, self.body.local_ty(dest_local)) {
            "void".to_string()
        } else {
            dest_ty.clone()
        };
        let decl_ret = if win_fat_ret {
            "<16 x i8>".to_string()
        } else {
            logical_ret.clone()
        };
        // Always declare using call-site types so the declaration matches
        // the call instruction LLVM sees. Registry types (via declare_rt)
        // may differ - e.g. gos_rt_result_payload is I64 in the registry
        // but called as ptr in compiled MIR because the payload is a heap
        // pointer reinterpreted as i64 in the C ABI. On x86-64 both share
        // the rax register so the call is correct; the declaration must
        // agree with the call site or opt miscompiles with the wrong type.
        //
        // De-duplicate by function name: if any prior call site already
        // produced a declaration for this symbol, keep that one and
        // skip this insertion. Multiple distinct signatures for the
        // same name make `opt` reject the IR with `invalid
        // redefinition of function`, which then drops the whole module
        // into an LLVM verifier failure. Result/Option constructors with
        // mixed `i64` / `ptr` / `void` payload args are the canonical
        // trigger.
        let needle = format!("@{name}(");
        if !self.runtime_refs.iter().any(|d| d.contains(&needle)) {
            self.runtime_refs
                .insert(format!("declare {decl_ret} @{name}({decl_args})"));
        }
        if decl_ret == "void" {
            writeln!(self.out, "  call void @{name}({arg_text})").unwrap();
            self.release_minted_blob(minted_blob.as_deref());
            // Rvalue-position void call: synthesise a sentinel value
            // matching the destination slot's type. Normally the dest
            // is unit-typed (a no-op store), but the drop pass may assign
            // a free call to a local whose type is the function's return
            // type (e.g. ptr). LLVM 18 rejects `store ptr 0`; use `null`.
            let sentinel = match dest_ty.as_str() {
                "ptr" => "null",
                "double" | "float" => "0.0",
                _ => "0",
            };
            Ok(sentinel.to_string())
        } else {
            let tmp = self.fresh();
            writeln!(self.out, "  {tmp} = call {decl_ret} @{name}({arg_text})").unwrap();
            self.release_minted_blob(minted_blob.as_deref());

            // Win64 Fat return: unwrap the `<16 x i8>` wire value back to the
            // `i128` the rest of the body manipulates.
            let tmp = if win_fat_ret {
                let unwrapped = self.fresh();
                writeln!(self.out, "  {unwrapped} = bitcast <16 x i8> {tmp} to i128").unwrap();
                unwrapped
            } else {
                tmp
            };
            // The declaration is canonical, but the destination
            // slot may expect a different but ABI-compatible
            // shape (e.g. `gos_rt_result_payload` returns `i64`
            // per registry, but the call site stores it into a
            // ptr-typed slot when the payload was a heap pointer
            // reinterpreted as an integer). Coerce so the
            // surrounding store / use is well-typed. Compare against the
            // logical return type, not the `<16 x i8>` wire type.
            if logical_ret != dest_ty && dest_ty != "void" && !dest_ty.is_empty() {
                let coerced = self.coerce_llvm_value(&tmp, &logical_ret, &dest_ty);
                Ok(coerced)
            } else {
                Ok(tmp)
            }
        }
    }

    /// The inline form of a `gos_rt_ffi_get` / `put` family call whose
    /// offset, width, and signedness are constants: the field's address is
    /// the buffer plus the offset, read or written at the field's own width
    /// with no alignment assumed. `None` leaves the call to the runtime.
    pub(crate) fn try_inline_ffi_field(
        &mut self,
        name: &str,
        args: &[Operand],
    ) -> Result<Option<String>, BuildError> {
        let constant = |op: Option<&Operand>| match op {
            Some(Operand::Const(gossamer_mir::ConstValue::Int(n))) => i64::try_from(*n).ok(),
            _ => None,
        };
        let Some(offset) = constant(args.get(1)) else {
            return Ok(None);
        };
        let Some(buffer) = args.first() else {
            return Ok(None);
        };
        let buffer_ty = self.operand_llvm_ty(buffer);
        let buffer = self.lower_operand(buffer)?;
        let base = if buffer_ty == "ptr" {
            buffer
        } else {
            let as_ptr = self.fresh();
            writeln!(self.out, "  {as_ptr} = inttoptr i64 {buffer} to ptr").unwrap();
            as_ptr
        };
        let field = self.fresh();
        writeln!(
            self.out,
            "  {field} = getelementptr i8, ptr {base}, i64 {offset}"
        )
        .unwrap();
        let int_ty = |width: i64| match width {
            1 => Some("i8"),
            2 => Some("i16"),
            4 => Some("i32"),
            8 => Some("i64"),
            _ => None,
        };
        Ok(Some(match name {
            "gos_rt_ffi_get" => {
                let (Some(width), Some(signed)) = (constant(args.get(2)), constant(args.get(3)))
                else {
                    return Ok(None);
                };
                let Some(ty) = int_ty(width) else {
                    return Ok(None);
                };
                let raw = self.fresh();
                writeln!(self.out, "  {raw} = load {ty}, ptr {field}, align 1").unwrap();
                if ty == "i64" {
                    raw
                } else {
                    let wide = self.fresh();
                    let extend = if signed != 0 { "sext" } else { "zext" };
                    writeln!(self.out, "  {wide} = {extend} {ty} {raw} to i64").unwrap();
                    wide
                }
            }
            "gos_rt_ffi_put" => {
                let Some(width) = constant(args.get(2)) else {
                    return Ok(None);
                };
                let Some(ty) = int_ty(width) else {
                    return Ok(None);
                };
                let Some(bits) = args.get(3) else {
                    return Ok(None);
                };
                let bits = self.lower_operand(bits)?;
                let narrow = if ty == "i64" {
                    bits
                } else {
                    let narrow = self.fresh();
                    writeln!(self.out, "  {narrow} = trunc i64 {bits} to {ty}").unwrap();
                    narrow
                };
                writeln!(self.out, "  store {ty} {narrow}, ptr {field}, align 1").unwrap();
                "0".to_string()
            }
            "gos_rt_ffi_get_f64" => {
                let value = self.fresh();
                writeln!(self.out, "  {value} = load double, ptr {field}, align 1").unwrap();
                value
            }
            "gos_rt_ffi_get_f32" => {
                let narrow = self.fresh();
                let value = self.fresh();
                writeln!(self.out, "  {narrow} = load float, ptr {field}, align 1").unwrap();
                writeln!(self.out, "  {value} = fpext float {narrow} to double").unwrap();
                value
            }
            "gos_rt_ffi_put_f64" | "gos_rt_ffi_put_f32" => {
                let Some(value) = args.get(2) else {
                    return Ok(None);
                };
                let value = self.lower_operand(value)?;
                if name == "gos_rt_ffi_put_f64" {
                    writeln!(self.out, "  store double {value}, ptr {field}, align 1").unwrap();
                } else {
                    let narrow = self.fresh();
                    writeln!(self.out, "  {narrow} = fptrunc double {value} to float").unwrap();
                    writeln!(self.out, "  store float {narrow}, ptr {field}, align 1").unwrap();
                }
                "0".to_string()
            }
            _ => return Ok(None),
        }))
    }

    /// The inline form of a `gos_rt_ffi_load_*` / `store_*` call whose C
    /// class is a constant, as `ffi::read` and `ffi::write` of a scalar
    /// lower: a load or store at the address at the class's width, matching
    /// the runtime's `class_shape`. `None` leaves the call to the runtime.
    /// `gos_rt_ffi_zero` over a constant length, as an aggregate `ffi::write`
    /// lowers it: a `memset` that LLVM narrows to the bytes the field stores
    /// after it leave unwritten. `false` leaves the call to the runtime.
    pub(crate) fn try_inline_ffi_zero(&mut self, args: &[Operand]) -> Result<bool, BuildError> {
        let [address, Operand::Const(ConstValue::Int(len))] = args else {
            return Ok(false);
        };
        let Ok(len) = u64::try_from(*len) else {
            return Ok(false);
        };
        if len == 0 {
            return Ok(true);
        }
        let address_ty = self.operand_llvm_ty(address);
        let address = self.lower_operand(address)?;
        let base = if address_ty == "ptr" {
            address
        } else {
            let as_ptr = self.fresh();
            writeln!(self.out, "  {as_ptr} = inttoptr i64 {address} to ptr").unwrap();
            as_ptr
        };
        writeln!(
            self.out,
            "  call void @llvm.memset.p0.i64(ptr {base}, i8 0, i64 {len}, i1 false)"
        )
        .unwrap();
        Ok(true)
    }

    pub(crate) fn try_inline_ffi_scalar(
        &mut self,
        name: &str,
        args: &[Operand],
    ) -> Result<Option<String>, BuildError> {
        let Some(Operand::Const(gossamer_mir::ConstValue::Int(class))) = args.get(1) else {
            return Ok(None);
        };
        let class = u8::try_from(*class).map(char::from).unwrap_or('\0');
        // (LLVM type, sign-extends, a bool normalised to 0 or 1)
        let (ty, signed, boolean) = match (name, class) {
            ("gos_rt_ffi_load_float" | "gos_rt_ffi_store_float", 'f') => ("float", false, false),
            ("gos_rt_ffi_load_float" | "gos_rt_ffi_store_float", 'd') => ("double", false, false),
            ("gos_rt_ffi_load_float" | "gos_rt_ffi_store_float", _) => return Ok(None),
            (_, 'c') => ("i8", true, false),
            (_, 'h') => ("i16", true, false),
            (_, 'H') => ("i16", false, false),
            (_, 'i') => ("i32", true, false),
            (_, 'I') => ("i32", false, false),
            (_, 'l' | 'L') => ("i64", false, false),
            (_, 'B') => ("i8", false, true),
            _ => ("i8", false, false),
        };
        let value_ty = match name {
            "gos_rt_ffi_store_int" => Some("i64"),
            "gos_rt_ffi_store_float" => Some("double"),
            _ => None,
        };
        if let Some(expected) = value_ty
            && args
                .get(2)
                .map(|value| self.operand_llvm_ty(value))
                .as_deref()
                != Some(expected)
        {
            return Ok(None);
        }
        let Some(addr) = args.first() else {
            return Ok(None);
        };
        let addr_ty = self.operand_llvm_ty(addr);
        let addr = self.lower_operand(addr)?;
        let ptr = if addr_ty == "ptr" {
            addr
        } else {
            let as_ptr = self.fresh();
            writeln!(self.out, "  {as_ptr} = inttoptr i64 {addr} to ptr").unwrap();
            as_ptr
        };
        Ok(Some(match name {
            "gos_rt_ffi_load_int" => {
                let raw = self.fresh();
                writeln!(self.out, "  {raw} = load {ty}, ptr {ptr}, align 1").unwrap();
                if boolean {
                    let set = self.fresh();
                    let wide = self.fresh();
                    writeln!(self.out, "  {set} = icmp ne i8 {raw}, 0").unwrap();
                    writeln!(self.out, "  {wide} = zext i1 {set} to i64").unwrap();
                    wide
                } else if ty == "i64" {
                    raw
                } else {
                    let wide = self.fresh();
                    let extend = if signed { "sext" } else { "zext" };
                    writeln!(self.out, "  {wide} = {extend} {ty} {raw} to i64").unwrap();
                    wide
                }
            }
            "gos_rt_ffi_load_float" => {
                let raw = self.fresh();
                writeln!(self.out, "  {raw} = load {ty}, ptr {ptr}, align 1").unwrap();
                if ty == "double" {
                    raw
                } else {
                    let wide = self.fresh();
                    writeln!(self.out, "  {wide} = fpext float {raw} to double").unwrap();
                    wide
                }
            }
            "gos_rt_ffi_store_int" => {
                let Some(value) = args.get(2) else {
                    return Ok(None);
                };
                let value = self.lower_operand(value)?;
                let narrow = if ty == "i64" {
                    value
                } else {
                    let narrow = self.fresh();
                    writeln!(self.out, "  {narrow} = trunc i64 {value} to {ty}").unwrap();
                    narrow
                };
                writeln!(self.out, "  store {ty} {narrow}, ptr {ptr}, align 1").unwrap();
                "0".to_string()
            }
            "gos_rt_ffi_store_float" => {
                let Some(value) = args.get(2) else {
                    return Ok(None);
                };
                let value = self.lower_operand(value)?;
                let narrow = if ty == "double" {
                    value
                } else {
                    let narrow = self.fresh();
                    writeln!(self.out, "  {narrow} = fptrunc double {value} to float").unwrap();
                    narrow
                };
                writeln!(self.out, "  store {ty} {narrow}, ptr {ptr}, align 1").unwrap();
                "0".to_string()
            }
            _ => return Ok(None),
        }))
    }

    pub(crate) fn lower_call_intrinsic(
        &mut self,
        name: &str,
        args: &[Operand],
        dest_local: Local,
    ) -> Result<String, BuildError> {
        let Some(intrinsic) = RawIntrinsic::from_name(name) else {
            return Err(BuildError::InternalLoweringBug(
                "unknown CallIntrinsic name",
            ));
        };
        if !intrinsic.arity_for_name(name).accepts(args.len()) {
            return Err(BuildError::InternalLoweringBug(
                "CallIntrinsic arity mismatch",
            ));
        }
        let dest_ty = render_ty(self.tcx, self.body.local_ty(dest_local));
        if let Some(inlined) =
            self.try_inline_result_carrier(name, args, &dest_ty, self.body.local_ty(dest_local))?
        {
            return Ok(inlined);
        }
        let llvm_intrinsic = match intrinsic {
            RawIntrinsic::F64Math(math) => {
                // `abs` is shared by the integer and floating-point method
                // surfaces. MIR can retain the `f64.abs` spelling for an
                // integer call while its typed destination is i64. Only a
                // double result can use LLVM's `fabs` intrinsic; routing an
                // integer receiver through it produces malformed IR
                // (`call i64 @llvm.fabs.f64(double i64)`).
                if math == gossamer_mir::F64MathIntrinsic::Abs
                    && render_ty(self.tcx, self.body.local_ty(dest_local)) != "double"
                {
                    let raw = self.lower_operand(&args[0])?;
                    let ty = self.operand_llvm_ty(&args[0]);
                    let word = self.coerce_llvm_value(&raw, &ty, "i64");
                    let abs = self.inline_saturating_abs_i64(&word);
                    return Ok(self.coerce_llvm_value(&abs, "i64", &dest_ty));
                }
                math.llvm_name()
            }
            // Inline `buf.set_byte(i, x)` as a branchless bounds-guarded store
            // instead of a runtime call. `GosU8Vec` is `{ i64 len, ptr data }`;
            // an out-of-range / null access redirects to a scratch byte, which
            // reproduces `gos_rt_heap_u8_set`'s no-op-on-OOB semantics without
            // the per-byte call overhead (fasta's hot inner loop).
            // The check every Vec write path makes: a flag test, and for a
            // buffer of its own one load of the count of vectors holding it,
            // inline; only a buffer copies share calls the runtime.
            RawIntrinsic::Runtime if name == "gos_rt_vec_unshare" => {
                let v = self.lower_operand(&args[0])?;
                self.emit_vec_unshare_inline(&v);
                return Ok(match dest_ty.as_str() {
                    "ptr" => "null",
                    "double" | "float" => "0.0",
                    _ => "0",
                }
                .to_string());
            }
            RawIntrinsic::Runtime if name == "gos_rt_vec_settle_narrow" => {
                let const_arg = |op: &Operand| match op {
                    Operand::Const(gossamer_mir::ConstValue::Int(n)) => i64::try_from(*n).ok(),
                    _ => None,
                };
                let (Some(width), Some(kind)) = (const_arg(&args[1]), const_arg(&args[2])) else {
                    return Err(BuildError::InternalLoweringBug(
                        "gos_rt_vec_settle_narrow takes a constant width and kind",
                    ));
                };
                let v = self.lower_operand(&args[0])?;
                self.emit_vec_settle_narrow_inline(&v, width, kind);
                return Ok(match dest_ty.as_str() {
                    "ptr" => "null",
                    "double" | "float" => "0.0",
                    _ => "0",
                }
                .to_string());
            }
            RawIntrinsic::Runtime if name == "gos_rt_heap_u8_set" => {
                let v = self.lower_operand(&args[0])?;
                let idx = self.lower_operand(&args[1])?;
                let val = self.lower_operand(&args[2])?;
                self.emit_heap_u8_set_branchless(&v, &idx, &val);
                return Ok(match dest_ty.as_str() {
                    "ptr" => "null",
                    "double" | "float" => "0.0",
                    _ => "0",
                }
                .to_string());
            }
            // A C field read or written at a constant offset, as `ffi::read`,
            // `ffi::write`, and struct arguments lower: an inline load or
            // store instead of a runtime call per field.
            RawIntrinsic::Runtime
                if matches!(
                    name,
                    "gos_rt_ffi_get"
                        | "gos_rt_ffi_put"
                        | "gos_rt_ffi_get_f32"
                        | "gos_rt_ffi_get_f64"
                        | "gos_rt_ffi_put_f32"
                        | "gos_rt_ffi_put_f64"
                ) =>
            {
                if let Some(inlined) = self.try_inline_ffi_field(name, args)? {
                    return Ok(inlined);
                }
                return self.lower_runtime_call_intrinsic(name, args, dest_local);
            }
            RawIntrinsic::Runtime
                if matches!(
                    name,
                    "gos_rt_ffi_load_int"
                        | "gos_rt_ffi_load_float"
                        | "gos_rt_ffi_store_int"
                        | "gos_rt_ffi_store_float"
                ) =>
            {
                if let Some(inlined) = self.try_inline_ffi_scalar(name, args)? {
                    return Ok(inlined);
                }
                return self.lower_runtime_call_intrinsic(name, args, dest_local);
            }
            RawIntrinsic::Foreign => return self.lower_foreign_call(name, args, dest_local),
            RawIntrinsic::ForeignCallback => return self.lower_foreign_callback(name, dest_local),
            RawIntrinsic::ForeignStatic => return self.lower_foreign_static(name, dest_local),
            RawIntrinsic::Runtime => {
                // Generic runtime-call intrinsic: emit a regular
                // call against the named runtime symbol. Mirrors
                // how the Cranelift backend's `lower_intrinsic_call`
                // falls through to a named-call dispatch when the
                // intrinsic isn't a recognised inline shape.
                return self.lower_runtime_call_intrinsic(name, args, dest_local);
            }
            RawIntrinsic::EnumLoad
            | RawIntrinsic::EnumSlotPtr
            | RawIntrinsic::EnumInitAggr
            | RawIntrinsic::EnumWordAddr
            | RawIntrinsic::EnumTag
            | RawIntrinsic::EnumDiscTag
            | RawIntrinsic::EnumUntag
            | RawIntrinsic::EnumDisc
            | RawIntrinsic::EnumSetDisc
            | RawIntrinsic::Load
            | RawIntrinsic::Store
            | RawIntrinsic::StoreI128
            | RawIntrinsic::Alloc
            | RawIntrinsic::RcAlloc
            | RawIntrinsic::RcAllocTagged
            | RawIntrinsic::RcAllocReuse
            | RawIntrinsic::EnumStructEq
            | RawIntrinsic::MapEnumKey
            | RawIntrinsic::FnAddr
            | RawIntrinsic::WeakOptPayload
            | RawIntrinsic::UnwindProbe
            | RawIntrinsic::JitUnsupportedUserIterator => {
                return Err(BuildError::InternalLoweringBug(
                    "raw pointer intrinsic reached rvalue lowering",
                ));
            }
        };
        // Ensure a `declare` for this intrinsic lands in the
        // module header.
        self.runtime_refs
            .insert(format!("declare double @{llvm_intrinsic}(double)"));
        let arg_v = self.lower_operand(&args[0])?;
        let arg_llvm = self.operand_llvm_ty(&args[0]);
        // An integer argument computes in floating point, the way
        // `3.sqrt()` reads: widen it rather than reinterpret it.
        let arg_v = if arg_llvm.starts_with('i') {
            let d = self.fresh();
            writeln!(self.out, "  {d} = sitofp {arg_llvm} {arg_v} to double").unwrap();
            d
        } else {
            arg_v
        };
        let dest_llvm = dest_ty;
        let tmp = self.fresh();
        writeln!(
            self.out,
            "  {tmp} = call {dest_llvm} @{llvm_intrinsic}(double {arg_v})"
        )
        .unwrap();
        Ok(tmp)
    }
}

/// A static's native symbol as LLVM spells it, quoted: a module path may
/// hold characters a bare LLVM name cannot.
pub(crate) fn quoted_static(sref: &gossamer_mir::StaticRef) -> String {
    format!("\"{}\"", sref.link_name)
}
