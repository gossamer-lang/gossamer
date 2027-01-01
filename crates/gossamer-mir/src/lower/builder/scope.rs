#![allow(clippy::missing_safety_doc)]
#![allow(missing_docs)]
#![allow(clippy::too_many_lines)]
#![allow(clippy::needless_range_loop)]
#![allow(clippy::wildcard_imports)]
#![allow(clippy::similar_names)]
#![allow(clippy::many_single_char_names)]
#![allow(clippy::items_after_statements)]
#![allow(clippy::cast_lossless)]
#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_possible_wrap)]
#![allow(clippy::cast_sign_loss)]
#![allow(clippy::doc_markdown)]
#![allow(clippy::option_if_let_else)]
#![allow(clippy::match_same_arms)]
#![allow(clippy::if_not_else)]
#![allow(clippy::single_match_else)]
#![allow(clippy::needless_pass_by_value)]
#![allow(clippy::manual_let_else)]
#![allow(clippy::redundant_else)]
#![allow(clippy::collapsible_if)]
#![allow(clippy::collapsible_else_if)]
#![allow(clippy::map_unwrap_or)]
#![allow(clippy::struct_excessive_bools)]
#![allow(clippy::module_name_repetitions)]
#![allow(clippy::unnecessary_wraps)]
#![allow(clippy::large_enum_variant)]
#![allow(clippy::if_same_then_else)]
#![allow(clippy::single_match)]
#![allow(clippy::useless_conversion)]

use std::collections::HashMap;

use gossamer_ast::Ident;
use gossamer_hir::{
    HirAdtKind, HirBinaryOp, HirBlock, HirExpr, HirExprKind, HirFn, HirItem, HirItemKind,
    HirLiteral, HirMatchArm, HirPat, HirPatKind, HirProgram, HirStmt, HirStmtKind, HirUnaryOp,
};
use gossamer_lex::Span;
use gossamer_types::{IntTy, Ty, TyCtxt, TyKind};

use crate::ir::{
    BasicBlock, BinOp, BlockId, Body, ConstValue, Local, LocalDecl, Operand, Place, Rvalue,
    Statement, StatementKind, Terminator, UnOp,
};

use super::*;

use super::Builder;

impl<'a> Builder<'a> {
    pub(crate) fn push_local(&mut self, ty: Ty, debug_name: Option<Ident>, mutable: bool) -> Local {
        // `time::Duration` / `time::Instant` are an `i64` of nanoseconds at
        // run time: their distinct kinds are the checker's. Storage and
        // codegen treat them as an `i64`, so locals never carry those kinds.
        let ty = if matches!(self.tcx.kind_of(ty), TyKind::Duration | TyKind::Instant) {
            self.tcx.int_ty(IntTy::I64)
        } else if let Some(carrier) =
            crate::lower::helpers::const_generic_array_as_vec(self.tcx, ty)
            && !matches!(self.tcx.kind_of(ty), TyKind::Ref { .. })
        {
            // An array whose length is a const generic parameter has no
            // length until the call supplies one, so the body holds it as a
            // runtime-length sequence, as its parameters and return do.
            carrier
        } else {
            self.env_callable_ty(ty)
        };
        // Lowering reads a generic struct's fields through the instantiation
        // a local holds, so that instantiation is recorded before any read.
        crate::monomorph::register_type_instantiations(self.tcx, [ty]);
        self.register_instantiated_layouts(ty);
        let id = u32::try_from(self.locals.len()).expect("local overflow");
        self.locals.push(LocalDecl {
            ty,
            debug_name,
            mutable,
            region: self.region_depth > 0,
        });
        Local(id)
    }

    /// `ty` with every `fn(..)` it names typed `Fn(..)`.
    ///
    /// The checker types a closure literal `fn(..)`, the raw code-pointer
    /// shape, which owns nothing. A callable value in a body is the counted
    /// environment every callable slot holds, so a local, and every container
    /// or carrier it holds callables in, is typed as one. The one local that
    /// holds a raw function name is retyped by [`Self::record_fn_name`].
    pub(crate) fn env_callable_ty(&mut self, ty: Ty) -> Ty {
        let kind = self.tcx.kind_of(ty).clone();
        let folded = match kind {
            TyKind::FnPtr(sig) => TyKind::FnTrait(sig),
            TyKind::Ref { inner, mutability } => TyKind::Ref {
                inner: self.env_callable_ty(inner),
                mutability,
            },
            TyKind::Vec(elem) => TyKind::Vec(self.env_callable_ty(elem)),
            TyKind::Slice(elem) => TyKind::Slice(self.env_callable_ty(elem)),
            TyKind::Iterator(elem) => TyKind::Iterator(self.env_callable_ty(elem)),
            TyKind::Sender(elem) => TyKind::Sender(self.env_callable_ty(elem)),
            TyKind::Receiver(elem) => TyKind::Receiver(self.env_callable_ty(elem)),
            TyKind::JoinHandle(elem) => TyKind::JoinHandle(self.env_callable_ty(elem)),
            TyKind::Array { elem, len } => TyKind::Array {
                elem: self.env_callable_ty(elem),
                len,
            },
            TyKind::Tuple(elems) => {
                TyKind::Tuple(elems.iter().map(|e| self.env_callable_ty(*e)).collect())
            }
            TyKind::HashMap {
                key,
                value,
                ordered,
            } => TyKind::HashMap {
                key: self.env_callable_ty(key),
                value: self.env_callable_ty(value),
                ordered,
            },
            TyKind::Adt { def, substs } => {
                let args: Vec<Ty> = substs
                    .types()
                    .iter()
                    .map(|t| self.env_callable_ty(*t))
                    .collect();
                if args.as_slice() == substs.types() {
                    return ty;
                }
                TyKind::Adt {
                    def,
                    substs: gossamer_types::Substs::from_types(args),
                }
            }
            _ => return ty,
        };
        let folded = self.tcx.intern(folded);
        if folded == ty { ty } else { folded }
    }

    /// Records that `local` holds a function's name or code address rather
    /// than a callable environment, typing it as the raw code-pointer shape.
    pub(crate) fn record_fn_name(&mut self, local: Local, name: String) {
        if let TyKind::FnTrait(sig) = self.tcx.kind_of(self.locals[local.0 as usize].ty).clone() {
            self.locals[local.0 as usize].ty = self.tcx.intern(TyKind::FnPtr(sig));
        }
        self.local_fn_name.insert(local, name);
    }

    /// Registers the copy layout of each concrete instantiation of a generic
    /// struct `ty` holds, itself or as a carrier's payload. A struct literal
    /// registers its type's layout as it is built, but a generic constructor
    /// builds only the generic type; its instantiations are lowered later, so
    /// a body using one would otherwise be lowered before the layout exists,
    /// and its drop passes would read the value as a different shape than the
    /// code generator stores it as.
    fn register_instantiated_layouts(&mut self, ty: Ty) {
        let mut tys = vec![ty];
        if let TyKind::Adt { def, substs } = self.tcx.kind_of(ty)
            && (def.local == u32::MAX || def.local == u32::MAX - 1)
        {
            tys.extend(substs.types().iter().copied());
        }
        for t in tys {
            if let TyKind::Adt { def, substs } = self.tcx.kind_of(t)
                && def.local < u32::MAX - 64
                && !substs.types().is_empty()
                && !crate::monomorph::ty_contains_param(self.tcx, t)
                && self.inline_aggregate_field_tys(t).is_some()
            {
                let _ = self.ensure_aggr_copy_meta(t);
            }
        }
    }

    pub(crate) fn fresh(&mut self, ty: Ty) -> Local {
        self.push_local(ty, None, false)
    }

    pub(crate) fn bind_local(&mut self, name: &str, local: Local) {
        self.named_locals.insert(local);
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name.to_string(), local);
        }
    }

    pub(crate) fn lookup_local(&self, name: &str) -> Option<Local> {
        for scope in self.scopes.iter().rev() {
            if let Some(local) = scope.get(name) {
                return Some(*local);
            }
        }
        None
    }

    /// The local a path names: only a single-segment path can name one. A
    /// module-anchored path (`text::layout::COUNT`) starts with a module,
    /// whatever local shares that module's name.
    pub(crate) fn path_local(&self, segments: &[Ident]) -> Option<Local> {
        match segments {
            [only] => self.lookup_local(&only.name),
            _ => None,
        }
    }

    pub(crate) fn bind_reference_alias(&mut self, name: &str, local: Local) {
        if let Some(scope) = self.reference_aliases.last_mut() {
            scope.insert(name.to_string(), local);
        }
    }

    pub(crate) fn reference_alias_local(&self, name: &str) -> Option<Local> {
        for (scope, aliases) in self
            .scopes
            .iter()
            .rev()
            .zip(self.reference_aliases.iter().rev())
        {
            if scope.contains_key(name) {
                return aliases.get(name).copied();
            }
        }
        None
    }

    pub(crate) fn rebind_reference_alias(&mut self, name: &str, local: Local) -> bool {
        for (scope, aliases) in self
            .scopes
            .iter_mut()
            .rev()
            .zip(self.reference_aliases.iter_mut().rev())
        {
            if scope.contains_key(name) {
                if aliases.contains_key(name) {
                    scope.insert(name.to_string(), local);
                    aliases.insert(name.to_string(), local);
                    return true;
                }
                return false;
            }
        }
        false
    }

    pub(crate) fn push_scope(&mut self) {
        self.scopes.push(HashMap::new());
        self.reference_aliases.push(HashMap::new());
    }

    pub(crate) fn pop_scope(&mut self) {
        self.scopes.pop();
        self.reference_aliases.pop();
    }

    /// Lowers the expressions in a defer frame in LIFO (reverse-registration)
    /// order for their side effects. A frame is emitted at every edge that
    /// leaves its block.
    ///
    /// An exit edge leaves the code lowered after it inside every region its
    /// defers close; the block that opened a region closes it for the
    /// lowering at its own end (see `lower_block`).
    pub(crate) fn emit_defer_frame(&mut self, frame_idx: usize) {
        let frame = self.defer_stack.get(frame_idx).cloned().unwrap_or_default();
        let region_depth = self.region_depth;
        for (expr_idx, (_, expr)) in frame.iter().enumerate().rev() {
            if self.current.is_none() {
                break;
            }
            self.mark_defer_running(frame_idx, expr_idx, expr.span);
            let _ = self.lower_expr(expr);
        }
        self.region_depth = region_depth;
    }

    /// Emits every defer frame at index `>= from_depth`, innermost block first,
    /// without removing them - the owning `lower_block` calls pop their frames
    /// as control unwinds. `return` passes `0` (all frames); `break`/`continue`
    /// pass the target loop's `defer_depth` (only the frames inside the loop).
    pub(crate) fn emit_defers_above(&mut self, from_depth: usize) {
        let depth = self.defer_stack.len();
        let running = self.running_defers.len();
        for i in (from_depth..depth).rev() {
            self.emit_defer_frame(i);
        }
        self.finish_defer_edge(running);
    }

    pub(crate) fn new_block(&mut self, span: Span) -> BlockId {
        let id = BlockId(u32::try_from(self.blocks.len()).expect("block overflow"));
        self.blocks.push(BasicBlock {
            id,
            stmts: Vec::new(),
            terminator: Terminator::Unreachable,
            span,
            terminator_span: None,
            terminator_inlined: None,
        });
        id
    }

    pub(crate) fn set_current(&mut self, block: BlockId) {
        self.current = Some(block);
    }

    pub(crate) fn current_block(&mut self) -> &mut BasicBlock {
        let id = self.current.expect("no current block").0 as usize;
        &mut self.blocks[id]
    }

    pub(crate) fn emit_assign(&mut self, place: Place, rvalue: Rvalue, span: Span) {
        if self.current.is_none() {
            return;
        }
        if let Some(block) = self.current {
            self.carrier_reads.record(block.0 as usize, &place, &rvalue);
        }
        let stmt = Statement {
            kind: StatementKind::Assign { place, rvalue },
            span,
            inlined: None,
        };
        self.current_block().stmts.push(stmt);
    }

    /// Emits a [`StatementKind::StaticStore`] writing `value` into the
    /// `static mut` cell `target`.
    pub(crate) fn emit_static_store(
        &mut self,
        target: crate::ir::StaticRef,
        mut value: Operand,
        span: Span,
    ) {
        if self.current.is_none() {
            return;
        }
        let _ = self.ensure_aggr_copy_meta(target.ty);
        // Persistent value containers own independent stores. Keep the
        // source frame's cleanup, and transfer this fresh copy to the cell.
        let clone = crate::value_ownership_fields(self.tcx, target.ty)
            .into_iter()
            .find(|field| field.path.is_empty())
            .and_then(|field| match field.release {
                "gos_rt_vec_free" | "gos_rt_bheap_field_release" => Some("gos_rt_vec_clone"),
                "gos_rt_map_field_release" => Some("gos_rt_map_clone"),
                "gos_rt_set_field_release" => Some("gos_rt_set_clone"),
                "gos_rt_deque_field_release" => Some("gos_rt_deque_clone"),
                _ => None,
            });
        if let Some(name) = clone {
            let owned = self.fresh(target.ty);
            self.emit_assign(
                Place::local(owned),
                Rvalue::CallIntrinsic {
                    name,
                    args: vec![value],
                },
                span,
            );
            value = Operand::Copy(Place::local(owned));
        }
        // Every goroutine reads a static, so the counted values it holds
        // switch to atomic counting before the cell publishes them.
        let held = match &value {
            Operand::Copy(place) if place.projection.is_empty() => place.local,
            _ => {
                let held = self.fresh(target.ty);
                self.emit_assign(Place::local(held), Rvalue::Use(value), span);
                held
            }
        };
        self.emit_mark_shared_if_rc(held, span);
        let value = Operand::Copy(Place::local(held));
        let stmt = Statement {
            kind: StatementKind::StaticStore { target, value },
            span,
            inlined: None,
        };
        self.current_block().stmts.push(stmt);
    }

    pub(crate) fn auto_deref_cell(&mut self, local: Local, span: Span) -> Local {
        let Some(kind) = self.local_runtime_kind.get(&local).copied() else {
            return local;
        };
        let (helper, dest_ty): (&'static str, Ty) = match kind {
            "flag::Cell::String" => ("gos_rt_flag_cell_load_str", self.tcx.string_ty()),
            "flag::Cell::Int" | "flag::Cell::Uint" => (
                "gos_rt_flag_cell_load_i64",
                self.tcx.int_ty(gossamer_types::IntTy::I64),
            ),
            // A duration cell's backing repr is the same `i64`-of-ms, but
            // its element type is the transparent `time::Duration` newtype
            // so the method-form accessors (`cell.as_millis()`) dispatch on
            // the receiver's static type. Duration normalizes back to i64
            // in `push_local` and unifies with `Int`, so arithmetic and
            // comparison on a deref'd duration cell are unaffected.
            "flag::Cell::Duration" => ("gos_rt_flag_cell_load_i64", self.tcx.duration_ty()),
            "flag::Cell::Bool" => ("gos_rt_flag_cell_load_bool", self.tcx.bool_ty()),
            "flag::Cell::Float" => (
                "gos_rt_flag_cell_load_f64",
                self.tcx.float_ty(gossamer_types::FloatTy::F64),
            ),
            _ => return local,
        };
        let dest = self.fresh(dest_ty);
        self.emit_assign(
            Place::local(dest),
            Rvalue::CallIntrinsic {
                name: helper,
                args: vec![Operand::Copy(Place::local(local))],
            },
            span,
        );
        dest
    }

    /// Convert a `char`-typed string-method needle to a one-char
    /// `String` via `gos_rt_char_to_str`. The `gos_rt_str_*` helpers
    /// read the needle as a `*const c_char`; a bare `char` lowers to an
    /// i32 codepoint, so passing it raw makes the helper dereference
    /// the codepoint as a pointer. Non-`char` args pass through.
    pub(crate) fn coerce_char_arg_to_str(&mut self, local: Local, span: Span) -> Local {
        let mut t = self.locals[local.0 as usize].ty;
        while let gossamer_types::TyKind::Ref { inner, .. } = self.tcx.kind_of(t) {
            t = *inner;
        }
        if !matches!(self.tcx.kind_of(t), gossamer_types::TyKind::Char) {
            return local;
        }
        let string_ty = self.tcx.string_ty();
        let dest = self.fresh(string_ty);
        let next = self.new_block(span);
        self.terminate(Terminator::Call {
            callee: Operand::Const(ConstValue::Str("gos_rt_char_to_str".to_string())),
            args: vec![Operand::Copy(Place::local(local))],
            destination: Place::local(dest),
            target: Some(next),
        });
        self.set_current(next);
        dest
    }

    pub(crate) fn terminate(&mut self, terminator: Terminator) {
        if self.current.is_some() {
            let span = self.fn_span;
            // A `&mut self` call on a scalar receiver borrowed a slot the
            // backend materialised for it. The callee wrote through that
            // slot, so the receiver's place is reloaded from it on the way
            // out - the block the call continues into is this call's own and
            // still empty, so the reload lands ahead of everything that reads
            // the receiver again.
            let reload = match &terminator {
                Terminator::Call {
                    args,
                    target: Some(target),
                    ..
                } => match args.first() {
                    Some(Operand::Copy(place)) if place.projection.is_empty() => self
                        .mut_receiver_reloads
                        .remove(&place.local)
                        .map(|dest| (*target, dest, place.local)),
                    _ => None,
                },
                _ => None,
            };
            let write_backs: Vec<(BlockId, Local, Local)> = match &terminator {
                Terminator::Call {
                    args,
                    target: Some(target),
                    ..
                } if !self.array_write_backs.is_empty() => args
                    .iter()
                    .filter_map(|arg| match arg {
                        Operand::Copy(place) if place.projection.is_empty() => {
                            self.array_write_backs.remove(&place.local)
                        }
                        _ => None,
                    })
                    .map(|(copy, array)| (*target, copy, array))
                    .collect(),
                _ => Vec::new(),
            };
            if let Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                args,
                ..
            } = &terminator
                && matches!(
                    name.as_str(),
                    "gos_rt_chan_send" | "gos_rt_chan_try_send" | "gos_rt_chan_send_select_arm"
                )
                && let Some(Operand::Copy(value)) = args.get(1)
                && value.projection.is_empty()
            {
                let value_ty = self.locals[value.local.0 as usize].ty;
                self.ensure_sent_aggregate_meta(value_ty);
            }
            // A runtime call answering a counted pair (`accept`'s stream and
            // peer, `temp_file`'s file and path) hands over a copy blob, so
            // the payload type carries the copy layout every frame holding
            // one reads its ownership from: a function that returns the
            // carrier and the caller that takes it agree it is a holder.
            if let Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                destination,
                ..
            } = &terminator
                && gossamer_abi::answers_counted_payload(name)
                && destination.projection.is_empty()
                && let gossamer_types::TyKind::Adt { def, substs } = self
                    .tcx
                    .kind_of(self.locals[destination.local.0 as usize].ty)
                    .clone()
                && (def.local == u32::MAX || def.local == u32::MAX - 1)
                && let Some(payload) = substs.types().first().copied()
                && matches!(self.tcx.kind_of(payload), gossamer_types::TyKind::Tuple(_))
            {
                let _ = self.ensure_aggr_copy_meta(payload);
            }
            // A container read of an element wider than a word hands over a
            // counted copy of it, freed like one the program built.
            if let Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                destination,
                ..
            } = &terminator
                && gossamer_abi::answers_counted_element(name)
                && destination.projection.is_empty()
                && let Some(payload) =
                    self.enum_payload_ty(self.locals[destination.local.0 as usize].ty, 0)
                && (self.is_result_or_option_adt(payload) || self.tcx.is_flat_enum_ty(payload))
            {
                let _ = self.ensure_aggr_copy_meta(payload);
                let _ = self.ensure_aggr_struct_meta(payload);
                self.ensure_map_carrier_box_meta(payload);
            }
            let terminator_span = self.expr_span;
            let block = self.current_block();
            block.terminator = terminator;
            block.terminator_span = Some(terminator_span);
            let _ = span;
            if let Some((target, dest, ref_local)) = reload {
                let stmt = crate::ir::Statement {
                    kind: crate::ir::StatementKind::Assign {
                        place: Place::local(dest),
                        rvalue: Rvalue::Use(Operand::Copy(Place {
                            local: ref_local,
                            projection: vec![crate::ir::Projection::Deref],
                        })),
                    },
                    span,
                    inlined: None,
                };
                self.blocks[target.0 as usize].stmts.insert(0, stmt);
            }
            for (target, copy, array) in write_backs {
                let unit = self.tcx.unit();
                let dest = self.fresh(unit);
                let stmt = crate::ir::Statement {
                    kind: crate::ir::StatementKind::Assign {
                        place: Place::local(dest),
                        rvalue: Rvalue::CallIntrinsic {
                            name: "gos_rt_vec_store_to_arr",
                            args: vec![
                                Operand::Copy(Place::local(copy)),
                                Operand::Copy(Place::local(array)),
                            ],
                        },
                    },
                    span,
                    inlined: None,
                };
                self.blocks[target.0 as usize].stmts.insert(0, stmt);
            }
        }
        self.current = None;
    }

    /// The counted value a one-word aggregate holds as its only leaf: a
    /// `Vec` or an RC-managed value reached through single-field structs and
    /// one-element tuples.
    fn one_word_counted_leaf(&self, ty: Ty) -> Option<(Ty, Vec<u32>)> {
        use gossamer_types::TyKind;
        let mut at = ty;
        let mut path = Vec::new();
        while self.is_inline_aggregate_ty(at) && self.type_slot_bytes(at) == 8 {
            let fields: Vec<Ty> = match self.tcx.kind_of(at) {
                TyKind::Adt { def, substs } => self.tcx.adt_field_tys(*def, substs)?.to_vec(),
                TyKind::Tuple(elems) => elems.clone(),
                _ => return None,
            };
            let [only] = fields.as_slice() else {
                return None;
            };
            at = *only;
            path.push(0);
        }
        if path.is_empty() {
            return None;
        }
        let counted = matches!(self.tcx.kind_of(at), TyKind::Vec(_) | TyKind::Slice(_))
            || (self.tcx.is_rc_managed(at) && !self.tcx.is_weak_ty(at));
        counted.then_some((at, path))
    }

    /// The part of a drop description's symbol that spells its child entries.
    pub(crate) fn layout_suffix(child_entries: &[i64]) -> String {
        child_entries.iter().fold(String::new(), |mut out, entry| {
            use std::fmt::Write as _;
            // Writing to a `String` cannot fail.
            let _ = write!(out, "_{entry:x}");
            out
        })
    }

    /// Registers the child layout of a lifted closure's environment and
    /// answers the codegen symbol naming it.
    ///
    /// Word 0 holds the lifted body's address and is never a child, so
    /// capture `i` is word `i + 1`. The record shape is the one an enum
    /// variant uses, so release walks it with the machinery already in
    /// place.
    fn register_closure_env_meta(&mut self, name: &str, child_entries: &[i64]) -> String {
        use gossamer_abi::rc::RC_KIND_STRUCT;
        let sanitised: String = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        // Each instantiation of a generic closure captures values of its own
        // types, so the layout is part of the name: two layouts never share
        // one symbol.
        let layout = Self::layout_suffix(child_entries);
        let symbol = format!("gos_rc_meta_closure_{sanitised}{layout}");
        let mut blob = vec![RC_KIND_STRUCT, 1, 0, child_entries.len() as i64];
        blob.extend_from_slice(child_entries);
        self.tcx.register_rc_meta(symbol.clone(), blob);
        symbol
    }

    pub(crate) fn lower_lifted_closure(
        &mut self,
        name: &Ident,
        captures: &[HirExpr],
        ty: Ty,
        span: Span,
    ) -> Option<Local> {
        use gossamer_abi::rc::{RC_CHILD_KIND_SHIFT, RC_CHILD_VEC};

        // Lower the captures first: the environment owns a share of every
        // RC-managed one, so its child layout is decided by their types.
        let mut capture_locals = Vec::with_capacity(captures.len());
        let mut vec_captures = vec![false; captures.len()];
        let mut capture_words: Vec<i64> = Vec::with_capacity(captures.len());
        let mut wide_captures = vec![false; captures.len()];
        let mut blob_captures = vec![false; captures.len()];
        // The leaf of a one-word aggregate capture the environment takes a
        // share of: its field path and whether it is a `Vec`.
        let mut leaf_captures: Vec<Option<(Vec<u32>, bool)>> = vec![None; captures.len()];
        // The retain that gives the environment its own share of a captured
        // map, set, deque, or heap.
        let mut handle_retains: Vec<Option<&'static str>> = vec![None; captures.len()];
        let mut child_entries: Vec<i64> = Vec::new();
        // Word 0 holds the body's address; each capture follows in as many
        // words as its value takes, as the lifted body's prologue reads them.
        let mut next_word = 1i64;
        for (i, cap) in captures.iter().enumerate() {
            let captured = self.lower_expr(cap)?;
            // The closure may outlive the method whose `self` it captures, so
            // the environment stores the value rather than the reference.
            let mut value_local = if matches!(self.tcx.kind_of(cap.ty), TyKind::Ref { .. }) {
                captured
            } else {
                self.read_shared_reference(captured, span)
            };
            let value_ty = self.locals[value_local.0 as usize].ty;
            let word = next_word;
            // The closure's body reads this capture back by offset, where
            // nothing else says the word is a handle the checker typed as
            // its contents.
            if let Some(kind) = self.local_runtime_kind.get(&value_local).copied()
                && super::stmt::is_collapsed_handle_kind(kind)
            {
                self.tcx
                    .record_lifted_capture_kind(&name.name, word * 8, kind);
            }
            let wide = self.tcx.is_two_word_value(value_ty);
            next_word += if wide || self.tcx.is_wide_int(value_ty) {
                2
            } else {
                1
            };
            capture_words.push(word);
            wide_captures[i] = wide;
            if wide {
                // An `Option` / `Result` / inline enum takes both of its
                // words, and the environment holds a share of the payload
                // the gated arm names, given back at its death.
                if let Some(gate) = self.carrier_blob_gate(value_ty) {
                    use gossamer_abi::rc::rc_child_blob_kind;
                    child_entries
                        .push((rc_child_blob_kind(gate) << RC_CHILD_KIND_SHIFT) | (word + 1));
                    blob_captures[i] = true;
                }
                child_entries.extend(crate::lower::helpers::carrier_heap_child_entries(
                    self.tcx, value_ty, word,
                ));
            } else if self.is_inline_aggregate_ty(value_ty) && self.type_slot_bytes(value_ty) > 8 {
                // A multi-slot aggregate travels in its word as a box. The box
                // carries the aggregate's child meta and holds a share of each
                // counted field, so the environment owns it as an RC child and
                // every walk over the environment (release, teardown, sharing)
                // reaches those fields through it.
                value_local = self.box_aggregate_payload(value_local, value_ty, span);
                child_entries.push(word);
            } else if let Some((leaf, path)) = self.one_word_counted_leaf(value_ty) {
                // A one-word aggregate (`struct Order { order: Vec<i64> }`)
                // travels as its single counted leaf, so the environment
                // owns that leaf as it would the leaf captured alone.
                let vector = matches!(
                    self.tcx.kind_of(leaf),
                    gossamer_types::TyKind::Vec(_) | gossamer_types::TyKind::Slice(_)
                );
                if vector {
                    child_entries.push(word | (RC_CHILD_VEC << RC_CHILD_KIND_SHIFT));
                } else {
                    child_entries.push(word);
                }
                leaf_captures[i] = Some((path, vector));
            } else if self.tcx.is_weak_ty(value_ty) {
                // The store takes a weak share, which the environment gives
                // back at its death; it never owns the target.
                child_entries.push(word | (gossamer_abi::rc::RC_CHILD_WEAK << RC_CHILD_KIND_SHIFT));
            } else if self.tcx.is_rc_managed(value_ty) {
                child_entries.push(word);
            } else if matches!(
                self.tcx.kind_of(value_ty),
                gossamer_types::TyKind::Vec(_) | gossamer_types::TyKind::Slice(_)
            ) {
                child_entries.push(word | (RC_CHILD_VEC << RC_CHILD_KIND_SHIFT));
                vec_captures[i] = true;
            } else if matches!(
                self.tcx.kind_of(value_ty),
                gossamer_types::TyKind::JsonValue
            ) {
                // The environment gets a new handle and frees it when it dies.
                value_local = self.own_json_handle(value_local, span);
                child_entries.push(word | (gossamer_abi::rc::RC_CHILD_JSON << RC_CHILD_KIND_SHIFT));
            } else if let Some((kind, retain)) = self
                .shared_handle_capture(cap.ty)
                .or_else(|| self.shared_handle_capture(value_ty))
            {
                // The closure names the frame's own table, so the environment
                // holds a share of it beside the frame's and gives that back
                // at its death; either may outlive the other.
                child_entries.push(word | (kind << RC_CHILD_KIND_SHIFT));
                handle_retains[i] = Some(retain);
            }
            capture_locals.push(value_local);
        }
        // A closure capturing nothing the environment must release takes the
        // empty symbol, which lowers to a null meta pointer the runtime
        // treats as a leaf.
        let meta_symbol = if child_entries.is_empty() {
            String::new()
        } else {
            self.register_closure_env_meta(&name.name, &child_entries)
        };

        // Only the environment carries the closure's own type, so that type
        // says "owns a reference-counted environment" and the drop passes can
        // reclaim it from that alone. The sizes, offsets, body address, and
        // store sinks around it are plain words and say so.
        let i64_ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
        let unit_ty = self.tcx.unit();
        let size = i128::from(next_word * 8);
        let size_local = self.fresh(i64_ty);
        self.emit_assign(
            Place::local(size_local),
            Rvalue::Use(Operand::Const(ConstValue::Int(size))),
            span,
        );
        // The environment is the callable's carrying form, so it takes the
        // type that says an environment is owned here. A bare `fn` pointer
        // type names an address with nothing to reclaim, and reading this
        // allocation as one would leave it to leak.
        let env_ty = match self.tcx.kind_of(ty) {
            gossamer_types::TyKind::FnPtr(sig) => {
                let sig = sig.clone();
                self.tcx.intern(gossamer_types::TyKind::FnTrait(sig))
            }
            _ => ty,
        };
        let env_local = self.fresh(env_ty);
        self.emit_assign(
            Place::local(env_local),
            Rvalue::CallIntrinsic {
                name: "gos_rc_alloc",
                args: vec![
                    Operand::Copy(Place::local(size_local)),
                    Operand::Const(ConstValue::Str(meta_symbol)),
                ],
            },
            span,
        );
        let fn_addr_local = self.fresh(i64_ty);
        self.emit_assign(
            Place::local(fn_addr_local),
            Rvalue::CallIntrinsic {
                name: "gos_fn_addr",
                args: vec![Operand::Const(ConstValue::Str(name.name.clone()))],
            },
            span,
        );
        let zero_offset_local = self.fresh(i64_ty);
        self.emit_assign(
            Place::local(zero_offset_local),
            Rvalue::Use(Operand::Const(ConstValue::Int(0))),
            span,
        );
        let sink = self.fresh(unit_ty);
        self.emit_assign(
            Place::local(sink),
            Rvalue::CallIntrinsic {
                name: "gos_store",
                args: vec![
                    Operand::Copy(Place::local(env_local)),
                    Operand::Copy(Place::local(zero_offset_local)),
                    Operand::Copy(Place::local(fn_addr_local)),
                ],
            },
            span,
        );
        for (i, value_local) in capture_locals.into_iter().enumerate() {
            let offset = capture_words[i] * 8;
            let offset_local = self.fresh(i64_ty);
            self.emit_assign(
                Place::local(offset_local),
                Rvalue::Use(Operand::Const(ConstValue::Int(i128::from(offset)))),
                span,
            );
            // The environment's own share of a Vec capture. An RC-managed
            // capture is retained by the store, which the drop pass reads as
            // an acquisition; a Vec carries its count outside the RC header,
            // so its share is taken here, exactly as an enum payload's is.
            // The environment's own share of a one-word aggregate's leaf,
            // which the store of the aggregate's word does not take.
            if let Some((path, vector)) = &leaf_captures[i] {
                let retain_dest = self.fresh(unit_ty);
                self.emit_assign(
                    Place::local(retain_dest),
                    Rvalue::CallIntrinsic {
                        name: if *vector {
                            "gos_rt_vec_retain"
                        } else {
                            "gos_rt_rc_retain"
                        },
                        args: vec![Operand::Copy(Place {
                            local: value_local,
                            projection: path
                                .iter()
                                .map(|f| crate::ir::Projection::Field(*f))
                                .collect(),
                        })],
                    },
                    span,
                );
            }
            if let Some(retain) = handle_retains[i] {
                let retain_dest = self.fresh(unit_ty);
                self.emit_assign(
                    Place::local(retain_dest),
                    Rvalue::CallIntrinsic {
                        name: retain,
                        args: vec![Operand::Copy(Place::local(value_local))],
                    },
                    span,
                );
            }
            if vec_captures[i] {
                let retain_dest = self.fresh(unit_ty);
                self.emit_assign(
                    Place::local(retain_dest),
                    Rvalue::CallIntrinsic {
                        name: "gos_rt_vec_retain",
                        args: vec![Operand::Copy(Place::local(value_local))],
                    },
                    span,
                );
            }
            let sink = self.fresh(unit_ty);
            let wide_int = self.tcx.is_wide_int(self.locals[value_local.0 as usize].ty);
            self.emit_assign(
                Place::local(sink),
                Rvalue::CallIntrinsic {
                    name: if wide_captures[i] || wide_int {
                        "gos_store_i128"
                    } else {
                        "gos_store"
                    },
                    args: vec![
                        Operand::Copy(Place::local(env_local)),
                        Operand::Copy(Place::local(offset_local)),
                        Operand::Copy(Place::local(value_local)),
                    ],
                },
                span,
            );
            // The environment's shares of a two-word capture's payload: the
            // enclosing scope keeps its own, and the child entries above
            // give these back.
            if wide_captures[i] {
                let value_ty = self.locals[value_local.0 as usize].ty;
                if blob_captures[i] {
                    let dest = self.fresh(unit_ty);
                    self.emit_assign(
                        Place::local(dest),
                        Rvalue::CallIntrinsic {
                            name: "gos_rt_option_slot_retain",
                            args: vec![Operand::Copy(Place::local(value_local))],
                        },
                        span,
                    );
                }
                if let Some(crate::lower::helpers::FieldRcKind::Carrier { ok, err }) =
                    crate::lower::helpers::carrier_field_kind(self.tcx, value_ty)
                {
                    let dest = self.fresh(unit_ty);
                    self.emit_assign(
                        Place::local(dest),
                        Rvalue::CallIntrinsic {
                            name: "gos_rt_result_payload_retain",
                            args: vec![
                                Operand::Copy(Place::local(value_local)),
                                Operand::Const(ConstValue::Int(i128::from(ok))),
                                Operand::Const(ConstValue::Int(i128::from(err))),
                            ],
                        },
                        span,
                    );
                }
            }
        }
        self.local_closure.insert(env_local, name.name.clone());
        Some(env_local)
    }

    /// Whether `ty` is an `Option` or a `Result` whose first payload is a
    /// `json::Value`.
    pub(crate) fn carries_json(&self, ty: Ty) -> bool {
        matches!(self.tcx.kind_of(ty), gossamer_types::TyKind::Adt { def, substs }
        if (def.local == u32::MAX || def.local == u32::MAX - 1)
            && substs.types().first().is_some_and(|payload| matches!(
                self.tcx.kind_of(*payload),
                gossamer_types::TyKind::JsonValue
            )))
    }

    /// `value`, a `json::Value` or a carrier of one, with a new handle for a
    /// closure environment or an enum node.
    pub(crate) fn own_json_handle(&mut self, value: Local, span: Span) -> Local {
        let ty = self.locals[value.0 as usize].ty;
        let own = self.fresh(ty);
        let name = if matches!(self.tcx.kind_of(ty), gossamer_types::TyKind::JsonValue) {
            "gos_rt_json_clone"
        } else {
            "gos_rt_json_own_payload"
        };
        self.emit_assign(
            Place::local(own),
            Rvalue::CallIntrinsic {
                name,
                args: vec![Operand::Copy(Place::local(value))],
            },
            span,
        );
        own
    }

    /// The child kind and retain for a value stored in a closure's
    /// environment or an enum node that is reached through a handle that carries an owner count of its own rather than
    /// an RC header: a map, a set, a deque, or a heap.
    pub(crate) fn shared_handle_capture(&self, ty: Ty) -> Option<(i64, &'static str)> {
        use crate::lower::helpers::HandleContainer;
        use gossamer_abi::rc::{RC_CHILD_DEQUE, RC_CHILD_HEAP, RC_CHILD_MAP, RC_CHILD_SET};
        if matches!(self.tcx.kind_of(ty), gossamer_types::TyKind::HashMap { .. }) {
            return Some((RC_CHILD_MAP, "gos_rt_map_retain"));
        }
        Some(
            match crate::lower::helpers::handle_container(self.tcx, ty)? {
                HandleContainer::Set => (RC_CHILD_SET, "gos_rt_set_retain"),
                HandleContainer::Deque => (RC_CHILD_DEQUE, "gos_rt_deque_retain"),
                HandleContainer::Heap => (RC_CHILD_HEAP, "gos_rt_vec_retain"),
            },
        )
    }

    pub(crate) fn receiver_local_from_path(&self, expr: &HirExpr) -> Option<Local> {
        if let HirExprKind::Path { segments, .. } = &expr.kind {
            return self.path_local(segments);
        }
        None
    }

    pub(crate) fn peek_collection_type(&self, expr: &HirExpr) -> Option<Ty> {
        let mut ty = self.peek_struct_type(expr)?;
        while let gossamer_types::TyKind::Ref { inner, .. } = self.tcx.kind_of(ty) {
            ty = *inner;
        }
        match self.tcx.kind_of(ty) {
            gossamer_types::TyKind::Vec(_)
            | gossamer_types::TyKind::Slice(_)
            | gossamer_types::TyKind::Array { .. } => Some(ty),
            _ => None,
        }
    }

    pub(crate) fn peek_struct_type(&self, expr: &HirExpr) -> Option<Ty> {
        self.peek_struct_type_with_depth(expr, 0)
    }

    pub(crate) fn peek_struct_type_with_depth(&self, expr: &HirExpr, depth: u32) -> Option<Ty> {
        const MAX_PEEK_DEPTH: u32 = 16;
        if depth >= MAX_PEEK_DEPTH {
            // Surface the cap during compiler development so a
            // genuine depth-bomb HIR shape doesn't silently fall
            // through to the runtime-dispatch path.
            eprintln!(
                "gossamer-mir: peek_struct_type recursion cap reached ({MAX_PEEK_DEPTH}) - falling back to runtime dispatch"
            );
            return None;
        }
        if let Some(local) = self.receiver_local_from_path(expr) {
            return Some(self.locals[local.0 as usize].ty);
        }
        if !matches!(self.tcx.kind_of(expr.ty), gossamer_types::TyKind::Var(_)) {
            return Some(expr.ty);
        }
        if let HirExprKind::Field {
            receiver: parent,
            name,
        } = &expr.kind
        {
            let parent_ty = self.peek_struct_type_with_depth(parent, depth + 1)?;
            let mut peeled = parent_ty;
            while let gossamer_types::TyKind::Ref { inner, .. } = self.tcx.kind_of(peeled) {
                peeled = *inner;
            }
            if let gossamer_types::TyKind::Adt { def, .. } = self.tcx.kind_of(peeled) {
                let sname = self.struct_defs.get(def)?;
                let order = self.structs.get(sname)?;
                let pos = order.iter().position(|f| f == &name.name)?;
                let tys = self.tcx.struct_field_tys(*def)?;
                return tys.get(pos).copied();
            }
        }
        None
    }

    pub(crate) fn peek_method_chain_kind(&self, expr: &HirExpr) -> Option<gossamer_types::TyKind> {
        use gossamer_types::TyKind;
        match &expr.kind {
            HirExprKind::MethodCall { name, .. } => match name.name.as_str() {
                "len" | "count" | "find" | "byte_at" | "as_i64" | "to_int" | "abs" | "pow"
                | "signum" => Some(TyKind::Int(gossamer_types::IntTy::I64)),
                "to_string" | "trim" | "to_lowercase" | "to_uppercase" | "replace" | "repeat"
                | "as_str" | "clone_str" | "message" => Some(TyKind::String),
                "is_empty" | "contains" | "starts_with" | "ends_with" | "is_some" | "is_none"
                | "is_ok" | "is_err" => Some(TyKind::Bool),
                _ => None,
            },
            // `args[i].method()` - the receiver is an `Index`
            // projection whose HIR type can be `Var(_)` when
            // multi-module typeck loses contact with the element
            // kind (single-file builds resolve `args[i]` to
            // `String` and never hit this arm). Pull the base
            // local's MIR-pinned type and unwrap one Vec / Slice /
            // Array layer to surface the concrete element kind.
            // Without this, `args[i].len()` falls through the
            // `len` dispatch's default arm to `gos_rt_arr_len`,
            // which reads a Vec header out of a `*const c_char`
            // string pointer and crashes inside `mov (%rdi),%rax`.
            HirExprKind::Index { base, .. } => {
                let base_local = self.receiver_local_from_path(base)?;
                let mut base_ty = self.locals[base_local.0 as usize].ty;
                while let TyKind::Ref { inner, .. } = self.tcx.kind_of(base_ty) {
                    base_ty = *inner;
                }
                let elem_ty = match self.tcx.kind_of(base_ty) {
                    TyKind::Vec(elem) | TyKind::Slice(elem) => *elem,
                    TyKind::Array { elem, .. } => *elem,
                    _ => return None,
                };
                let mut elem_kind = self.tcx.kind_of(elem_ty).clone();
                while let TyKind::Ref { inner, .. } = elem_kind {
                    elem_kind = self.tcx.kind_of(inner).clone();
                }
                if matches!(elem_kind, TyKind::Var(_)) {
                    return None;
                }
                Some(elem_kind)
            }
            // `<receiver>.<field>.method()` - the field's type is
            // resolvable from the receiver's local_struct (a known
            // stdlib or user struct registered in `self.structs`).
            // The HIR-level type on the field expression itself is
            // often a `Var` that lost contact with the field
            // declaration, so the typechecker route is
            // insufficient - but the structural lookup is.
            HirExprKind::Field { receiver, name } => {
                let recv_local = self.receiver_local_from_path(receiver)?;
                let struct_name = self.local_struct.get(&recv_local).cloned()?;
                let order = self.structs.get(&struct_name)?;
                let idx = order.iter().position(|f| f == name.name.as_str())?;
                // `stdlib_struct_shapes` only ships field names
                // today; tag the i-th field's `TyKind` from the
                // typechecker's struct-fields registry. Without
                // a typed registry we fall back to a default
                // i64 for the well-known counter / size fields
                // and String for the rest. Good enough for the
                // method-chain dispatch (`.to_string()` /
                // `.is_empty()` decisions).
                let bool_fields: &[&str] = &["is_dir", "is_file", "is_symlink", "is_empty"];
                let int_fields: &[&str] = &[
                    "size",
                    "modified_ms",
                    "len",
                    "code",
                    "status",
                    "year",
                    "month",
                    "day",
                    "hour",
                    "minute",
                    "second",
                ];
                let _ = idx;
                if bool_fields.contains(&name.name.as_str()) {
                    Some(TyKind::Bool)
                } else if int_fields.contains(&name.name.as_str()) {
                    Some(TyKind::Int(gossamer_types::IntTy::I64))
                } else {
                    Some(TyKind::String)
                }
            }
            _ => None,
        }
    }

    pub(crate) fn peek_define_deref_kind(&self, expr: &HirExpr) -> Option<gossamer_types::TyKind> {
        use gossamer_types::TyKind;
        let HirExprKind::Unary {
            op: HirUnaryOp::Deref,
            operand,
        } = &expr.kind
        else {
            return None;
        };
        let HirExprKind::Field {
            receiver,
            name: field_name,
        } = &operand.kind
        else {
            return None;
        };
        let receiver_local = self.receiver_local_from_path(receiver)?;
        let layout = self.local_define_layout.get(&receiver_local)?;
        let (_, cell_kind) = layout
            .iter()
            .find(|(long, _)| long == field_name.name.as_str())?;
        match *cell_kind {
            "flag::Cell::Int" | "flag::Cell::Uint" => Some(TyKind::Int(gossamer_types::IntTy::I64)),
            // The transparent Duration newtype keeps the accessor dispatch
            // on the cell's element type; its repr is still `i64`-of-ms.
            "flag::Cell::Duration" => Some(TyKind::Duration),
            "flag::Cell::Float" => Some(TyKind::Float(gossamer_types::FloatTy::F64)),
            "flag::Cell::Bool" => Some(TyKind::Bool),
            "flag::Cell::String" => Some(TyKind::String),
            _ => None,
        }
    }
}
