//! Compiling calls to functions, constructors, and described builtins, with `&mut` argument writeback.

use super::*;

impl<'tcx> FnBuilder<'tcx> {
    pub(crate) fn compile_call_ex(
        &mut self,
        callee: &HirExpr,
        args: &[HirExpr],
        result_ty: Ty,
    ) -> RuntimeResult<Reg> {
        if let Some(renamed) = self.field_rendering_of(callee, args) {
            return self.compile_call_ex(&renamed, args, result_ty);
        }
        // The release of a binding its block or arm answers: the register
        // holds the answered value, so it stays as it is.
        if let HirExprKind::Path { segments, .. } = &callee.kind
            && let [only] = segments.as_slice()
            && only.name == "__gos_release_answered"
        {
            return Ok(self.load_unit());
        }
        // A scope-bound binding's release empties its register, which gives
        // back the binding's share there, as the compiled tiers do.
        if let HirExprKind::Path { segments, .. } = &callee.kind
            && let [only] = segments.as_slice()
            && only.name == "__gos_release_binding"
            && let [arg] = args
            && let HirExprKind::Path {
                segments: names, ..
            } = &arg.kind
            && let [name] = names.as_slice()
            && let Some(typed) = self.lookup_local(&name.name)
        {
            // A capture cell's home is the cell the closures share: they keep
            // it, so the scope's release leaves it in place.
            if typed.kind == RegKind::Value
                && !self.reference_alias_regs.contains(&typed.reg)
                && self.capture_cell_for_local(typed).is_none()
            {
                self.emit(Op::ClearRegs {
                    start: typed.reg,
                    count: 1,
                });
            }
            return Ok(self.load_unit());
        }
        if let Some(reg) = self.try_compile_described_call(callee, args)? {
            return Ok(reg);
        }
        // Qualified Vec mutators use the same in-place contract as method
        // calls. Compile the referenced place directly so the legacy
        // Result-returning builtins cannot leak through this Rust-style API.
        if let HirExprKind::Path { segments, .. } = &callee.kind
            && segments.len() >= 2
            && let Some(method) = segments.last()
            && let Some(owner) = segments.get(segments.len() - 2)
            && owner.name == "Vec"
            && matches!(
                (method.name.as_str(), args.len()),
                ("insert", 3) | ("remove", 2)
            )
        {
            let place = peel_ref_wrappers_expr(&args[0]);
            let receiver = self.compile_expr(place)?;
            let index = self.compile_expr(&args[1])?;
            if method.name == "insert" {
                let value = self.compile_expr(&args[2])?;
                let value = self.stored_value_reg(&args[2], value);
                let dst = self.alloc_reg();
                self.emit(Op::VecInsert {
                    dst,
                    receiver,
                    index,
                    value,
                });
                self.compile_place_store(place, receiver)?;
                return Ok(dst);
            }
            let dst = self.alloc_reg();
            self.emit(Op::VecRemoveAt {
                dst,
                receiver,
                index,
            });
            self.compile_place_store(place, receiver)?;
            return Ok(dst);
        }
        // Rust UFCS syntax is semantically the same call as method syntax.
        // Route supported built-in mutators through the method compiler so
        // its receiver writeback and public return contract are identical.
        if let HirExprKind::Path { segments, .. } = &callee.kind
            && segments.len() >= 2
            && let Some(method) = segments.last()
            && let Some(owner) = segments.get(segments.len() - 2)
            && matches!(owner.name.as_str(), "String" | "Vec")
            && matches!(
                method.name.as_str(),
                "push"
                    | "push_str"
                    | "push_char"
                    | "push_byte"
                    | "clear"
                    | "truncate"
                    | "sort"
                    | "sort_by"
                    | "sort_by_key"
                    | "reverse"
                    | "swap"
                    | "fill"
                    | "insert"
                    | "remove"
            )
            && let Some((receiver, method_args)) = args.split_first()
        {
            return self.compile_method_call(
                peel_ref_wrappers_expr(receiver),
                method,
                method_args,
                None,
                None,
            );
        }
        // Qualified `Map` / `Set` mutators carry the same implicit
        // mutable-receiver contract as their method-call form (enforced by
        // the type checker's `check_mutating_qualified_call`), so route
        // them through the method compiler too. Left to the generic
        // by-value argument path below, the receiver would go through
        // `Op::CloneMapLike` - the independent-copy semantics an ordinary
        // function parameter needs - and every mutation would land on a
        // throwaway clone instead of the caller's binding.
        if let HirExprKind::Path { segments, .. } = &callee.kind
            && segments.len() >= 2
            && let Some(method) = segments.last()
            && let Some(owner) = segments.get(segments.len() - 2)
            && matches!(owner.name.as_str(), "Map" | "Set" | "BTreeSet")
            && matches!(
                method.name.as_str(),
                "insert"
                    | "remove"
                    | "clear"
                    | "inc"
                    | "inc_at"
                    | "inc_batch"
                    | "or_insert"
                    | "pop"
            )
            && let Some((receiver, method_args)) = args.split_first()
        {
            return self.compile_method_call(
                peel_ref_wrappers_expr(receiver),
                method,
                method_args,
                None,
                None,
            );
        }
        // A payload-less enum constructor is already represented by its
        // immutable global sentinel. Its HIR callee has the enum value type,
        // unlike a zero-argument function returning that enum, whose callee
        // has a function type. Return the loaded sentinel directly and avoid
        // generic call dispatch on every leaf construction.
        if args.is_empty()
            && let Some(TyKind::Adt { def, .. }) = self.tcx.kind(callee.ty)
            && let HirExprKind::Path { segments, .. } = &callee.kind
            && let Some(variant_name) = segments.last()
            && self
                .tcx
                .enum_variant_names(*def)
                .is_some_and(|variants| variants.iter().any(|name| name == &variant_name.name))
        {
            return self.compile_expr(callee);
        }
        if let Some(reg) = self.try_compile_variant_constructor(callee, args)? {
            return Ok(reg);
        }
        if let Some(reg) = self.try_compile_struct_variant(callee, args, result_ty)? {
            return Ok(reg);
        }
        if let Some(reg) = self.try_compile_struct2_i64(callee, args, result_ty)? {
            return Ok(reg);
        }
        // Typed-IntMap construction fast path: when the callee is
        // `HashMap::new` and the result type is `HashMap<i64, i64>`,
        // emit a dedicated `Op::BuildIntMap` so the receiver lands
        // as `Value::IntMap` and downstream typed ops fire.
        if args.len() <= 1 {
            if let HirExprKind::Path { segments, .. } = &callee.kind {
                let segs: Vec<&str> = segments.iter().map(|s| s.name.as_str()).collect();
                // `BTreeMap` resolves to `TyKind::HashMap` and shares the map
                // runtime, so an i64-keyed `BTreeMap::new` lands as a typed
                // `IntMap` / `StrIntMap` exactly like `HashMap::new`. IntMap
                // iteration is key-sorted, matching BTreeMap's ordering.
                let is_map_new = args.is_empty()
                    && matches!(
                        segs.as_slice(),
                        ["Map" | "BTreeMap", "new"] | ["collections", "Map" | "BTreeMap", "new"]
                    );
                let is_empty_map_from = args.len() == 1
                    && matches!(self.tcx.kind(args[0].ty), Some(TyKind::Unit))
                    && matches!(
                        segs.as_slice(),
                        ["Map" | "BTreeMap", "from"] | ["collections", "Map" | "BTreeMap", "from"]
                    );
                let is_map_from = args.len() == 1
                    && matches!(
                        segs.as_slice(),
                        ["Map" | "BTreeMap", "from"] | ["collections", "Map" | "BTreeMap", "from"]
                    );
                if let ["BTreeSet", "new" | "from"] | ["collections", "BTreeSet", "new" | "from"] =
                    segs.as_slice()
                    && let Some(key) = self.btree_key_ty(result_ty)
                {
                    let mut operands = vec![self.load_key_order(key)];
                    for arg in args {
                        operands.push(self.compile_expr(arg)?);
                    }
                    return self.emit_global_call("__btree_set_new", &operands);
                }
                if (is_map_new || is_map_from)
                    && let Some(key) = self.btree_key_ty(result_ty)
                {
                    let mut operands = vec![self.load_key_order(key)];
                    if is_map_from && !is_empty_map_from {
                        operands.push(self.compile_expr(&args[0])?);
                    }
                    return self.emit_global_call("__btree_map_new", &operands);
                }
                if (is_map_new || is_empty_map_from) && self.is_int_map_ty(result_ty) {
                    let dst = self.alloc_reg();
                    self.emit(Op::BuildIntMap { dst_v: dst });
                    return Ok(dst);
                }
                if (is_map_new || is_empty_map_from) && self.is_str_int_map_ty(result_ty) {
                    let dst = self.alloc_reg();
                    self.emit(Op::BuildStrIntMap { dst_v: dst });
                    return Ok(dst);
                }
                let is_map_with_capacity = args.len() == 1
                    && matches!(
                        segs.as_slice(),
                        ["Map", "with_capacity"] | ["collections", "Map", "with_capacity"]
                    );
                if is_map_with_capacity
                    && (self.is_int_map_ty(result_ty) || self.is_str_int_map_ty(result_ty))
                {
                    let capacity = self.compile_expr_ex(&args[0])?;
                    let capacity_i = self.as_i64(capacity);
                    let dst = self.alloc_reg();
                    if self.is_int_map_ty(result_ty) {
                        self.emit(Op::BuildIntMapWithCapacity {
                            dst_v: dst,
                            capacity_i,
                        });
                    } else {
                        self.emit(Op::BuildStrIntMapWithCapacity {
                            dst_v: dst,
                            capacity_i,
                        });
                    }
                    return Ok(dst);
                }
                // `{1: 0, 2: 5}` (an int-keyed, int-valued map literal)
                // desugars to `Map::from([(1, 0), (2, 5)])`, an
                // explicit-entry-list array argument rather than the
                // empty/unit form above. Without this arm the call fell
                // through to the generic `Map::from` builtin, which builds
                // a boxed `Value::Map` - but `is_int_map_ty(result_ty)`
                // still reports this binding as the typed shape, so a later
                // `.insert()` / `.len()` / `.contains_key()` / `.get_or()`
                // emits the dedicated `IntMap*` op, which requires
                // `Value::IntMap` and errors "receiver lost typed
                // invariant" against the mismatched boxed map. Build the
                // typed map directly and unroll the (compile-time-known)
                // entry count into individual typed inserts instead, the
                // same representation `Map::new()` + `.insert()` produces.
                if args.len() == 1
                    && matches!(
                        segs.as_slice(),
                        ["Map" | "BTreeMap", "from"] | ["collections", "Map" | "BTreeMap", "from"]
                    )
                    && let HirExprKind::Array(gossamer_hir::HirArrayExpr::List(entries)) =
                        &args[0].kind
                    && entries.iter().all(
                        |entry| matches!(&entry.kind, HirExprKind::Tuple(pair) if pair.len() == 2),
                    )
                {
                    if self.is_int_map_ty(result_ty) {
                        let dst = self.alloc_reg();
                        self.emit(Op::BuildIntMap { dst_v: dst });
                        for entry in entries {
                            let HirExprKind::Tuple(pair) = &entry.kind else {
                                unreachable!("filtered to 2-element tuples above")
                            };
                            let key_tr = self.compile_expr_ex(&pair[0])?;
                            let key_i = self.as_i64(key_tr);
                            let val_tr = self.compile_expr_ex(&pair[1])?;
                            let value_i = self.as_i64(val_tr);
                            let insert_dst = self.alloc_reg();
                            self.emit(Op::IntMapInsert {
                                dst_v: insert_dst,
                                map_reg: dst,
                                key_i,
                                value_i,
                            });
                        }
                        return Ok(dst);
                    }
                }
            }
        }
        if Self::callee_is_concat(callee)
            && args.len() == 2
            && matches!(self.tcx.kind(args[0].ty), Some(TyKind::String))
            && let HirExprKind::Call {
                callee: pad_callee,
                args: pad_args,
            } = &args[1].kind
            && let HirExprKind::Path {
                segments: pad_segments,
                ..
            } = &pad_callee.kind
            && pad_segments
                .last()
                .is_some_and(|segment| segment.name == "__fmt_pad")
            && pad_args.len() == 4
            && let HirExprKind::Call {
                callee: rendered_callee,
                args: rendered_args,
            } = &pad_args[0].kind
            && Self::callee_is_concat(rendered_callee)
            && rendered_args.len() == 1
            && matches!(self.tcx.kind(rendered_args[0].ty), Some(TyKind::Int(it)) if !it.is_wide())
            && !self.expr_has_uint_display_provenance(&rendered_args[0])
        {
            let prefix = self.compile_expr(&args[0])?;
            let value = self.compile_expr(&rendered_args[0])?;
            let width = self.compile_expr(&pad_args[1])?;
            let fill = self.compile_expr(&pad_args[2])?;
            let align = self.compile_expr(&pad_args[3])?;
            let dst = self.alloc_reg();
            let idx = u16::try_from(self.wide_ops.len()).map_err(|_| {
                RuntimeError::Panic("too many wide bytecode operations".to_string())
            })?;
            self.wide_ops
                .push(crate::bytecode::WideOp::StrConcatPadI64 {
                    dst,
                    prefix,
                    value,
                    width,
                    fill,
                    align,
                });
            self.emit(Op::Wide { idx });
            return Ok(dst);
        }
        if Self::callee_is_concat(callee)
            && args.len() == 2
            && matches!(self.tcx.kind(args[0].ty), Some(TyKind::String))
            && matches!(self.tcx.kind(args[1].ty), Some(TyKind::Int(it)) if !it.is_wide())
            && !self.expr_has_uint_display_provenance(&args[1])
        {
            let prefix = self.compile_expr(&args[0])?;
            let value = self.compile_expr_ex(&args[1])?;
            let value_i = self.as_i64(value);
            let dst = self.alloc_reg();
            self.emit(Op::StrConcatI64 {
                dst,
                prefix,
                value_i,
            });
            return Ok(dst);
        }
        let direct_global_idx = if let HirExprKind::Path { segments, def } = &callee.kind {
            let local = segments.len() == 1 && self.lookup_local(&segments[0].name).is_some();
            let module_const = def.is_some_and(|def| self.module_consts.contains_key(def));
            if local || module_const {
                None
            } else {
                let stripped = strip_module_relative(segments);
                let mut name = stripped
                    .iter()
                    .map(|segment| segment.name.as_str())
                    .collect::<Vec<_>>()
                    .join("::");
                // A wait given as a `time::Duration` counts nanoseconds.
                let duration_arg = |i: usize| {
                    args.get(i).is_some_and(|a| {
                        matches!(self.tcx.kind(self.static_ty(a)), Some(TyKind::Duration))
                    })
                };
                if def.is_none() && name == "time::sleep" && duration_arg(0) {
                    name = "time::__sleep_ns".to_string();
                } else if def.is_none() && name == "time::sleep_ctx" && duration_arg(1) {
                    name = "time::__sleep_ns_ctx".to_string();
                }
                Some(self.global_idx(&name))
            }
        } else {
            None
        };
        let callee_reg = if direct_global_idx.is_none() {
            Some(self.compile_expr(callee)?)
        } else {
            None
        };
        let argc = u16::try_from(args.len()).map_err(|_| RuntimeError::Arity {
            expected: u16::MAX as usize,
            found: args.len(),
        })?;
        // Reserve `argc` contiguous Value-register slots for the call's
        // argument vector before compiling any arg expression. Without
        // this, an arg whose `compile_expr` allocates a fresh register
        // (e.g. a literal or call result) lands inside the not-yet-
        // populated args region, and the subsequent `Move dst=slot
        // src=arg_reg` clobbers earlier args before they reach the
        // callee.
        let args_start = self.next_reg;
        self.next_reg = self
            .next_reg
            .checked_add(argc)
            .expect("register overflow reserving call args");
        // `&mut Vec<T>` / `&mut [T]` / `&mut <scalar>` arguments ride the
        // write-back cell protocol: wrap the current value in a cell, pass
        // the cell (the callee unwraps it via `mut_ref_params`), and read
        // the callee's final value back after the call. A `&mut <local
        // Vec>` writes straight back into the local's register
        // (`cell_takes`); a non-local place (`&mut arr[i]`, `&mut
        // obj.field`, `&mut <scalar local>`) takes the cell's inner into a
        // temp and re-stores it through the place (`place_takes`).
        // Renderer calls need unsigned-64 arguments boxed as `Value::Uint` so
        // values above `i64::MAX` render as large positive decimals. This
        // mirrors the compiled tiers' printer choice from declared type and
        // MIR cast provenance.
        let render_call = Self::callee_renders_args(callee);
        let encodes_json = Self::callee_encodes_json(callee);
        let unsigned_leaves_call = render_call || encodes_json;
        // A `{v:.N}` precision writes an integer's digits, so a `u64` there
        // reads as unsigned as it does when rendered; nothing else changes.
        let precision_call = Self::callee_is_named(callee, "__fmt_prec");
        // `__debug` is the `{:?}` channel and answers through `impl Debug`;
        // every other rendering callee is `{}` and answers through
        // `impl Display`.
        let render_method = if Self::callee_is_debug(callee) {
            "fmt"
        } else {
            "to_string"
        };
        let callee_param_tys = self.callee_param_tys(callee);
        // A program function, or a callable value, takes a captured binding's
        // place for a `&mut` parameter; a std function named directly takes a
        // write-back cell.
        let mut takes = CallTakes {
            cell_args: callee_param_tys.is_some() || direct_global_idx.is_none(),
            ..CallTakes::default()
        };
        let pending = self.lower_args(
            args,
            !unsigned_leaves_call,
            callee_param_tys.as_deref(),
            &mut takes,
            |this, _, arg| {
                if render_call && let Some(reg) = this.compile_user_rendering(arg, render_method)? {
                    return Ok(reg);
                }
                if (unsigned_leaves_call && this.expr_has_uint_display_provenance(arg))
                    || (precision_call && this.is_unsigned64_ty(this.static_ty(arg)))
                {
                    let tr = this.compile_expr_ex(arg)?;
                    let src_i = this.as_i64(tr);
                    let dst_v = this.alloc_reg();
                    this.emit(Op::I64ToUint { dst_v, src_i });
                    return Ok(dst_v);
                }
                if unsigned_leaves_call
                    && let Some(desc) = if encodes_json {
                        crate::value::json_descriptor(this.tcx, this.static_ty(arg))
                    } else {
                        this.uint_leaves_desc(this.static_ty(arg))
                    }
                {
                    // An integer the type declared `u64` / `usize` reads as
                    // unsigned wherever it sits, exactly as the compiled tiers'
                    // element, payload, and slot tags render it.
                    let src = this.compile_expr(arg)?;
                    let dst = this.alloc_reg();
                    let desc_idx = this.const_idx(
                        ConstKey::String(desc.clone()),
                        Value::String(desc.as_str().into()),
                    );
                    this.emit(Op::UintLeaves { dst, src, desc_idx });
                    return Ok(dst);
                }
                this.compile_expr(arg)
            },
        )?;
        let mut arg_regs = self.finish_args(args, pending, &mut takes)?;
        // An exclusive-access mark and its check name a binding. A binding a
        // closure captures lives in a box the closure shares (`__cell_x[0]`),
        // and the box's capture cell is what every write keeps, while the
        // vector it holds is replaced by a copy at a write that finds it shared.
        let mut named_cell = false;
        if (Self::callee_is_named(callee, "__gos_vec_excl_begin")
            || Self::callee_is_named(callee, "__gos_vec_excl_check"))
            && let Some(first) = arg_regs.first_mut()
            && let Some(cell) = args.first().and_then(|arg| self.binding_cell(arg))
        {
            *first = cell;
            named_cell = true;
        }
        for (i, arg_reg) in arg_regs.iter().enumerate() {
            let slot = args_start
                .checked_add(u16::try_from(i).unwrap())
                .expect("register overflow");
            // The cell stays the binding's: the call takes a second handle on it.
            if named_cell && i == 0 {
                self.emit(Op::Move {
                    dst: slot,
                    src: *arg_reg,
                });
                continue;
            }
            // Move-on-last-use: when the argument is a consumable local
            // whose home register we are reading directly, or a fresh
            // result nothing else reads, hand the value over instead of
            // cloning so the callee receives unique ownership and the
            // caller's input frees as it is consumed.
            let consume = self.arg_reg_consumable(&args[i], *arg_reg);
            if consume {
                self.emit(Op::MoveConsume {
                    dst: slot,
                    src: *arg_reg,
                });
            } else if
            // A binding, a field, or an element names storage the caller
            // keeps, and a container or a struct carrying one shares that
            // storage through a plain register copy, so the callee's value
            // takes a clone - which is what the compiled tiers give an
            // aggregate argument through their struct-copy retain.
            self.value_needs_table_copy(&args[i])
                // A callee that only reads the container, and lets nothing
                // derived from it outlive the call, sees the caller's storage:
                // copying it would be unobservable, and its cost is the
                // container's size on every call.
                && !self.callee_only_reads_param(callee, i)
                // A reference is an alias by construction: forwarding an
                // existing `&mut Map` / `&mut Set` parameter must reach the
                // callee as the same container, or the callee's `insert` /
                // `pop` lands on a copy and the caller sees nothing.
                && !matches!(self.tcx.kind(args[i].ty), Some(TyKind::Ref { .. }))
            {
                // A `Map` / `Set` local passed by value must reach the callee
                // as an independent value, not an `Arc<Mutex<_>>` alias the
                // callee could mutate out from under the caller - see
                // `Op::CloneMapLike`.
                self.emit_own_copy(&args[i], slot, *arg_reg);
            } else {
                self.emit(Op::Move {
                    dst: slot,
                    src: *arg_reg,
                });
            }
        }
        let dst = self.alloc_reg();
        let cache_idx = self.alloc_cache_idx();
        // A `flag::Cell` handle is a `Value::Struct("__Cell")`; a
        // primitive-scalar argument can never be one, so a call whose
        // every argument is scalar-typed needs no per-argument
        // auto-deref check.
        let may_have_cells = !args.iter().all(|a| {
            matches!(
                self.tcx.kind(a.ty),
                Some(TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char)
            )
        });
        let call = if let Some(global_idx) = direct_global_idx {
            self.emit(Op::CallGlobal {
                dst,
                global_idx,
                args: args_start,
                argc,
                cache_idx,
                may_have_cells,
            })
        } else {
            self.emit(Op::Call {
                dst,
                callee: callee_reg.expect("dynamic call has a callee register"),
                args: args_start,
                argc,
                cache_idx,
                may_have_cells,
            })
        };
        self.emit_write_backs(call, &takes.cells, &takes.places, &takes.windows)?;
        Ok(dst)
    }

    /// Lowers a call's arguments in order, but for each `&mut` argument that
    /// names a local or a field of one: that place is read by
    /// [`Self::finish_args`], once every other argument has run, so the callee
    /// reaches it as it stands at the call, as the compiled tiers' pointer to
    /// it does. `lends` is false for a callee that only reads its arguments;
    /// `value_arg` lowers every argument that lends no place.
    pub(super) fn lower_args<'a>(
        &mut self,
        args: &'a [HirExpr],
        lends: bool,
        param_tys: Option<&[Ty]>,
        takes: &mut CallTakes<'a>,
        mut value_arg: impl FnMut(&mut Self, usize, &'a HirExpr) -> RuntimeResult<Reg>,
    ) -> RuntimeResult<PendingArgs> {
        let mut pending = PendingArgs {
            slots: Vec::with_capacity(args.len()),
            deferred: Vec::new(),
        };
        for (i, arg) in args.iter().enumerate() {
            let expected_ty = param_tys.and_then(|params| params.get(i)).copied();
            if lends && self.mut_arg_names_local_place(arg, expected_ty) {
                pending.deferred.push((i, expected_ty));
                pending.slots.push(None);
            } else if lends
                && let Some(cell) = self.compile_mut_place_arg(args, i, expected_ty, takes)?
            {
                pending.slots.push(Some(cell));
            } else {
                pending.slots.push(Some(value_arg(self, i, arg)?));
            }
        }
        Ok(pending)
    }

    /// Reads the places [`Self::lower_args`] left for last and answers every
    /// argument's register in order.
    pub(super) fn finish_args<'a>(
        &mut self,
        args: &'a [HirExpr],
        pending: PendingArgs,
        takes: &mut CallTakes<'a>,
    ) -> RuntimeResult<Vec<Reg>> {
        let PendingArgs {
            mut slots,
            deferred,
        } = pending;
        for (i, expected_ty) in deferred {
            slots[i] = self.compile_mut_place_arg(args, i, expected_ty, takes)?;
        }
        slots
            .into_iter()
            .collect::<Option<_>>()
            .ok_or(RuntimeError::Unsupported("`&mut` argument naming no place"))
    }

    /// Whether `arg` passes `&mut` of a local, or of a field chain below one.
    fn mut_arg_names_local_place(&self, arg: &HirExpr, expected_ty: Option<Ty>) -> bool {
        if self.mut_ref_arg_home(arg, expected_ty).is_some() {
            return true;
        }
        Self::mut_ref_writeback_place(self.tcx, arg, expected_ty).is_some_and(|place| {
            Self::path_single_seg_name(place).is_some_and(|name| self.lookup_local(name).is_some())
                || self.local_field_chain(place)
        })
    }

    /// Lowers the `i`-th argument when it lends a place by `&mut`: the
    /// write-back cell the callee receives, with the store that publishes the
    /// callee's value recorded in the matching list. `None` for any other
    /// argument.
    fn compile_mut_place_arg<'a>(
        &mut self,
        args: &'a [HirExpr],
        i: usize,
        expected_ty: Option<Ty>,
        takes: &mut CallTakes<'a>,
    ) -> RuntimeResult<Option<Reg>> {
        let arg = &args[i];
        if takes.cell_args
            && let HirExprKind::Unary {
                op: HirUnaryOp::RefMut,
                operand,
            } = &arg.kind
            && crate::compile::is_mut_ref_writeback(self.tcx, expected_ty.unwrap_or(arg.ty))
            && let Some(place) = self.capture_place_arg(operand)
        {
            return Ok(Some(place));
        }
        if let Some(home) = self.mut_ref_arg_home(arg, expected_ty) {
            // `&mut <local Vec>`: move the local into the cell when no
            // sibling argument reads it, giving the callee unique
            // ownership so its first mutation grows in place instead of
            // copy-on-writing the whole buffer.
            let cell = self.alloc_reg();
            if Self::mut_ref_place_name(arg)
                .is_some_and(|name| Self::mut_arg_move_safe(args, i, name))
            {
                self.emit(Op::CellNewMove {
                    dst: cell,
                    src: home,
                });
            } else {
                self.emit(Op::CellNew {
                    dst: cell,
                    src: home,
                });
            }
            takes.cells.push((home, cell));
            return Ok(Some(cell));
        }
        let Some(place) = Self::mut_ref_writeback_place(self.tcx, arg, expected_ty) else {
            return Ok(None);
        };
        if let Some(take) = self.compile_window_take(place)? {
            let cell = take.cell;
            takes.windows.push(take);
            return Ok(Some(cell));
        }
        let (cell, local_home) = self.place_write_back_cell(place, args, i)?;
        match local_home {
            // The local's home register takes the post-call value
            // directly. The temp + place-store form would leave a
            // lingering clone in the temp register, forcing
            // copy-on-write on every later mutation through a
            // repeatedly-called `&mut <local>`.
            Some(home) => takes.cells.push((home, cell)),
            None => takes.places.push((place, cell)),
        }
        Ok(Some(cell))
    }

    /// Whether the call may move `arg`'s compiled register `reg` into its
    /// argument slot: the home of a local read for the last time here, or the
    /// fresh result of an expression no binding owns.
    pub(crate) fn arg_reg_consumable(&self, arg: &HirExpr, reg: Reg) -> bool {
        match self.consumable_path(arg) {
            Some(name) => self
                .lookup_local(name)
                .is_some_and(|tr| tr.kind == RegKind::Value && tr.reg == reg),
            // A field or element read answers a register of its own whose
            // tables the container still holds, so it is handed over only
            // when it carries none.
            None => {
                !matches!(arg.kind, HirExprKind::Path { .. })
                    && self.value_consumable_here(arg)
                    && !self.value_needs_table_copy(arg)
                    && !self.reg_is_bound_local(reg)
                    && !self.capture_cells.iter().any(|&(home, _)| home == reg)
            }
        }
    }

    /// Wraps the place a `&mut` argument names in a write-back cell, and
    /// answers the cell with, for a bare local, the home register its
    /// write-back stores into. A bare local, or a field of one, that no
    /// other argument reads moves into the cell, so the callee's first write
    /// mutates in place; any other place passes a copy of what it holds.
    pub(super) fn place_write_back_cell(
        &mut self,
        place: &HirExpr,
        args: &[HirExpr],
        i: usize,
    ) -> RuntimeResult<(Reg, Option<Reg>)> {
        let place_reg = self.compile_expr(place)?;
        let cell = self.alloc_reg();
        let local_home = Self::path_single_seg_name(place).and_then(|name| {
            self.lookup_local(name)
                .filter(|tr| tr.kind == RegKind::Value)
                .map(|_| name)
        });
        if local_home.is_some_and(|name| Self::mut_arg_move_safe(args, i, name)) {
            self.emit(Op::CellNewMove {
                dst: cell,
                src: place_reg,
            });
        } else if let Some((home, name_idx)) = self.movable_local_field(place, args, i) {
            // The aggregate gives up its share of the field for the call;
            // the write-back stores the callee's value over the placeholder.
            let unit = self.load_unit();
            self.emit(Op::FieldSet {
                receiver: home,
                name_idx,
                value: unit,
            });
            self.emit(Op::CellNewMove {
                dst: cell,
                src: place_reg,
            });
        } else {
            self.emit(Op::CellNew {
                dst: cell,
                src: place_reg,
            });
        }
        Ok((cell, local_home.map(|_| place_reg)))
    }

    /// The home register and field-name constant of a `local.field` place
    /// passed as the `i`-th argument, whose local lives in a register of its
    /// own, no closure captures, and no other argument reads beyond its
    /// sibling fields.
    pub(super) fn movable_local_field(
        &mut self,
        place: &HirExpr,
        args: &[HirExpr],
        i: usize,
    ) -> Option<(Reg, ConstIdx)> {
        self.local_field_home(place, |base, field| {
            Self::field_move_safe(args, i, base, field)
        })
    }

    /// [`Self::movable_local_field`] for a `&mut self` receiver, taken once
    /// every argument has been evaluated: only an argument that lends the
    /// receiver's base by `&mut` still reaches it during the call.
    pub(super) fn movable_receiver_field(
        &mut self,
        place: &HirExpr,
        args: &[HirExpr],
    ) -> Option<(Reg, ConstIdx)> {
        self.local_field_home(place, |base, _| {
            !args.iter().any(|arg| Self::lends_mut(arg, base))
        })
    }

    fn local_field_home(
        &mut self,
        place: &HirExpr,
        movable: impl FnOnce(&str, &str) -> bool,
    ) -> Option<(Reg, ConstIdx)> {
        let HirExprKind::Field { receiver, name } = &place.kind else {
            return None;
        };
        let base = Self::path_single_seg_name(receiver)?;
        let home = self
            .lookup_local(base)
            .filter(|tr| tr.kind == RegKind::Value)?
            .reg;
        if self
            .capture_cells
            .iter()
            .any(|&(captured, _)| captured == home)
            || !movable(base, name.name.as_str())
        {
            return None;
        }
        let name_idx = self.const_idx(
            ConstKey::String(name.name.clone()),
            Value::String(SmolStr::from(name.name.clone())),
        );
        Some((home, name_idx))
    }

    /// Whether `expr` takes `&mut` of `base` or of a place below it.
    fn lends_mut(expr: &HirExpr, base: &str) -> bool {
        if let HirExprKind::Unary {
            op: HirUnaryOp::RefMut,
            operand,
        } = &expr.kind
        {
            let mut root = &**operand;
            while let HirExprKind::Field { receiver, .. }
            | HirExprKind::TupleIndex { receiver, .. }
            | HirExprKind::Index { base: receiver, .. } = &root.kind
            {
                root = receiver;
            }
            if Self::path_single_seg_name(root) == Some(base) {
                return true;
            }
        }
        let mut lends = false;
        gossamer_hir::for_each_child_expr(expr, &mut |child| {
            lends = lends || Self::lends_mut(child, base);
        });
        lends
    }

    /// Publishes what the call at `call` wrote through its `&mut` arguments:
    /// after it returns, and from a landing pad covering the call when the
    /// callee faults, so the frame's deferred expressions and its own `&mut`
    /// parameters see those writes as they see a native reference's.
    pub(super) fn emit_write_backs(
        &mut self,
        call: InstrIdx,
        cell_takes: &[(Reg, Reg)],
        place_takes: &[(&HirExpr, Reg)],
        window_takes: &[WindowTake],
    ) -> RuntimeResult<()> {
        self.emit_write_back_stores(cell_takes, place_takes, window_takes)?;
        let none = cell_takes.is_empty() && place_takes.is_empty() && window_takes.is_empty();
        // A fault inside a landing pad is a note on the held one, and the pad
        // goes on with its next deferred expression.
        if none || self.in_unwind_pad > 0 {
            return Ok(());
        }
        let skip = self.emit(Op::Jump { target: 0 });
        let landing = self.cur_idx();
        let mark = self.register_mark();
        self.in_unwind_pad += 1;
        let compiled = self.emit_write_back_stores(cell_takes, place_takes, window_takes);
        self.emit(Op::ResumeUnwind);
        self.in_unwind_pad -= 1;
        self.restore_register_mark(mark);
        compiled?;
        let after = self.cur_idx();
        self.patch_jump(skip, after);
        self.unwind_table.push(crate::bytecode::UnwindEntry {
            start: call,
            end: call + 1,
            landing,
            kind: crate::bytecode::UnwindKind::Cleanup,
        });
        Ok(())
    }

    fn emit_write_back_stores(
        &mut self,
        cell_takes: &[(Reg, Reg)],
        place_takes: &[(&HirExpr, Reg)],
        window_takes: &[WindowTake],
    ) -> RuntimeResult<()> {
        for &(home, cell) in cell_takes {
            self.emit(Op::CellTake { dst: home, cell });
        }
        for &(place, cell) in place_takes {
            let tmp = self.alloc_reg();
            self.emit(Op::CellTake { dst: tmp, cell });
            self.compile_place_store(place, tmp)?;
            // The place holds the value now; a share left in the temporary
            // would make the next write through the place copy it.
            self.emit(Op::ClearRegs {
                start: tmp,
                count: 1,
            });
        }
        for take in window_takes {
            self.finish_window_take(take.clone())?;
        }
        Ok(())
    }

    /// Passes a mutable window `&mut base[lo..hi]` as a write-back cell
    /// holding the range's elements. Each index on the way to the base, and
    /// the range, is evaluated once, here; the write-back splices into the
    /// range they named.
    pub(super) fn compile_window_take(
        &mut self,
        place: &HirExpr,
    ) -> RuntimeResult<Option<WindowTake>> {
        let Some((base, range, window)) = self.compile_window_parts(place)? else {
            return Ok(None);
        };
        let cell = self.alloc_reg();
        self.emit(Op::CellNewMove {
            dst: cell,
            src: window,
        });
        Ok(Some(WindowTake { base, range, cell }))
    }

    /// Evaluates the indices and range of `base[lo..hi]` once into hidden
    /// locals and reads the window's elements: `(base, range, window_reg)`,
    /// with `base` and `range` rewritten to name those locals.
    pub(super) fn compile_window_parts(
        &mut self,
        place: &HirExpr,
    ) -> RuntimeResult<Option<(HirExpr, HirExpr, Reg)>> {
        let HirExprKind::Index { base, index } = &place.kind else {
            return Ok(None);
        };
        if !matches!(index.kind, HirExprKind::Range { .. }) || !Self::is_hoistable_place(base) {
            return Ok(None);
        }
        let mut hidden = 0;
        let base = self.hoist_place_indices(base, place.id.0, &mut hidden)?;
        let range = self.bind_hidden_value(index, place.id.0, &mut hidden)?;
        let base_reg = self.compile_expr(&base)?;
        let range_reg = self.compile_expr(&range)?;
        let window = self.alloc_reg();
        self.emit(Op::IndexGet {
            dst: window,
            base: base_reg,
            index: range_reg,
        });
        Ok(Some((base, range, window)))
    }

    /// Splices `elems` over `base[range]`, reading the base as it stands now
    /// so windows spliced before this one are kept, and stores the base back
    /// through its own place.
    pub(super) fn splice_window(
        &mut self,
        base: &HirExpr,
        range: &HirExpr,
        elems: Reg,
    ) -> RuntimeResult<()> {
        let base_reg = self.compile_expr(base)?;
        let range_reg = self.compile_expr(range)?;
        self.emit(Op::IndexSet {
            base: base_reg,
            index: range_reg,
            value: elems,
        });
        let base_is_home = Self::path_single_seg_name(base)
            .and_then(|name| self.lookup_local(name))
            .is_some_and(|home| home.kind == RegKind::Value && home.reg == base_reg);
        if base_is_home {
            return Ok(());
        }
        self.compile_place_store(base, base_reg)
    }

    /// Splices a window's final elements back into its base.
    pub(super) fn finish_window_take(&mut self, take: WindowTake) -> RuntimeResult<()> {
        let WindowTake { base, range, cell } = take;
        let elems = self.alloc_reg();
        self.emit(Op::CellTake { dst: elems, cell });
        self.splice_window(&base, &range, elems)
    }

    /// The constant holding the sentinel of the variant `variant` of the enum
    /// `def`: an empty value under the tag every value of that variant
    /// carries. `None` when `def` declares no such variant.
    fn owned_variant_const(
        &mut self,
        def: gossamer_resolve::DefId,
        variant: &str,
    ) -> Option<ConstIdx> {
        let rank = self
            .tcx
            .enum_variant_names(def)?
            .iter()
            .position(|name| name == variant)?;
        let owner = self.tcx.def_name(def).unwrap_or_default().to_string();
        Some(self.const_idx(
            ConstKey::Variant(format!("{owner}::{variant}")),
            Value::variant_with_tag(
                crate::value::intern_owned_variant_tag(&owner, variant, rank),
                Vec::new(),
            ),
        ))
    }

    /// Builds a struct-shaped variant (`Shape::Rect { w, h }`) under its
    /// enum's tag for it, so the value knows its enum and its declared
    /// position where another enum declares a variant of that name.
    fn try_compile_struct_variant(
        &mut self,
        callee: &HirExpr,
        args: &[HirExpr],
        result_ty: Ty,
    ) -> RuntimeResult<Option<Reg>> {
        let HirExprKind::Path { segments, .. } = &callee.kind else {
            return Ok(None);
        };
        if !matches!(segments.as_slice(), [segment] if segment.name == "__struct") {
            return Ok(None);
        }
        let Some(HirExprKind::Literal(HirLiteral::String(variant))) =
            args.first().map(|arg| &arg.kind)
        else {
            return Ok(None);
        };
        let Some(TyKind::Adt { def, .. }) = self.tcx.kind(result_ty) else {
            return Ok(None);
        };
        let Some(idx) = self.owned_variant_const(*def, variant) else {
            return Ok(None);
        };
        let sentinel = self.alloc_reg();
        self.emit(Op::LoadConst { dst: sentinel, idx });
        let mut regs = Vec::with_capacity(args.len());
        regs.push(sentinel);
        for arg in &args[1..] {
            regs.push(self.compile_expr(arg)?);
        }
        self.emit_global_call("__struct", &regs).map(Some)
    }

    /// Lowers common payload enum constructors directly. The generic call
    /// path has to load a constructor sentinel, materialize an argument span,
    /// and rediscover that sentinel at runtime. The variant identity is
    /// already known from HIR, so one typed construction opcode is enough.
    fn try_compile_variant_constructor(
        &mut self,
        callee: &HirExpr,
        args: &[HirExpr],
    ) -> RuntimeResult<Option<Reg>> {
        if !matches!(args.len(), 1 | 2) {
            return Ok(None);
        }
        let Some(TyKind::Adt { def, .. }) = self.tcx.kind(callee.ty) else {
            return Ok(None);
        };
        let HirExprKind::Path { segments, .. } = &callee.kind else {
            return Ok(None);
        };
        let Some(variant) = segments.last() else {
            return Ok(None);
        };
        let Some(name_idx) = self.owned_variant_const(*def, &variant.name) else {
            return Ok(None);
        };
        let first = self.compile_expr(&args[0])?;
        let take_first = matches!(args[0].kind, HirExprKind::Call { .. })
            || self.consumable_path(&args[0]).is_some();
        let dst = self.alloc_reg();
        if args.len() == 1 {
            self.emit(Op::BuildVariant1 {
                dst,
                name_idx,
                field: first,
                take_field: take_first,
            });
        } else {
            let second = self.compile_expr(&args[1])?;
            let take_second = matches!(args[1].kind, HirExprKind::Call { .. })
                || self.consumable_path(&args[1]).is_some();
            self.emit(Op::BuildVariant2 {
                dst,
                name_idx,
                first,
                second,
                take_first,
                take_second,
            });
        }
        Ok(Some(dst))
    }

    /// `true` when `callee` spells the struct's own positional constructor
    /// (`Pair(a, b)`), rather than an associated function reached through
    /// the type (`Pair::new(a, b)`). Both carry the struct's `DefId`, and
    /// only the constructor spelling may be turned into a direct field
    /// packing - consuming the other shape would drop the callee's body.
    fn path_spells_struct_ctor(&self, callee: &HirExpr) -> bool {
        let HirExprKind::Path { segments, def, .. } = &callee.kind else {
            return false;
        };
        let (Some(def), Some(last)) = (def.as_ref(), segments.last()) else {
            return false;
        };
        self.tcx
            .def_name(*def)
            .is_some_and(|name| name.rsplit("::").next() == Some(last.name.as_str()))
    }

    /// Recognises the HIR lowering of `Pair(a, b)` / a two-field positional
    /// struct constructor and keeps both scalar operands in the integer
    /// register file. The generic `__struct` builtin remains the fallback for
    /// named fields, non-integer payloads, and every other arity.
    fn try_compile_struct2_i64(
        &mut self,
        callee: &HirExpr,
        args: &[HirExpr],
        result_ty: Ty,
    ) -> RuntimeResult<Option<Reg>> {
        if let HirExprKind::Path { def: Some(def), .. } = &callee.kind
            && self.path_spells_struct_ctor(callee)
            && args.len() == 2
            && args
                .iter()
                .all(|arg| matches!(self.tcx.kind(arg.ty), Some(TyKind::Int(it)) if !it.is_wide()))
            && self.tcx.struct_field_tys(*def).is_some_and(|tys| {
                tys.len() == 2
                    && tys.iter().all(
                        |ty| matches!(self.tcx.kind(*ty), Some(TyKind::Int(it)) if !it.is_wide()),
                    )
            })
            && let Some(type_name) = self.tcx.def_name(*def)
            && matches!(self.tcx.kind(result_ty), Some(TyKind::Adt { def: result_def, .. }) if *result_def == *def)
        {
            let first = self.compile_expr_ex(&args[0])?;
            let first_i = self.as_i64(first);
            let second = self.compile_expr_ex(&args[1])?;
            let second_i = self.as_i64(second);
            let dst = self.alloc_reg();
            let type_name = self.shape_name_idx(type_name);
            let field0 = self.shape_name_idx("0");
            let field1 = self.shape_name_idx("1");
            self.emit(Op::Struct2I64 {
                dst,
                type_name,
                field0,
                field1,
                first_i,
                second_i,
            });
            return Ok(Some(dst));
        }
        if let HirExprKind::Path { segments, .. } = &callee.kind
            && let [segment] = segments.as_slice()
            && args.len() == 2
            && args
                .iter()
                .all(|arg| matches!(self.tcx.kind(arg.ty), Some(TyKind::Int(it)) if !it.is_wide()))
            && let Some((def, field_names)) = self.layouts.iter().find(|(def, names)| {
                names.len() == 2 && self.tcx.def_name(**def) == Some(segment.name.as_str())
            })
            && self.tcx.struct_field_tys(*def).is_some_and(|tys| {
                tys.len() == 2
                    && tys.iter().all(
                        |ty| matches!(self.tcx.kind(*ty), Some(TyKind::Int(it)) if !it.is_wide()),
                    )
            })
            && matches!(self.tcx.kind(result_ty), Some(TyKind::Adt { def: result_def, .. }) if *result_def == *def)
        {
            let type_name = segment.name.clone();
            let field0 = field_names[0].clone();
            let field1 = field_names[1].clone();
            let first = self.compile_expr_ex(&args[0])?;
            let first_i = self.as_i64(first);
            let second = self.compile_expr_ex(&args[1])?;
            let second_i = self.as_i64(second);
            let dst = self.alloc_reg();
            let type_name = self.shape_name_idx(&type_name);
            let field0 = self.shape_name_idx(&field0);
            let field1 = self.shape_name_idx(&field1);
            self.emit(Op::Struct2I64 {
                dst,
                type_name,
                field0,
                field1,
                first_i,
                second_i,
            });
            return Ok(Some(dst));
        }
        if let HirExprKind::Path { def: Some(def), .. } = &callee.kind
            && self.path_spells_struct_ctor(callee)
            && let Some(field_tys) = self.tcx.struct_field_tys(*def)
            && field_tys.len() == 2
            && field_tys
                .iter()
                .all(|ty| matches!(self.tcx.kind(*ty), Some(TyKind::Int(it)) if !it.is_wide()))
            && args.len() == 2
            && args
                .iter()
                .all(|arg| matches!(self.tcx.kind(arg.ty), Some(TyKind::Int(it)) if !it.is_wide()))
            && let Some(field_names) = self.layouts.get(def).filter(|names| names.len() == 2)
            && let Some(type_name) = self.tcx.def_name(*def)
            && matches!(self.tcx.kind(result_ty), Some(TyKind::Adt { def: result_def, .. }) if result_def == def)
        {
            let field0 = field_names[0].clone();
            let field1 = field_names[1].clone();
            let first = self.compile_expr_ex(&args[0])?;
            let first_i = self.as_i64(first);
            let second = self.compile_expr_ex(&args[1])?;
            let second_i = self.as_i64(second);
            let dst = self.alloc_reg();
            let type_name = self.shape_name_idx(type_name);
            let field0 = self.shape_name_idx(&field0);
            let field1 = self.shape_name_idx(&field1);
            self.emit(Op::Struct2I64 {
                dst,
                type_name,
                field0,
                field1,
                first_i,
                second_i,
            });
            return Ok(Some(dst));
        }
        let HirExprKind::Path { segments, .. } = &callee.kind else {
            return Ok(None);
        };
        if !matches!(segments.as_slice(), [segment] if segment.name == "__struct")
            || args.len() != 5
        {
            return Ok(None);
        }
        let (
            HirExprKind::Literal(HirLiteral::String(type_name)),
            HirExprKind::Literal(HirLiteral::String(field0)),
            HirExprKind::Literal(HirLiteral::String(field1)),
        ) = (&args[0].kind, &args[1].kind, &args[3].kind)
        else {
            return Ok(None);
        };
        if !matches!(self.tcx.kind(args[2].ty), Some(TyKind::Int(it)) if !it.is_wide())
            || !matches!(self.tcx.kind(args[4].ty), Some(TyKind::Int(it)) if !it.is_wide())
        {
            return Ok(None);
        }
        let first = self.compile_expr_ex(&args[2])?;
        let first_i = self.as_i64(first);
        let second = self.compile_expr_ex(&args[4])?;
        let second_i = self.as_i64(second);
        let dst = self.alloc_reg();
        let type_name = self.shape_name_idx(type_name);
        let field0 = self.shape_name_idx(field0);
        let field1 = self.shape_name_idx(field1);
        self.emit(Op::Struct2I64 {
            dst,
            type_name,
            field0,
            field1,
            first_i,
            second_i,
        });
        Ok(Some(dst))
    }

    /// The renderer a `__gos_field_debug` / `__gos_field_display` call names
    /// once this instantiation knows its argument's type: a `String` or
    /// `char` reads quoted, and anything else renders through the channel the
    /// placeholder stands for. `None` while the type is a parameter.
    fn field_rendering_of(&self, callee: &HirExpr, args: &[HirExpr]) -> Option<HirExpr> {
        let HirExprKind::Path {
            segments,
            def: None,
        } = &callee.kind
        else {
            return None;
        };
        let ([only], [value]) = (segments.as_slice(), args) else {
            return None;
        };
        let channel = match only.name.as_str() {
            "__gos_field_debug" => "__debug",
            "__gos_field_display" => "__concat",
            _ => return None,
        };
        let ty = self.unwrap_ref(self.static_ty(value));
        let target = match self.tcx.kind(ty)? {
            TyKind::Param { .. } | TyKind::Var(_) | TyKind::Error => return None,
            TyKind::String | TyKind::Char => "__gos_debug_quote",
            _ => channel,
        };
        let mut renamed = callee.clone();
        if let HirExprKind::Path { segments, .. } = &mut renamed.kind {
            segments[0] = gossamer_ast::Ident::new(target);
        }
        Some(renamed)
    }

    /// True when a call renders its arguments through `Display`.
    fn callee_renders_args(callee: &HirExpr) -> bool {
        // A path the resolver bound to a program item is that item, never
        // the builtin its name spells.
        let HirExprKind::Path {
            segments,
            def: None,
        } = &callee.kind
        else {
            return false;
        };
        segments.last().is_some_and(|s| {
            matches!(
                s.name.as_str(),
                "__concat" | "__debug" | "println" | "print" | "eprintln" | "format"
            )
        })
    }

    /// Whether `callee` is the bare intrinsic `name`.
    fn callee_is_named(callee: &HirExpr, name: &str) -> bool {
        matches!(
            &callee.kind,
            HirExprKind::Path { segments, def: None, .. }
                if segments.last().is_some_and(|s| s.name.as_str() == name)
        )
    }

    /// Whether `callee` encodes its argument as JSON text, which reads an
    /// integer declared `u64` / `usize` as unsigned the way rendering does.
    fn callee_encodes_json(callee: &HirExpr) -> bool {
        let HirExprKind::Path {
            segments,
            def: None,
        } = &callee.kind
        else {
            return false;
        };
        match segments.as_slice() {
            [.., module, name] => {
                module.name == "json"
                    && matches!(name.name.as_str(), "encode" | "render" | "encode_pretty")
            }
            _ => false,
        }
    }

    /// Whether `callee` is the `{:?}` rendering channel.
    fn callee_is_debug(callee: &HirExpr) -> bool {
        let HirExprKind::Path { segments, .. } = &callee.kind else {
            return false;
        };
        segments.last().is_some_and(|s| s.name == "__debug")
    }

    fn callee_is_concat(callee: &HirExpr) -> bool {
        let HirExprKind::Path { segments, .. } = &callee.kind else {
            return false;
        };
        segments.last().is_some_and(|s| s.name == "__concat")
    }

    /// The [`Op::UintLeaves`] descriptor a rendering method's receiver
    /// needs, or `None` when the method renders nothing the value alone
    /// cannot say. `join` renders the elements without the brackets, so
    /// its receiver takes the element-only descriptor.
    /// Loads the order an ordered container keyed by `key` is built with, as
    /// `KeyOrder::of_argument` reads it.
    fn load_key_order(&mut self, key: Ty) -> Reg {
        if self.tcx.word_order(key) == gossamer_types::WordOrder::Signed
            && let Some(desc) = crate::value::ordering_descriptor(self.tcx, key)
        {
            return self.load_string_value(&desc);
        }
        let unsigned = matches!(
            self.tcx.kind(self.tcx.peel_nominal(key)),
            Some(TyKind::Int(
                gossamer_types::IntTy::U64
                    | gossamer_types::IntTy::U128
                    | gossamer_types::IntTy::Usize
            ))
        );
        self.load_int_value(i64::from(unsigned))
    }

    /// The ordering descriptor for the elements of a sequence or iterator of
    /// type `ty`, where those elements declare a `u64` / `usize`.
    fn ordering_elem_desc(&self, ty: Ty) -> Option<String> {
        match self.tcx.kind(self.unwrap_ref(ty)) {
            Some(
                TyKind::Vec(elem)
                | TyKind::Slice(elem)
                | TyKind::Array { elem, .. }
                | TyKind::Iterator(elem),
            ) => crate::value::ordering_descriptor(self.tcx, *elem),
            _ => None,
        }
    }

    /// The ordering descriptor for a scalar operand list, where one of the
    /// operands is a `u64` / `usize`.
    fn ordering_scalar_desc(&self, operands: &[&HirExpr]) -> Option<String> {
        operands
            .iter()
            .find(|operand| self.is_unsigned64_ty(self.static_ty(operand)))
            .and_then(|operand| {
                crate::value::ordering_descriptor(self.tcx, self.static_ty(operand))
            })
    }

    /// Loads `text` into a fresh register.
    fn load_string_value(&mut self, text: &str) -> Reg {
        let idx = self.const_idx(
            ConstKey::String(text.to_string()),
            Value::String(text.into()),
        );
        let dst = self.alloc_reg();
        self.emit(Op::LoadConst { dst, idx });
        dst
    }

    /// Calls the global builtin `name` with the already-compiled `operands`.
    pub(super) fn emit_global_call(&mut self, name: &str, operands: &[Reg]) -> RuntimeResult<Reg> {
        let overflow = || RuntimeError::Arity {
            expected: u16::MAX as usize,
            found: operands.len(),
        };
        let argc = u16::try_from(operands.len()).map_err(|_| overflow())?;
        // The operands are compiled already, so the argument window reserved
        // above them cannot overlap a register they occupy.
        let args_start = self.next_reg;
        self.next_reg = args_start.checked_add(argc).ok_or_else(overflow)?;
        for (slot, operand) in (args_start..self.next_reg).zip(operands) {
            self.ensure_reg_slot(slot);
            self.emit(Op::Move {
                dst: slot,
                src: *operand,
            });
        }
        let dst = self.alloc_reg();
        let cache_idx = self.alloc_cache_idx();
        let global_idx = self.global_idx(name);
        self.emit(Op::CallGlobal {
            dst,
            global_idx,
            args: args_start,
            argc,
            cache_idx,
            may_have_cells: false,
        });
        Ok(dst)
    }

    /// Compiles the operands, appends the descriptor, and calls `builtin`.
    fn emit_described_call(
        &mut self,
        builtin: &str,
        operands: &[&HirExpr],
        desc: &str,
    ) -> RuntimeResult<Reg> {
        let mut regs = Vec::with_capacity(operands.len() + 1);
        for operand in operands {
            regs.push(self.compile_expr(operand)?);
        }
        regs.push(self.load_string_value(desc));
        self.emit_global_call(builtin, &regs)
    }

    /// An ordering method over a receiver whose type declares a `u64` /
    /// `usize`: those words order unsigned, which the value alone cannot
    /// say, so the call carries the type's ordering descriptor.
    pub(super) fn try_compile_described_method(
        &mut self,
        receiver: &HirExpr,
        name: &str,
        args: &[HirExpr],
    ) -> RuntimeResult<Option<Reg>> {
        let receiver_ty = self.static_ty(receiver);
        let scalar_receiver = self.is_unsigned64_ty(receiver_ty);
        let (builtin, desc) = match (name, args.len()) {
            ("sort", 0) => ("__ord_sort", self.ordering_elem_desc(receiver_ty)),
            ("binary_search", 1) => ("__ord_binary_search", self.ordering_elem_desc(receiver_ty)),
            ("min", 0) => ("__ord_min", self.ordering_elem_desc(receiver_ty)),
            ("max", 0) => ("__ord_max", self.ordering_elem_desc(receiver_ty)),
            ("min", 1) if scalar_receiver => ("__ord_min2", self.ordering_scalar_desc(&[receiver])),
            ("max", 1) if scalar_receiver => ("__ord_max2", self.ordering_scalar_desc(&[receiver])),
            ("clamp", 2) if scalar_receiver => {
                ("__ord_clamp", self.ordering_scalar_desc(&[receiver]))
            }
            _ => return Ok(None),
        };
        let Some(desc) = desc else {
            return Ok(None);
        };
        let mut operands = vec![receiver];
        operands.extend(args);
        let dst = self.emit_described_call(builtin, &operands, &desc)?;
        if name != "sort" {
            return Ok(Some(dst));
        }
        // The sorted sequence replaces the receiver's value in its place,
        // exactly as the in-place `sort` it stands for leaves it.
        if self.place_root_is_mut_static(receiver) || self.place_root_is_local(receiver) {
            self.compile_place_store(receiver, dst)?;
        }
        Ok(Some(self.load_unit()))
    }

    /// A free ordering call - `min`, `max`, `clamp`, the `iter::` reductions,
    /// the `sort::` searches - over operands whose type declares a `u64` /
    /// `usize`. See [`Self::try_compile_described_method`].
    fn try_compile_described_call(
        &mut self,
        callee: &HirExpr,
        args: &[HirExpr],
    ) -> RuntimeResult<Option<Reg>> {
        let HirExprKind::Path {
            segments,
            def: None,
        } = &callee.kind
        else {
            return Ok(None);
        };
        let path = segments
            .iter()
            .map(|segment| segment.name.as_str())
            .collect::<Vec<_>>()
            .join("::");
        let path = path.strip_prefix("std::").unwrap_or(&path);
        let operands: Vec<&HirExpr> = args.iter().collect();
        let (builtin, desc) = match (path, args.len()) {
            ("min" | "iter::min", 1) => (
                "__ord_min",
                self.ordering_elem_desc(self.static_ty(&args[0])),
            ),
            ("max" | "iter::max", 1) => (
                "__ord_max",
                self.ordering_elem_desc(self.static_ty(&args[0])),
            ),
            ("min", 2) => ("__ord_min2", self.ordering_scalar_desc(&operands)),
            ("max", 2) => ("__ord_max2", self.ordering_scalar_desc(&operands)),
            ("clamp", 3) => ("__ord_clamp", self.ordering_scalar_desc(&operands)),
            ("sort::sort_stable", 1) => (
                "__ord_sort_stable",
                self.ordering_elem_desc(self.static_ty(&args[0])),
            ),
            ("sort::binary_search", 2) => (
                "__ord_search",
                self.ordering_elem_desc(self.static_ty(&args[0])),
            ),
            ("sort::partition_point", 2) => (
                "__ord_partition_point",
                self.ordering_elem_desc(self.static_ty(&args[0])),
            ),
            _ => return Ok(None),
        };
        let Some(desc) = desc else {
            return Ok(None);
        };
        self.emit_described_call(builtin, &operands, &desc)
            .map(Some)
    }

    /// `<` / `<=` / `>` / `>=` between two sequences, tuples, or carriers
    /// whose type declares a `u64` / `usize`. A scalar `u64` keeps the typed
    /// unsigned compare; a struct keeps the comparator its type derives.
    pub(super) fn try_compile_described_comparison(
        &mut self,
        op: HirBinaryOp,
        lhs: &HirExpr,
        rhs: &HirExpr,
    ) -> RuntimeResult<Option<Reg>> {
        let code = match op {
            HirBinaryOp::Lt => 0,
            HirBinaryOp::Le => 1,
            HirBinaryOp::Gt => 2,
            HirBinaryOp::Ge => 3,
            _ => return Ok(None),
        };
        let structural = match self.tcx.kind(self.unwrap_ref(self.static_ty(lhs))) {
            Some(TyKind::Tuple(_) | TyKind::Vec(_) | TyKind::Slice(_) | TyKind::Array { .. }) => {
                true
            }
            Some(TyKind::Adt { def, .. }) => def.local == u32::MAX || def.local == u32::MAX - 1,
            _ => false,
        };
        if !structural {
            return Ok(None);
        }
        let Some(desc) = crate::value::ordering_descriptor(self.tcx, self.static_ty(lhs)) else {
            return Ok(None);
        };
        let lhs_reg = self.compile_expr(lhs)?;
        let rhs_reg = self.compile_expr(rhs)?;
        let desc_reg = self.load_string_value(&desc);
        let code_reg = self.load_int_value(code);
        self.emit_global_call("__ord_compare", &[lhs_reg, rhs_reg, desc_reg, code_reg])
            .map(Some)
    }

    pub(super) fn render_receiver_desc(&self, ty: Ty, method: &str, argc: usize) -> Option<String> {
        match (method, argc) {
            ("to_string" | "fmt", 0) => crate::value::render_descriptor(self.tcx, ty),
            ("join", 1) => crate::value::element_render_descriptor(self.tcx, ty),
            // A walk over a map or a set reads its keys in the order their
            // type gives them; one declaring a `u64` / `usize` key orders
            // unsigned, which only the described copy can say.
            ("keys" | "values" | "iter" | "to_vec", 0) if self.is_keyed_container(ty) => {
                crate::value::keyed_walk_descriptor(self.tcx, ty)
            }
            _ => None,
        }
    }

    /// Whether `ty` is a map or a set, whose walk order follows its keys.
    fn is_keyed_container(&self, ty: Ty) -> bool {
        match self.tcx.kind(self.unwrap_ref(ty)) {
            Some(TyKind::HashMap { .. }) => true,
            Some(TyKind::Adt { def, .. }) => {
                matches!(def.local, HASH_SET_DEF_LOCAL | BTREE_SET_DEF_LOCAL)
            }
            _ => false,
        }
    }

    /// The [`Op::UintLeaves`] descriptor for a rendered argument of type `ty`:
    /// where the type declared its integers `u64` / `usize`. `None` when it
    /// declared none, which is every value that renders as it always has.
    ///
    /// The shape mirrors what the compiled tiers' element, payload, and slot
    /// tags render unsigned, so all three tiers read one value the same way.
    pub(crate) fn uint_leaves_desc(&self, ty: Ty) -> Option<String> {
        crate::value::render_descriptor(self.tcx, ty)
    }

    /// The type `expr` has in this chunk: in a chunk compiled per
    /// instantiation, the instantiated type where the checked one names a
    /// type parameter, and the checked type everywhere else.
    pub(crate) fn static_ty(&self, expr: &HirExpr) -> Ty {
        self.dispatch
            .and_then(|table| table.instance_ty(self.dispatch_key, expr.id))
            .unwrap_or(expr.ty)
    }

    /// The type a constructor call builds its container for: the instantiated
    /// one where the container's order follows its elements' type.
    pub(crate) fn built_ty(&self, call: &HirExpr) -> Ty {
        let ty = self.static_ty(call);
        if crate::compile::keeps_order(self.tcx, ty) {
            ty
        } else {
            call.ty
        }
    }

    pub(crate) fn expr_has_uint_display_provenance(&self, expr: &HirExpr) -> bool {
        if self.is_unsigned64_ty(self.static_ty(expr)) {
            return true;
        }
        match &expr.kind {
            HirExprKind::Cast { ty, .. } => self.is_unsigned64_ty(*ty),
            HirExprKind::Path { segments, .. } if segments.len() == 1 => self
                .lookup_local(&segments[0].name)
                .is_some_and(|tr| self.uint_display_locals.contains(&tr.reg)),
            _ => false,
        }
    }

    /// Returns the home register of a `&mut Vec<T>` / `&mut [T]`
    /// call argument when the argument is a plain local place -
    /// either `&mut x` over a local or a bare path forwarding a
    /// `&mut` parameter. Non-local places (fields, indexes) and
    /// non-`&mut`-vec types return `None` and take the ordinary
    /// pass-by-value path.
    /// The single-segment local name of a bare-local place expression
    /// (`s`), or `None` for any other shape.
    pub(super) fn path_single_seg_name(place: &HirExpr) -> Option<&str> {
        if let HirExprKind::Path { segments, .. } = &place.kind {
            if let [seg] = segments.as_slice() {
                return Some(seg.name.as_str());
            }
        }
        None
    }

    /// The single-segment local name a `&mut <local>` argument refers
    /// to - the `RefMut` operand (`&mut s`) or a bare path forwarding a
    /// `&mut` parameter (`s`).
    pub(super) fn mut_ref_place_name(arg: &HirExpr) -> Option<&str> {
        let place = match &arg.kind {
            HirExprKind::Unary {
                op: HirUnaryOp::RefMut,
                operand,
            } => operand.as_ref(),
            _ => arg,
        };
        Self::path_single_seg_name(place)
    }

    /// `true` when moving (rather than cloning) the `&mut <local>`
    /// argument at `self_idx` into its write-back cell is safe: no other
    /// argument in the call reads the same local. A sibling read forces
    /// the clone so it observes the local's pre-call value, matching the
    /// compiled tiers, which pass `&mut` by pointer and evaluate the
    /// reading argument against the live binding.
    pub(super) fn mut_arg_move_safe(args: &[HirExpr], self_idx: usize, name: &str) -> bool {
        let bound: std::collections::HashSet<String> = std::collections::HashSet::new();
        args.iter().enumerate().all(|(j, other)| {
            let shadowed =
                gossamer_hir::shadowed_global_names(other, |candidate| candidate == name);
            j == self_idx
                || !gossamer_hir::collect_free_vars(other, &bound, &shadowed)
                    .iter()
                    .any(|v| v == name)
        })
    }

    /// Whether no argument but the `self_idx`-th reads `base` other than
    /// through one of its other fields: those still read the same value once
    /// the call's `&mut base.field` argument has taken that field out.
    fn field_move_safe(args: &[HirExpr], self_idx: usize, base: &str, field: &str) -> bool {
        fn reads_field_or_whole(expr: &HirExpr, base: &str, field: &str) -> bool {
            match &expr.kind {
                HirExprKind::Field { receiver, name }
                    if name.name != field
                        && FnBuilder::path_single_seg_name(receiver) == Some(base) =>
                {
                    false
                }
                HirExprKind::Path { .. } => FnBuilder::path_single_seg_name(expr) == Some(base),
                _ => {
                    let mut reads = false;
                    gossamer_hir::for_each_child_expr(expr, &mut |child| {
                        reads = reads || reads_field_or_whole(child, base, field);
                    });
                    reads
                }
            }
        }
        args.iter()
            .enumerate()
            .all(|(j, other)| j == self_idx || !reads_field_or_whole(other, base, field))
    }

    pub(super) fn mut_ref_arg_home(&self, arg: &HirExpr, expected_ty: Option<Ty>) -> Option<Reg> {
        // The callee's declared parameter decides, exactly as it does in
        // `mut_ref_writeback_place`: a `&Vec<T>` parameter reads the vector
        // and unwraps no cell, so a `&mut Vec<T>` argument reborrows as the
        // bare value.
        let expects_mut_vec = match expected_ty {
            Some(expected) => crate::compile::is_mut_ref_vec(self.tcx, expected),
            None => crate::compile::is_mut_ref_vec(self.tcx, arg.ty),
        };
        if !expects_mut_vec {
            return None;
        }
        let place = match &arg.kind {
            HirExprKind::Unary {
                op: HirUnaryOp::RefMut,
                operand,
            } => operand,
            HirExprKind::Path { .. } => arg,
            _ => return None,
        };
        let HirExprKind::Path { segments, .. } = &place.kind else {
            return None;
        };
        let [seg] = segments.as_slice() else {
            return None;
        };
        let tr = self.lookup_local(seg.name.as_str())?;
        (tr.kind == RegKind::Value).then_some(tr.reg)
    }

    /// Returns the lvalue place of a `&mut Vec<T>` / `&mut [T]` /
    /// `&mut <scalar>` call argument that is *not* a plain local Vec
    /// (`&mut s.field`, `&mut grid[i]`, `&mut <scalar local>`, or a bare
    /// path forwarding a `&mut` parameter). The caller wraps the place in
    /// a write-back cell and re-stores the callee's final value through it
    /// after the call. The plain-local-Vec case is handled separately by
    /// [`Self::mut_ref_arg_home`]; everything that isn't a write-through
    /// place (a temporary, a deref of a call result) returns `None`.
    /// The capture cell backing the binding `arg` names, directly or as the
    /// box a closure shares it through (`__cell_x[0]`).
    fn binding_cell(&self, arg: &HirExpr) -> Option<Reg> {
        let path = match &arg.kind {
            HirExprKind::Index { base, .. } => base,
            _ => arg,
        };
        let HirExprKind::Path { segments, .. } = &path.kind else {
            return None;
        };
        let [segment] = segments.as_slice() else {
            return None;
        };
        let typed = self.lookup_local(&segment.name)?;
        self.capture_cell_for(typed.reg)
    }

    pub(super) fn mut_ref_writeback_place<'a>(
        tcx: &TyCtxt,
        arg: &'a HirExpr,
        expected_ty: Option<Ty>,
    ) -> Option<&'a HirExpr> {
        let typed_as_mut_ref = crate::compile::is_mut_ref_writeback(tcx, arg.ty);
        let (mut place, explicit_mut_place) = match &arg.kind {
            HirExprKind::Unary {
                op: HirUnaryOp::RefMut,
                operand,
            } => (operand.as_ref(), true),
            _ => (arg, false),
        };
        // `&mut *r` lends what `r` lends: the write lands in `r`'s place,
        // which `r`'s own write-back carries on.
        while let HirExprKind::Unary {
            op: HirUnaryOp::Deref,
            operand,
        } = &place.kind
            && matches!(tcx.kind(operand.ty), Some(TyKind::Ref { .. }))
        {
            place = operand;
        }
        // The callee unwraps an incoming cell for exactly the parameters
        // its own declared type marks as write-back, so the declared type
        // decides here too; the argument's own shape answers only when the
        // callee is unknown at this call site.
        let participates = match expected_ty {
            Some(expected) => crate::compile::is_mut_ref_writeback(tcx, expected),
            None => {
                typed_as_mut_ref
                    || (explicit_mut_place && crate::compile::is_writeback_pointee(tcx, place.ty))
            }
        };
        if !participates {
            return None;
        }
        matches!(
            place.kind,
            HirExprKind::Path { .. }
                | HirExprKind::Field { .. }
                | HirExprKind::TupleIndex { .. }
                | HirExprKind::Index { .. }
        )
        .then_some(place)
    }
}

/// The write-backs a call's `&mut` arguments owe once it returns.
#[derive(Default)]
pub(crate) struct CallTakes<'a> {
    /// `(home, cell)`: a local's register takes the cell's value directly.
    pub(crate) cells: Vec<(Reg, Reg)>,
    /// `(place, cell)`: the cell's value is stored back through the place.
    pub(crate) places: Vec<(&'a HirExpr, Reg)>,
    /// Windows spliced back into the range they named.
    pub(crate) windows: Vec<WindowTake>,
    /// Whether the call reaches a program function, which takes a captured
    /// binding's place for a `&mut` argument.
    pub(crate) cell_args: bool,
}

/// A call's arguments with the `&mut` places still to read.
pub(crate) struct PendingArgs {
    slots: Vec<Option<Reg>>,
    deferred: Vec<(usize, Option<Ty>)>,
}

/// A mutable window argument in flight: the cell the callee writes, and the
/// hoisted base and range its write-back splices into.
#[derive(Clone)]
pub(crate) struct WindowTake {
    base: HirExpr,
    range: HirExpr,
    cell: Reg,
}
