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
use gossamer_types::{Ty, TyCtxt};

use crate::ir::{
    BasicBlock, BinOp, BlockId, Body, ConstValue, Local, LocalDecl, Operand, Place, Rvalue,
    Statement, StatementKind, Terminator, UnOp,
};

use super::*;

use super::Builder;

impl<'a> Builder<'a> {
    pub(crate) fn lower_block(&mut self, block: &HirBlock) -> Option<Local> {
        // Function bodies begin with Builder's one root scope. Only nested
        // blocks may acquire an implicit lexical region: a function's result
        // is an externally visible escape boundary, while a nested block is
        // accepted only when its tail is Copy (checked by the analysis).
        // Never layer an automatic region inside a source-visible one.
        let lexical_region = self.scopes.len() > 1
            && self.region_depth == 0
            && matches!(
                crate::lower::helpers::LoopEligibility::new(&*self.tcx, self.region_effects)
                    .decide_lexical_block(block),
                crate::lower::helpers::RegionDecision::Region
            );
        if lexical_region {
            self.emit_region_call("gos_rt_arena_push", block.span);
            self.region_depth += 1;
            self.deferred_auto_region_collections.push(false);
        }
        // A region a statement of this block opens - `arena { }` is a block
        // that pushes one and defers its pop - ends with the block.
        let region_depth = self.region_depth;
        self.push_scope();
        self.defer_stack.push(Vec::new());
        // A block's cleanup points give back only the temporaries its own
        // statements made: a deferred block runs after its scope's answer is
        // built, which it must leave alone.
        let outer_statement_start = self.statement_locals_start;
        self.statement_locals_start = self.locals.len();
        for stmt in &block.stmts {
            if !is_cleanup_op(stmt) {
                self.statement_locals_start = self.locals.len();
            }
            self.lower_stmt(stmt);
            if self.current.is_none() {
                self.region_depth = region_depth;
                // Diverged mid-block (a `return` / `break` / `continue` inside
                // a statement). That construct already emitted the defers it
                // needed; drop this frame without re-emitting.
                self.pop_defer_frame(block.span);
                self.pop_scope();
                // Eligibility rejects all early exits, so this is defensive
                // only; keeping the pop here preserves the region stack if a
                // future lowering rule gains another diverging expression.
                self.end_auto_region(lexical_region, block.span);
                return None;
            }
        }
        self.statement_locals_start = outer_statement_start;
        let result = match block.tail.as_ref() {
            Some(tail) => self.lower_expr(tail),
            // Tail-less block whose flow didn't diverge yields the
            // unit value. Without this the caller (e.g. `lower_if`'s
            // else arm) sees `None` and skips the join `Goto`,
            // leaving the post-statement block with the default
            // `Unreachable` terminator - `let _ = fn_call()` as
            // the last statement of an else block crashed
            // compiled binaries with `ud2`.
            None => {
                if self.current.is_some() {
                    Some(self.lower_unit(block.span))
                } else {
                    None
                }
            }
        };
        // Block-scoped `defer`: on a normal (non-diverging) exit, run this
        // block's deferred expressions LIFO after the block's value is
        // computed. A diverging tail (e.g. `return`) leaves `current` None and
        // has already emitted the frames itself.
        let frame = self.defer_stack.last().cloned().unwrap_or_default();
        // Snapshot the block's value into a fresh local before the deferred
        // expressions run, so a defer that mutates a binding the tail names
        // (`{ defer t += 1; t }`) cannot change the value the block yields -
        // the value is the binding's state at the tail, not after the defer.
        let result = if self.current.is_some() && !frame.is_empty() {
            result.map(|r| {
                let ty = self.locals[r.0 as usize].ty;
                let snap = self.fresh(ty);
                self.emit_assign(
                    Place::local(snap),
                    Rvalue::Use(Operand::Copy(Place::local(r))),
                    block.span,
                );
                snap
            })
        } else {
            result
        };
        if self.current.is_some()
            && let Some(frame_idx) = self.defer_stack.len().checked_sub(1)
        {
            let running = self.running_defers.len();
            self.emit_defer_frame(frame_idx);
            self.finish_defer_edge(running);
        }
        self.pop_defer_frame(block.span);
        self.pop_scope();
        self.region_depth = region_depth;
        self.end_auto_region(lexical_region, block.span);
        if self.current.is_none() { None } else { result }
    }

    /// If `value` is the freshly-produced result of a call or inline enum
    /// constructor, rewrite that producer to write `binding` directly. The
    /// result temporary has no source-language identity and its only use is
    /// this binding, so copying it cannot be observed. This is ordinary return
    /// value copy elision, not ownership transfer between user bindings.
    ///
    /// Besides avoiding a redundant scalar or aggregate copy, direct binding
    /// is essential for aggregates containing Vec fields. Deep-cloning the Vec
    /// out of a fresh function result allocated a new non-region buffer on
    /// every loop iteration, while the dead temporary's region cleanup could
    /// not release that detached buffer.
    /// Re-points a fresh result (see `fresh_results`) at the binding it
    /// initialises.
    ///
    /// The result is a local no other name reads, so the binding can be that
    /// local rather than a copy of it. As a copy it would alias the result,
    /// and the frame could then free neither the values a loop replaced nor
    /// the one it kept.
    fn try_rebind_fresh_result(&mut self, value: Local, binding: Local) -> bool {
        if self.named_locals.contains(&value) || !self.fresh_results.remove(&value) {
            return false;
        }
        for block in &mut self.blocks {
            rename_local_in_block(block, value, binding);
        }
        self.carrier_reads.rename(value, binding);
        true
    }

    /// Re-points a call of one of the program's own functions at the binding
    /// it initialises when the binding's type holds a cleanup. The binding is
    /// then the answer's one holder, so the cleanup runs where the binding's
    /// block ends, not where a temporary copy of the answer is next replaced.
    fn try_rebind_scope_bound_call_result(&mut self, value: Local, binding: Local) -> bool {
        let binding_ty = self.locals[binding.0 as usize].ty;
        if self.named_locals.contains(&value)
            || self.locals[value.0 as usize].ty != binding_ty
            || !self.tcx.is_scope_bound(binding_ty)
            || !self.is_fresh_user_call_result(value)
        {
            return false;
        }
        for block in &mut self.blocks {
            rename_local_in_block(block, value, binding);
        }
        self.carrier_reads.rename(value, binding);
        true
    }

    fn try_rebind_ctor_call(&mut self, value: Local, binding: Local) -> bool {
        let Some(cur) = self.current else {
            return false;
        };
        // Only a fresh temporary may be re-pointed. Once a local is published
        // under a name it is that binding's own storage, and stealing the call
        // that defines it leaves the earlier name reading a slot nothing ever
        // writes - `let a = Vec::new()` followed by `let b = a` would hand `b`
        // the constructor and leave `a` uninitialised.
        if self.named_locals.contains(&value) {
            return false;
        }
        // Calls lower to a terminator in a prior block whose continuation is
        // the current block. Their destination temporary is fresh by
        // construction and is consumed immediately by this let binding. Code
        // lowered after the call may already read the temporary (a collected
        // Vec of aggregates is tagged with its slot children), so every
        // mention becomes the binding, as `try_rebind_fresh_result` does.
        let made_here = self.blocks.iter().any(|blk| {
            matches!(
                &blk.terminator,
                Terminator::Call {
                    callee: Operand::Const(ConstValue::Str(name)),
                    destination,
                    target: Some(t),
                    ..
                } if *t == cur
                    && destination.local == value
                    && destination.projection.is_empty()
                    && is_container_ctor(name)
            )
        });
        if made_here {
            for block in &mut self.blocks {
                rename_local_in_block(block, value, binding);
            }
            self.carrier_reads.rename(value, binding);
            return true;
        }
        // `Some(..)` / `Ok(..)` / `Err(..)` lower to a `gos_rt_result_new`
        // `CallIntrinsic` assignment - the last statement of the current block
        // (the binding copy has not been emitted yet).
        let cur_idx = cur.0 as usize;
        if cur_idx < self.blocks.len()
            && let Some(last) = self.blocks[cur_idx].stmts.last_mut()
            && let StatementKind::Assign {
                place,
                rvalue: Rvalue::CallIntrinsic { name, .. },
            } = &mut last.kind
            && *name == "gos_rt_result_new"
            && place.local == value
            && place.projection.is_empty()
        {
            place.local = binding;
            return true;
        }
        false
    }

    fn is_fresh_user_call_result(&self, value: Local) -> bool {
        // A binding may be the call's destination itself, and what a binding
        // names is no temporary.
        if self.named_locals.contains(&value) {
            return false;
        }
        let Some(cur) = self.current else {
            return false;
        };
        // A closure answers a table of the caller's own, as every Gossamer
        // body does (see `copy_returned_lent_tables`).
        let answers_table =
            crate::lower::helpers::is_table_ty(self.tcx, self.locals[value.0 as usize].ty);
        self.blocks.iter().any(|block| match &block.terminator {
            Terminator::Call {
                callee,
                destination,
                args,
                target: Some(target),
            } if *target == cur
                && destination.local == value
                && destination.projection.is_empty() =>
            {
                match callee {
                    Operand::FnRef { .. } => true,
                    // A free function of the program called by its name is the
                    // same body a reference calls. A method is left out: it
                    // may answer a part of the receiver it borrows.
                    Operand::Const(ConstValue::Str(name)) => {
                        (self.fn_ret_names.contains_key(name.as_str())
                            && !self.impl_methods.contains_key(name.as_str()))
                            || (answers_table
                                && name.starts_with(gossamer_hir::LIFTED_CLOSURE_PREFIX))
                    }
                    _ => false,
                }
            }
            _ => false,
        })
    }

    /// `true` when `value` is the payload of a carrier one of this frame's own
    /// calls answered - what `let x = f(..)?` leaves behind - or a map's
    /// `remove` answered, which hands over the one share the map held. The
    /// carrier hands its payload over with it, so the value has no
    /// source-language identity of its own any more than a call result has
    /// one: the binding takes the handles as they are, and the RC schedule
    /// gives the caller's share back.
    pub(crate) fn is_owned_carrier_payload(&self, value: Local) -> bool {
        let Some(carrier) = self.carrier_reads.carrier_of(value) else {
            return false;
        };
        self.blocks.iter().any(|block| match &block.terminator {
            Terminator::Call {
                callee,
                destination,
                args,
                ..
            } if destination.local == carrier && destination.projection.is_empty() => {
                match callee {
                    Operand::FnRef { .. } => true,
                    Operand::Const(ConstValue::Str(name)) => {
                        self.fn_ret_names.contains_key(name.as_str())
                            || matches!(
                                name.as_str(),
                                "gos_rt_map_pop_i64"
                                    | "gos_rt_map_pop_str"
                                    | "gos_rt_map_pop_typed_str"
                                    | "gos_rt_map_pop_skey"
                                    | "gos_rt_map_pop_ekey"
                            )
                            || gossamer_abi::mints_owned_result(name)
                    }
                    _ => false,
                }
            }
            _ => false,
        })
    }

    /// `true` when `local` is a binding that took a carrier payload this frame
    /// owns. Such a binding holds the one reference the carrier handed over, so
    /// a by-value use of it is a move exactly as a use of a fresh call result
    /// is - copying it would leave the original with no owner.
    pub(crate) fn holds_owned_carrier_payload(&self, local: Local) -> bool {
        self.carrier_reads
            .copied_into(local)
            .iter()
            .any(|source| self.is_owned_carrier_payload(*source))
    }

    /// Whether `let pattern = init` may share `value` rather than copy it:
    /// `init` names a parameter or a single-binding `let` declared without
    /// `mut` that is not a reference, or a path of fields and sequence
    /// elements below one (or below a shared `&self`), and `pattern` binds
    /// nothing `mut`, so no write can reach either side.
    fn shares_unwritable_source(&self, init: &HirExpr, value: Local, pattern: &HirPat) -> bool {
        let mut mutable = std::collections::HashSet::new();
        gossamer_hir::collect_mutable_pattern_names(pattern, &mut mutable);
        if !mutable.is_empty() {
            return false;
        }
        let mut base = init;
        let mut through_field = false;
        loop {
            match &base.kind {
                HirExprKind::Field { receiver, .. } | HirExprKind::TupleIndex { receiver, .. } => {
                    base = receiver;
                }
                // An element of a sequence below an unwritable source is as
                // unwritable as a field of one.
                HirExprKind::Index {
                    base: sequence,
                    index,
                } if matches!(self.tcx.kind_of(index.ty), gossamer_types::TyKind::Int(_))
                    && matches!(
                        self.tcx.kind_of(self.referent_ty(sequence.ty)),
                        gossamer_types::TyKind::Vec(_)
                            | gossamer_types::TyKind::Slice(_)
                            | gossamer_types::TyKind::Array { .. }
                    ) =>
                {
                    base = sequence;
                }
                // A map's entry below an unwritable map is as unwritable.
                HirExprKind::Index { base: map, .. }
                    if matches!(
                        self.tcx
                            .kind_of(self.frozen_payload_ty(self.referent_ty(map.ty))),
                        gossamer_types::TyKind::HashMap { .. }
                    ) =>
                {
                    base = map;
                }
                // An accessor returns a part of its receiver: an element, an
                // entry, or a carrier's payload, which an unwritable receiver
                // keeps unchanged for as long as the binding reads it.
                HirExprKind::MethodCall { receiver, name, .. }
                    if matches!(
                        name.name.as_str(),
                        "get" | "expect" | "unwrap" | "first" | "last"
                    ) && self.is_builtin_container_ty(receiver.ty) =>
                {
                    base = receiver;
                }
                // `opt.expect(..)` and `res.unwrap()` arrive as a `match`
                // answering the carrier's payload or panicking.
                HirExprKind::Match { scrutinee, arms } if answers_carrier_payload(arms) => {
                    base = scrutinee;
                }
                // A `Frozen` value read in place.
                HirExprKind::Call { callee, args }
                    if args.len() == 1 && is_single_path(callee, "__gos_drop_peek") =>
                {
                    base = &args[0];
                }
                _ => break,
            }
            through_field = true;
        }
        let HirExprKind::Path {
            segments,
            def: None,
        } = &base.kind
        else {
            return false;
        };
        let [segment] = segments.as_slice() else {
            return false;
        };
        let source = if through_field {
            match self.lookup_local(&segment.name) {
                Some(source) => source,
                None => return false,
            }
        } else {
            value
        };
        let decl = &self.locals[source.0 as usize];
        let reference_ok = match self.tcx.kind_of(base.ty) {
            gossamer_types::TyKind::Ref { mutability, .. } => {
                through_field && matches!(mutability, gossamer_types::Mutbl::Not)
            }
            _ => true,
        };
        let declared_unwritable = !decl.mutable
            && (self.param_locals.contains(&source) || self.immutable_let_locals.contains(&source));
        // A `let mut` source the body never writes again after this point is
        // as unwritable from here on, and owned the way an immutable `let`
        // is. A binding a pattern took out of a tuple, a struct, or a variant
        // is owned through the value it came from, so a copy of it stays a
        // copy.
        let unwritten_from_here = self.mutable_let_locals.contains(&source)
            && self
                .body_writes
                .as_ref()
                .is_some_and(|writes| !writes.written_after(&segment.name, init.span.end));
        reference_ok && (declared_unwritable || unwritten_from_here)
    }

    /// Lowers the key of a map lookup. `xs.get(i).expect(..)` on a vector of
    /// strings this body cannot write is read where the vector keeps it,
    /// with no count of its own: the lookup only reads the key, and the
    /// vector keeps it alive and unchanged. Any other key lowers as a value.
    fn lower_lent_key(
        &mut self,
        key: &HirExpr,
        binding: Local,
        pattern: &HirPat,
        span: Span,
    ) -> Option<Local> {
        use gossamer_types::TyKind;
        let HirExprKind::Match { scrutinee, arms } = &key.kind else {
            return self.lower_expr(key);
        };
        let HirExprKind::MethodCall {
            receiver,
            name,
            args,
            ..
        } = &scrutinee.kind
        else {
            return self.lower_expr(key);
        };
        let ([index], [_, missing]) = (args.as_slice(), arms.as_slice()) else {
            return self.lower_expr(key);
        };
        let seq_ty = self.frozen_payload_ty(self.referent_ty(receiver.ty));
        let string_elements = matches!(
            self.tcx.kind_of(seq_ty),
            TyKind::Vec(elem) if matches!(self.tcx.kind_of(*elem), TyKind::String)
        );
        if name.name != "get"
            || !string_elements
            || !answers_carrier_payload(arms)
            || !matches!(self.tcx.kind_of(index.ty), TyKind::Int(_))
            || !self.shares_unwritable_source(key, binding, pattern)
        {
            return self.lower_expr(key);
        }
        let sequence = self.lower_expr(receiver)?;
        let index = self.lower_expr(index)?;
        let carrier = self.fresh(scrutinee.ty);
        let fetched = self.new_block(span);
        self.terminate(Terminator::Call {
            callee: Operand::Const(ConstValue::Str("gos_rt_vec_get_opt".to_string())),
            args: vec![
                Operand::Copy(Place::local(sequence)),
                Operand::Copy(Place::local(index)),
            ],
            destination: Place::local(carrier),
            target: Some(fetched),
        });
        self.set_current(fetched);
        let i64_ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
        let disc = self.fresh(i64_ty);
        self.emit_assign(
            Place::local(disc),
            Rvalue::CallIntrinsic {
                name: "gos_rt_result_disc",
                args: vec![Operand::Copy(Place::local(carrier))],
            },
            span,
        );
        let found = self.new_block(span);
        let not_found = self.new_block(span);
        self.terminate(Terminator::SwitchInt {
            discriminant: Operand::Copy(Place::local(disc)),
            arms: vec![(0, found)],
            default: not_found,
        });
        self.set_current(not_found);
        let _ = self.lower_expr(&missing.body);
        if self.current.is_some() {
            self.terminate(Terminator::Unreachable);
        }
        self.set_current(found);
        // The vector keeps the string, so the key is its word alone, which
        // holds no count to give back.
        let word = self.fresh(i64_ty);
        self.emit_assign(
            Place::local(word),
            Rvalue::CallIntrinsic {
                name: "gos_rt_result_payload",
                args: vec![Operand::Copy(Place::local(carrier))],
            },
            span,
        );
        Some(word)
    }

    /// Lowers `let x = m.get(k).expect(..)` as a read in place when `m` is a
    /// string-keyed map of structs this body cannot write and `x` is not
    /// `mut`: `x` takes the struct's words where the map keeps them, without a
    /// reference of its own unless it escapes, and a missing key panics as
    /// `expect` does. Answers whether it lowered the binding.
    fn lower_map_view_binding(
        &mut self,
        local: Local,
        pattern: &HirPat,
        init: &HirExpr,
        span: Span,
    ) -> bool {
        use gossamer_types::TyKind;
        let HirPatKind::Binding { mutable: false, .. } = &pattern.kind else {
            return false;
        };
        let HirExprKind::Match { scrutinee, arms } = &init.kind else {
            return false;
        };
        let [_, missing] = arms.as_slice() else {
            return false;
        };
        let HirExprKind::MethodCall {
            receiver,
            name,
            args,
            ..
        } = &scrutinee.kind
        else {
            return false;
        };
        let [key] = args.as_slice() else {
            return false;
        };
        let map_ty = self.frozen_payload_ty(self.referent_ty(receiver.ty));
        let TyKind::HashMap {
            key: key_ty,
            value: value_ty,
            ..
        } = self.tcx.kind_of(map_ty).clone()
        else {
            return false;
        };
        if name.name != "get"
            || !answers_carrier_payload(arms)
            || !matches!(self.tcx.kind_of(key_ty), TyKind::String)
            || !matches!(
                self.tcx.kind_of(value_ty),
                TyKind::Adt { .. } | TyKind::Tuple(_)
            )
            || self.tcx.aggr_copy_meta(value_ty).is_none()
            || self.locals[local.0 as usize].ty != value_ty
            || !self.shares_unwritable_source(init, local, pattern)
        {
            return false;
        }
        let Some(map) = self.lower_expr(receiver) else {
            return false;
        };
        let Some(key) = self.lower_lent_key(key, local, pattern, span) else {
            return false;
        };
        let i64_ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
        let address = self.fresh(i64_ty);
        let looked_up = self.new_block(span);
        self.terminate(Terminator::Call {
            callee: Operand::Const(ConstValue::Str("gos_rt_map_get_typed_str_view".to_string())),
            args: vec![
                Operand::Copy(Place::local(map)),
                Operand::Copy(Place::local(key)),
            ],
            destination: Place::local(address),
            target: Some(looked_up),
        });
        self.set_current(looked_up);
        let bool_ty = self.tcx.bool_ty();
        let absent = self.fresh(bool_ty);
        self.emit_assign(
            Place::local(absent),
            Rvalue::BinaryOp {
                op: crate::ir::BinOp::Eq,
                lhs: Operand::Copy(Place::local(address)),
                rhs: Operand::Const(ConstValue::Int(0)),
            },
            span,
        );
        let found = self.new_block(span);
        let not_found = self.new_block(span);
        self.terminate(Terminator::SwitchInt {
            discriminant: Operand::Copy(Place::local(absent)),
            arms: vec![(0, found)],
            default: not_found,
        });
        self.set_current(not_found);
        let _ = self.lower_expr(&missing.body);
        if self.current.is_some() {
            self.terminate(Terminator::Unreachable);
        }
        self.set_current(found);
        let zero = self.fresh(i64_ty);
        self.emit_assign(
            Place::local(zero),
            Rvalue::Use(Operand::Const(ConstValue::Int(0))),
            span,
        );
        let ref_ty = self.tcx.intern(TyKind::Ref {
            mutability: gossamer_types::Mutbl::Mut,
            inner: value_ty,
        });
        let at = self.fresh(ref_ty);
        self.emit_assign(
            Place::local(at),
            Rvalue::CallIntrinsic {
                name: "gos_enum_slot_ptr",
                args: vec![
                    Operand::Copy(Place::local(address)),
                    Operand::Copy(Place::local(zero)),
                ],
            },
            span,
        );
        self.emit_assign(
            Place::local(local),
            Rvalue::Use(Operand::Copy(Place {
                local: at,
                projection: vec![crate::ir::Projection::Deref],
            })),
            span,
        );
        // The binding reads the map's own struct, which stays as it is for as
        // long as the map does.
        self.lent_copies.push(local);
        if !self.lent_copy_sources.contains(&map) {
            self.lent_copy_sources.push(map);
        }
        true
    }

    /// `ty` without its `Frozen` wrapper.
    fn frozen_payload_ty(&self, ty: gossamer_types::Ty) -> gossamer_types::Ty {
        self.tcx.frozen_payload(ty).unwrap_or(ty)
    }

    /// Whether `ty`, through references and `Frozen`, is a built-in sequence,
    /// map, `Option`, or `Result`, whose accessors return a part of it.
    fn is_builtin_container_ty(&self, ty: gossamer_types::Ty) -> bool {
        let ty = self.frozen_payload_ty(self.referent_ty(ty));
        match self.tcx.kind_of(ty) {
            gossamer_types::TyKind::Vec(_)
            | gossamer_types::TyKind::Slice(_)
            | gossamer_types::TyKind::Array { .. }
            | gossamer_types::TyKind::HashMap { .. } => true,
            gossamer_types::TyKind::Adt { def, .. } => {
                matches!(self.tcx.def_name(*def), Some("Option" | "Result"))
            }
            _ => false,
        }
    }

    /// Marks `copy`, a struct or tuple just copied whole from the local
    /// `source`, as lent: it holds no counts of its own on the fields it
    /// shares with `source`. That is sound when the body neither writes
    /// `source` again nor uses it whole after this point, so `source` keeps
    /// the fields unchanged and alive for as long as `copy` can read them.
    /// RC insertion still gives `copy` counts of its own if `copy` escapes.
    fn lend_copy(&mut self, init: &HirExpr, source: Local, copy: Local) {
        let HirExprKind::Path {
            segments,
            def: None,
        } = &init.kind
        else {
            return;
        };
        let [segment] = segments.as_slice() else {
            return;
        };
        let Some(writes) = self.body_writes.as_ref() else {
            return;
        };
        let at = init.span.end;
        if writes.written_after(&segment.name, at)
            || writes.used_whole_after(&segment.name, at, init.span.start)
            || self.lookup_local(&segment.name) != Some(source)
            || self.locals[source.0 as usize].region
            || self.locals[copy.0 as usize].mutable
            || !self.is_inline_aggregate_ty(self.locals[copy.0 as usize].ty)
        {
            return;
        }
        self.lent_copies.push(copy);
        if !self.lent_copy_sources.contains(&source) {
            self.lent_copy_sources.push(source);
        }
    }

    /// The type a reference refers to, or `ty` itself: `*r` of a `&mut Vec`
    /// lowers to the reference's own local, whose value is the vector.
    fn referent_ty(&self, ty: gossamer_types::Ty) -> gossamer_types::Ty {
        match self.tcx.kind_of(ty) {
            gossamer_types::TyKind::Ref { inner, .. } => *inner,
            _ => ty,
        }
    }

    pub(crate) fn is_vec_like_ty(&self, ty: gossamer_types::Ty) -> bool {
        matches!(self.tcx.kind_of(ty), gossamer_types::TyKind::Vec(_))
    }

    /// Runtime clone symbol for a `Map`/`BTreeMap` (`gos_rt_map_clone`) or
    /// `Set`/`BTreeSet` (`gos_rt_set_clone`) type, or `None` for anything
    /// else. Neither `GosMap` nor `GosSet` carries a refcount of its own
    /// (unlike `GosVec` / strings), so a plain pointer copy at a `let`
    /// binding or by-value argument either double-frees the table once both
    /// bindings' drop points run, or leaves both bindings mutating the same
    /// live table - the same hazard `is_vec_like_ty` closes for `Vec`.
    pub(crate) fn map_or_set_clone_symbol(&self, ty: gossamer_types::Ty) -> Option<&'static str> {
        const HASH_SET_DEF_LOCAL: u32 = u32::MAX - 7;
        const BTREE_SET_DEF_LOCAL: u32 = u32::MAX - 18;
        const VEC_DEQUE_DEF_LOCAL: u32 = u32::MAX - 19;
        const BINARY_HEAP_DEF_LOCAL: u32 = u32::MAX - 28;
        const MIN_HEAP_DEF_LOCAL: u32 = u32::MAX - 30;
        const VEC_QUEUE_DEF_LOCAL: u32 = u32::MAX - 31;
        const VEC_STACK_DEF_LOCAL: u32 = u32::MAX - 32;
        match self.tcx.kind_of(ty) {
            gossamer_types::TyKind::HashMap { .. } => Some("gos_rt_map_clone"),
            gossamer_types::TyKind::Adt { def, .. }
                if matches!(def.local, HASH_SET_DEF_LOCAL | BTREE_SET_DEF_LOCAL) =>
            {
                Some("gos_rt_set_clone")
            }
            // A slot container reaches its storage through a handle, so a
            // binding taken from one copies the storage rather than the
            // handle. A heap IS a `GosVec`; a deque, a queue, and a stack
            // share the `GosDeque` header.
            gossamer_types::TyKind::Adt { def, .. }
                if matches!(def.local, BINARY_HEAP_DEF_LOCAL | MIN_HEAP_DEF_LOCAL) =>
            {
                Some("gos_rt_vec_clone")
            }
            gossamer_types::TyKind::Adt { def, .. } if def.local == VEC_DEQUE_DEF_LOCAL => {
                Some("gos_rt_deque_clone")
            }
            gossamer_types::TyKind::Adt { def, .. } if def.local == VEC_QUEUE_DEF_LOCAL => {
                Some("gos_rt_queue_clone")
            }
            gossamer_types::TyKind::Adt { def, .. } if def.local == VEC_STACK_DEF_LOCAL => {
                Some("gos_rt_stack_clone")
            }
            _ => None,
        }
    }

    /// Same as [`Self::map_or_set_clone_symbol`], but for a local whose MIR
    /// type has already been normalized to `i64` - the canonical
    /// representation every `Set`/`BTreeSet`-producing constructor gives its
    /// destination local (`lower_collections_free`, `lower_set_from_array`,
    /// `lower_set_from_sequence`), tracking the real element/ownership shape
    /// only through the `local_runtime_kind` side table so method dispatch
    /// still resolves. A path expression reading that local inherits the
    /// same `i64` type, so [`Self::map_or_set_clone_symbol`]'s `Ty`-based
    /// check can never see a `Set` there - this checks the tag instead.
    pub(crate) fn set_clone_symbol_for_local(&self, local: Local) -> Option<&'static str> {
        match self.local_runtime_kind.get(&local) {
            Some(&("collections::HashSet" | "collections::BTreeSet")) => Some("gos_rt_set_clone"),
            // The slot containers reach their storage through a handle the
            // same way a `Set` does, so a binding taken from one copies the
            // storage rather than the handle. A heap IS a `GosVec`; a deque,
            // a queue, and a stack share the `GosDeque` header.
            Some(&("collections::MinHeap" | "collections::MaxHeap")) => Some("gos_rt_vec_clone"),
            Some(&"collections::VecDeque") => Some("gos_rt_deque_clone"),
            Some(&"collections::VecQueue") => Some("gos_rt_queue_clone"),
            Some(&"collections::VecStack") => Some("gos_rt_stack_clone"),
            _ => None,
        }
    }

    /// The runtime kind tag a set, deque, queue, stack, or heap of type `ty`
    /// carries, or `None` for any other type.
    pub(crate) fn handle_runtime_kind(&self, ty: gossamer_types::Ty) -> Option<&'static str> {
        const HASH_SET_DEF_LOCAL: u32 = u32::MAX - 7;
        const BTREE_SET_DEF_LOCAL: u32 = u32::MAX - 18;
        const VEC_DEQUE_DEF_LOCAL: u32 = u32::MAX - 19;
        const BINARY_HEAP_DEF_LOCAL: u32 = u32::MAX - 28;
        const MIN_HEAP_DEF_LOCAL: u32 = u32::MAX - 30;
        const VEC_QUEUE_DEF_LOCAL: u32 = u32::MAX - 31;
        const VEC_STACK_DEF_LOCAL: u32 = u32::MAX - 32;
        let gossamer_types::TyKind::Adt { def, .. } = self.tcx.kind_of(ty) else {
            return None;
        };
        match def.local {
            HASH_SET_DEF_LOCAL => Some("collections::HashSet"),
            BTREE_SET_DEF_LOCAL => Some("collections::BTreeSet"),
            VEC_DEQUE_DEF_LOCAL => Some("collections::VecDeque"),
            BINARY_HEAP_DEF_LOCAL => Some("collections::MaxHeap"),
            MIN_HEAP_DEF_LOCAL => Some("collections::MinHeap"),
            VEC_QUEUE_DEF_LOCAL => Some("collections::VecQueue"),
            VEC_STACK_DEF_LOCAL => Some("collections::VecStack"),
            _ => None,
        }
    }

    pub(crate) fn emit_vec_clone_binding(&mut self, value: Local, binding: Local, span: Span) {
        self.emit_clone_call_binding(value, binding, span, "gos_rt_vec_clone");
    }

    /// Emits `binding = <symbol>(value)` and continues in the fallthrough
    /// block. Shared by [`Self::emit_vec_clone_binding`] and the `Map` /
    /// `Set` clone path in [`Self::emit_owned_clone_binding`].
    fn emit_clone_call_binding(
        &mut self,
        value: Local,
        binding: Local,
        span: Span,
        symbol: &'static str,
    ) {
        let next = self.new_block(span);
        self.terminate(Terminator::Call {
            callee: Operand::Const(ConstValue::Str(symbol.to_string())),
            args: vec![Operand::Copy(Place::local(value))],
            destination: Place::local(binding),
            target: Some(next),
        });
        self.set_current(next);
    }

    /// Copies an owned value into `binding`, cloning every growable vector
    /// header nested in a by-value struct or tuple. A flat aggregate memcpy is
    /// sufficient for fixed storage and RC-managed scalar children, but it
    /// would otherwise let a later `push` through the copy replace the source
    /// value's vector buffer in the LLVM and Cranelift tiers.
    /// [`Self::emit_owned_clone_binding`] for a call argument: an argument read
    /// out of a place (`self.site`) is copied field by field from that place,
    /// so the copy the read made, which nothing else reads, takes no shares.
    pub(crate) fn emit_owned_clone_of_argument(
        &mut self,
        value: Local,
        binding: Local,
        span: Span,
    ) {
        let source = self.take_place_read(value);
        if let Some(source) = &source
            && self.emit_fieldwise_clone(source.clone(), binding, span)
        {
            return;
        }
        if let Some(source) = source {
            self.emit_assign(
                Place::local(value),
                Rvalue::Use(Operand::Copy(source)),
                span,
            );
        }
        self.emit_owned_clone_binding(value, binding, span);
    }

    /// The place `value` was read from, when its one definition is the last
    /// statement of the current block reading a projected place, removed: the
    /// caller reads the place itself instead.
    fn take_place_read(&mut self, value: Local) -> Option<Place> {
        let block = self.current?;
        let stmts = &self.blocks[block.0 as usize].stmts;
        let StatementKind::Assign {
            place,
            rvalue: Rvalue::Use(Operand::Copy(source)),
        } = &stmts.last()?.kind
        else {
            return None;
        };
        if place.local != value
            || !place.projection.is_empty()
            || source.projection.is_empty()
            || self.named_locals.contains(&value)
            || self.locals[value.0 as usize].debug_name.is_some()
        {
            return None;
        }
        let source = source.clone();
        self.blocks[block.0 as usize].stmts.pop();
        Some(source)
    }

    /// Builds `binding` as a copy of the struct or tuple at `source`, a field at
    /// a time (see [`Self::owned_copy_of_place`]). Answers false, emitting
    /// nothing, when `binding` is not a struct or tuple.
    fn emit_fieldwise_clone(&mut self, source: Place, binding: Local, span: Span) -> bool {
        let ty = self.locals[binding.0 as usize].ty;
        let Some(field_tys) = self.inline_aggregate_field_tys(ty) else {
            return false;
        };
        let operands = self.owned_field_copies(&source, field_tys, span);
        let _ = self.ensure_aggr_copy_meta(ty);
        self.emit_assign(
            Place::local(binding),
            Rvalue::Aggregate {
                kind: crate::ir::AggregateKind::Tuple,
                operands,
            },
            span,
        );
        true
    }

    /// The field types of a struct or tuple held inline, or `None` for any
    /// other type.
    pub(crate) fn inline_aggregate_field_tys(&mut self, ty: Ty) -> Option<Vec<Ty>> {
        use gossamer_types::TyKind;
        match self.tcx.kind_of(ty).clone() {
            TyKind::Adt { def, substs } if !self.is_enum_ty(ty) => {
                crate::monomorph::instance_field_tys(self.tcx, def, &substs)
            }
            TyKind::Tuple(tys) => Some(tys),
            _ => None,
        }
    }

    /// An owned copy of each field of the aggregate at `source`, as operands.
    fn owned_field_copies(
        &mut self,
        source: &Place,
        field_tys: Vec<Ty>,
        span: Span,
    ) -> Vec<Operand> {
        field_tys
            .into_iter()
            .enumerate()
            .map(|(index, field_ty)| {
                let mut field = source.clone();
                field.projection.push(crate::ir::Projection::Field(
                    u32::try_from(index).unwrap_or(0),
                ));
                Operand::Copy(Place::local(
                    self.owned_copy_of_place(field, field_ty, span),
                ))
            })
            .collect()
    }

    /// A value of its own read from `place`, made without copying the place
    /// whole first: a nested struct or tuple a field at a time, a `Vec` a clone
    /// of it, and every other value read from the place, which gives it its own
    /// share. A table or an array holding vectors takes the whole-copy path.
    pub(crate) fn owned_copy_of_place(&mut self, place: Place, ty: Ty, span: Span) -> Local {
        use gossamer_types::TyKind;
        let copy = self.fresh(ty);
        let holds_children = !crate::lower::aggregate_rc_field_paths(self.tcx, ty).is_empty();
        if holds_children && let Some(field_tys) = self.inline_aggregate_field_tys(ty) {
            let operands = self.owned_field_copies(&place, field_tys, span);
            let _ = self.ensure_aggr_copy_meta(ty);
            self.emit_assign(
                Place::local(copy),
                Rvalue::Aggregate {
                    kind: crate::ir::AggregateKind::Tuple,
                    operands,
                },
                span,
            );
            return copy;
        }
        if matches!(self.tcx.kind_of(ty), TyKind::Vec(_) | TyKind::Slice(_)) {
            let next = self.new_block(span);
            self.terminate(Terminator::Call {
                callee: Operand::Const(ConstValue::Str("gos_rt_vec_clone_field".to_string())),
                args: vec![Operand::Copy(place)],
                destination: Place::local(copy),
                target: Some(next),
            });
            self.set_current(next);
            return copy;
        }
        let whole_copy = matches!(
            self.tcx.kind_of(ty),
            TyKind::HashMap { .. } | TyKind::Array { .. }
        ) || self.map_or_set_clone_symbol(ty).is_some();
        if whole_copy && holds_children || self.map_or_set_clone_symbol(ty).is_some() {
            let read = self.fresh(ty);
            self.emit_assign(Place::local(read), Rvalue::Use(Operand::Copy(place)), span);
            self.emit_owned_clone_binding(read, copy, span);
            return copy;
        }
        self.emit_assign(Place::local(copy), Rvalue::Use(Operand::Copy(place)), span);
        copy
    }

    pub(crate) fn emit_owned_clone_binding(&mut self, value: Local, binding: Local, span: Span) {
        use gossamer_types::TyKind;

        let ty = self.locals[binding.0 as usize].ty;
        if matches!(self.tcx.kind_of(ty), TyKind::Vec(_)) {
            self.emit_vec_clone_binding(value, binding, span);
            return;
        }
        if let Some(symbol) = self
            .map_or_set_clone_symbol(ty)
            .or_else(|| self.set_clone_symbol_for_local(value))
        {
            self.emit_clone_call_binding(value, binding, span, symbol);
            // A `Set`/`BTreeSet` local's MIR type is the opaque-pointer
            // `i64` every constructor gives it (see
            // `Self::set_clone_symbol_for_local`), not the checker's `Adt`
            // sentinel - `{:?}` / method dispatch on the clone recover its
            // real shape only through this tag, which a fresh destination
            // local does not otherwise inherit from its source.
            if let Some(rk) = self.local_runtime_kind.get(&value).copied() {
                self.local_runtime_kind.insert(binding, rk);
            }
            return;
        }

        self.emit_assign(
            Place::local(binding),
            Rvalue::Use(Operand::Copy(Place::local(value))),
            span,
        );

        for (path, kind) in crate::lower::aggregate_rc_field_paths(self.tcx, ty) {
            // A map field is not cloned here: the drop pass books one
            // `gos_rt_map_field_clone` per aggregate copy, and a second swap
            // would orphan the first clone.
            if kind != crate::lower::FieldRcKind::Vec {
                continue;
            }
            let mut field_ty = ty;
            let mut place = Place::local(binding);
            let mut valid = true;
            for index in path {
                field_ty = match self.tcx.kind_of(field_ty).clone() {
                    TyKind::Adt { def, substs } => self
                        .instantiated_field_ty(def, &substs, index as usize)
                        .unwrap_or_else(|| {
                            valid = false;
                            field_ty
                        }),
                    TyKind::Tuple(fields) => {
                        fields.get(index as usize).copied().unwrap_or_else(|| {
                            valid = false;
                            field_ty
                        })
                    }
                    TyKind::Array { elem, len } if (index as usize) < len.to_usize() => elem,
                    _ => {
                        valid = false;
                        field_ty
                    }
                };
                place.projection.push(crate::ir::Projection::Field(index));
            }
            if !valid
                || !matches!(
                    self.tcx.kind_of(field_ty),
                    TyKind::Vec(_) | TyKind::Slice(_)
                )
            {
                continue;
            }
            let cloned = self.fresh(field_ty);
            let next = self.new_block(span);
            self.terminate(Terminator::Call {
                callee: Operand::Const(ConstValue::Str("gos_rt_vec_clone_field".to_string())),
                args: vec![Operand::Copy(place.clone())],
                destination: Place::local(cloned),
                target: Some(next),
            });
            self.set_current(next);
            self.emit_assign(
                place,
                Rvalue::Use(Operand::Copy(Place::local(cloned))),
                span,
            );
        }
    }

    pub(crate) fn lower_stmt(&mut self, stmt: &HirStmt) {
        // A statement whose value is built without passing through
        // `lower_expr` still names its own position, so a call it ends a
        // block with reports the statement's line rather than the scope's.
        let outer = std::mem::replace(&mut self.expr_span, stmt.span);
        self.lower_stmt_kind(stmt);
        self.expr_span = outer;
    }

    /// Lowers a `let` whose pattern is `name @ sub` or `&sub` as the plain
    /// bindings it stands for, each taking its value as any `let` does.
    /// Answers whether the statement was one of those.
    fn lower_let_of_outer_pattern(&mut self, stmt: &HirStmt) -> bool {
        let HirStmtKind::Let {
            pattern,
            ty,
            init: Some(init),
        } = &stmt.kind
        else {
            return false;
        };
        let binding = |pattern: HirPat, ty, init| HirStmt {
            id: stmt.id,
            span: stmt.span,
            kind: HirStmtKind::Let {
                pattern,
                ty,
                init: Some(init),
            },
        };
        match &pattern.kind {
            HirPatKind::At { name, mutable, sub } => {
                let whole = HirPat {
                    id: pattern.id,
                    span: pattern.span,
                    ty: pattern.ty,
                    kind: HirPatKind::Binding {
                        name: name.clone(),
                        mutable: *mutable,
                    },
                };
                self.lower_stmt_kind(&binding(whole, *ty, init.clone()));
                self.lower_let_from_binding(sub, name);
                true
            }
            HirPatKind::Ref { inner, .. } => {
                let referent = match &init.kind {
                    HirExprKind::Unary {
                        op: HirUnaryOp::RefShared | HirUnaryOp::RefMut,
                        operand,
                    } => (**operand).clone(),
                    _ => HirExpr {
                        id: pattern.id,
                        span: init.span,
                        ty: inner.ty,
                        kind: HirExprKind::Unary {
                            op: HirUnaryOp::Deref,
                            operand: Box::new(init.clone()),
                        },
                    },
                };
                self.lower_stmt_kind(&binding((**inner).clone(), inner.ty, referent));
                true
            }
            _ => false,
        }
    }

    /// Lowers `let pattern = name`: the pattern takes its value from the
    /// binding `name`, as a `let` that reads it would.
    pub(crate) fn lower_let_from_binding(&mut self, pattern: &HirPat, name: &Ident) {
        let ty = self
            .lookup_local(&name.name)
            .map_or(pattern.ty, |bound| self.locals[bound.0 as usize].ty);
        let read = HirExpr {
            id: pattern.id,
            span: pattern.span,
            ty,
            kind: HirExprKind::Path {
                segments: vec![name.clone()],
                def: None,
            },
        };
        self.lower_stmt_kind(&HirStmt {
            id: pattern.id,
            span: pattern.span,
            kind: HirStmtKind::Let {
                pattern: pattern.clone(),
                ty: pattern.ty,
                init: Some(read),
            },
        });
    }

    fn lower_stmt_kind(&mut self, stmt: &HirStmt) {
        if self.lower_let_of_outer_pattern(stmt) {
            return;
        }
        match &stmt.kind {
            HirStmtKind::Let { pattern, ty, init } => {
                let local = self.push_local(*ty, param_name(pattern), param_mutable(pattern));
                match pattern.kind {
                    HirPatKind::Binding { mutable: false, .. } => {
                        self.immutable_let_locals.insert(local);
                    }
                    HirPatKind::Binding { mutable: true, .. } => {
                        self.mutable_let_locals.insert(local);
                    }
                    _ => {}
                }
                // NOTE: do NOT bind the name yet. `let x = expr`
                // must evaluate `expr` in the *outer* scope so a
                // shadowing form like `let x = x + 1` reads the
                // previous binding. We `bind_local` only after
                // `lower_expr(init)` has resolved every name.
                // `lower_let_array_as_vec` (the Vec annotation
                // shortcut) below also defers the bind to its own
                // post-init point.
                {
                    use gossamer_types::TyKind;
                    let binding_wants_vec = matches!(self.tcx.kind_of(*ty), TyKind::Vec(_));
                    if binding_wants_vec {
                        if let Some(init_expr) = init.as_ref() {
                            if let HirExprKind::Array(gossamer_hir::HirArrayExpr::List(elems)) =
                                &init_expr.kind
                            {
                                if self.lower_let_array_as_vec(local, elems, stmt.span) {
                                    if let HirPatKind::Binding { name, .. } = &pattern.kind {
                                        self.bind_local(&name.name, local);
                                    }
                                    return;
                                }
                            }
                        }
                    }
                }
                // A non-rebindable direct reference binding aliases its source
                // place. Do not materialise a copied fixed array or scalar in
                // `local`: bind the user name to the source local so reads and
                // projected stores share the same storage.
                //
                // A mutable binding of an aggregate reference is different:
                // `let mut cursor = &head; cursor = next` rebinds the pointer,
                // it does not assign through the reference. Aggregate values
                // already have pointer representation, so keep that pointer in
                // the binding's own `&T` local. Aliasing `cursor` directly to
                // the owning `head` local made the later rebind release and
                // overwrite `head`, corrupting recursive-list ownership in
                // compiled tiers.
                if let HirPatKind::Binding { name, .. } = &pattern.kind
                    && let Some(HirExpr {
                        kind: HirExprKind::Unary { op, operand },
                        ..
                    }) = init
                    && matches!(op, HirUnaryOp::RefShared | HirUnaryOp::RefMut)
                    && let HirExprKind::Path { segments, .. } = &operand.kind
                    && let [source] = segments.as_slice()
                    && let Some(source_local) = self.lookup_local(&source.name)
                {
                    if param_mutable(pattern)
                        && !matches!(
                            self.tcx.kind_of(self.locals[source_local.0 as usize].ty),
                            gossamer_types::TyKind::Int(_)
                                | gossamer_types::TyKind::Float(_)
                                | gossamer_types::TyKind::Bool
                                | gossamer_types::TyKind::Char
                                | gossamer_types::TyKind::String
                        )
                    {
                        self.emit_assign(
                            Place::local(local),
                            Rvalue::Ref {
                                mutable: matches!(op, HirUnaryOp::RefMut),
                                place: Place::local(source_local),
                            },
                            stmt.span,
                        );
                        self.bind_local(&name.name, local);
                    } else {
                        self.bind_local(&name.name, source_local);
                        self.bind_reference_alias(&name.name, source_local);
                    }
                    return;
                }
                if let Some(init) = init {
                    // A runtime-sized repeat (`let a = [value; n]`) is a heap
                    // Vec. Build it directly in the binding. Lowering it as a
                    // general expression first produced a temporary Vec and
                    // then applied ordinary Vec value semantics, deep-cloning
                    // the complete buffer into `a`. Large numeric buffers
                    // therefore used twice their required memory and paid an
                    // avoidable full-buffer copy before useful work began.
                    if let HirExprKind::Array(gossamer_hir::HirArrayExpr::Repeat { value, count }) =
                        &init.kind
                        && (matches!(self.tcx.kind_of(init.ty), gossamer_types::TyKind::Vec(_))
                            || self.static_repeat_len(init.ty, count).is_none())
                        && self
                            .lower_array_repeat_into(value, count, init.ty, stmt.span, Some(local))
                            .is_some()
                    {
                        if let HirPatKind::Binding { name, .. } = &pattern.kind {
                            self.bind_local(&name.name, local);
                        }
                        return;
                    }
                    if self.lower_map_view_binding(local, pattern, init, stmt.span) {
                        if let HirPatKind::Binding { name, .. } = &pattern.kind {
                            self.bind_local(&name.name, local);
                        }
                        return;
                    }
                    if let Some(mut value) = self.lower_expr(init) {
                        // A captured handle carries the runtime kind its
                        // creator recorded, as the binding it captures does.
                        // The handle is a full word, whatever contents the
                        // checker typed it as.
                        if let Some(kind) = gossamer_hir::capture_env_offset(init)
                            .and_then(|offset| self.capture_kinds.get(&offset).copied())
                        {
                            self.local_runtime_kind.insert(value, kind);
                            if matches!(
                                self.tcx.kind_of(self.locals[value.0 as usize].ty),
                                gossamer_types::TyKind::Bool
                                    | gossamer_types::TyKind::Char
                                    | gossamer_types::TyKind::Int(_)
                                    | gossamer_types::TyKind::Float(_)
                                    | gossamer_types::TyKind::String
                            ) {
                                self.locals[value.0 as usize].ty =
                                    self.tcx.int_ty(gossamer_types::IntTy::I64);
                            }
                        }
                        // Coerce a `json::Value`-typed initialiser
                        // when the binding has an explicit primitive
                        // / String annotation. `let low: i64 =
                        // root.latency.low_ms` becomes
                        // `gos_rt_json_as_i64(root.get("latency").get("low_ms"))`
                        // - keeps the user's natural notation while
                        // funnelling the dynamic-shape tax through
                        // the runtime helpers.
                        let value_ty = self.locals[value.0 as usize].ty;
                        if self.is_json_value_ty(value_ty) && !self.is_json_value_ty(*ty) {
                            if let Some(coerced) =
                                self.maybe_coerce_json_value(value, *ty, stmt.span)
                            {
                                value = coerced;
                            }
                        }
                        // Callable-shape coercion: when `let f:
                        // fn(...) -> ... = bare_fn` (or
                        // `Fn(...) -> ...`) is written, wrap the
                        // bare fn item in the env+code blob so
                        // every callable slot in the program
                        // uniformly carries an env_ptr. Without
                        // this, a later `f(...)` call site would
                        // see the raw fn address and skip the
                        // env-load step, segfaulting on access.
                        {
                            use gossamer_types::TyKind;
                            let value_ty_now = self.locals[value.0 as usize].ty;
                            let dest_callable = matches!(
                                self.tcx.kind_of(*ty),
                                TyKind::FnPtr(_) | TyKind::FnTrait(_)
                            );
                            let src_is_fn_def =
                                matches!(self.tcx.kind_of(value_ty_now), TyKind::FnDef { .. });
                            // Lift-closed produces a Path lowered
                            // to `Const(Str(name))` whose local is
                            // marked in `local_fn_name`. Treat it
                            // the same as a bare fn item for
                            // callable-slot wrapping.
                            let src_names_fn = self.local_fn_name.contains_key(&value);
                            if dest_callable && (src_is_fn_def || src_names_fn) {
                                value = self.coerce_to_fn_trait_if_needed(value, *ty, stmt.span);
                            }
                        }
                        // A mutable binding may be given any function of its
                        // signature later, so it starts in the form that fits
                        // all of them.
                        if param_mutable(pattern)
                            && let Some(callable) = self.callable_type_of(value)
                        {
                            value = self.coerce_to_fn_trait_if_needed(value, callable, stmt.span);
                        }
                        // When the HIR-recorded type is an
                        // unresolved inference variable, pin the
                        // binding's MIR type to whatever the lowered
                        // initialiser settled on - keeps downstream
                        // passes (string-concat, codegen cl-type
                        // inference) grounded on concrete kinds.
                        let init_ty = self.locals[value.0 as usize].ty;
                        {
                            use gossamer_types::TyKind;
                            let binding_kind = self.tcx.kind_of(self.locals[local.0 as usize].ty);
                            let init_kind = self.tcx.kind_of(init_ty);
                            // When the binding's annotation is an
                            // Adt wrapper but the initialiser
                            // settled on a concrete scalar / String
                            // (typical of `let v = r.unwrap()` for
                            // `r: Result<T, E>` where the compiled
                            // tier flattens the wrapper), promote
                            // the binding to the scalar type so
                            // downstream printing + arithmetic find
                            // the right kind. The other concrete
                            // annotations (struct, vec, tuple, …)
                            // are kept verbatim because they
                            // typically come from explicit user
                            // annotations the typechecker has
                            // already validated against the value.
                            let promote_inner = matches!(binding_kind, TyKind::Adt { .. })
                                && matches!(
                                    init_kind,
                                    TyKind::Bool
                                        | TyKind::Char
                                        | TyKind::Int(_)
                                        | TyKind::Float(_)
                                        | TyKind::String
                                );
                            // The initialiser's runtime kind tells us
                            // when the binding is a runtime handle
                            // (flag cell, http response, regex
                            // pattern, …) that the typechecker has
                            // collapsed to a primitive. The cell
                            // value is pointer-shaped at runtime, so
                            // the binding's MIR type must be widened
                            // to i64 - keeping it as bool/i8 makes
                            // cranelift store the byte-truncated
                            // pointer value, and later loads return
                            // garbage. This is the cli_args / flag
                            // bool reproducer the test suite caught.
                            let init_rk = self.local_runtime_kind.get(&value).copied();
                            let promote_handle = init_rk.is_some_and(is_collapsed_handle_kind)
                                && matches!(
                                    binding_kind,
                                    TyKind::Bool
                                        | TyKind::Char
                                        | TyKind::Int(_)
                                        | TyKind::Float(_)
                                        | TyKind::String
                                );
                            // Promote `Array { elem: Var/Error, len }`
                            // bindings to the init's resolved Array
                            // type so {:?} dispatch can classify the
                            // elem (otherwise the print path falls
                            // back to the `<value>` placeholder).
                            let promote_array_elem = match (binding_kind, init_kind) {
                                (
                                    TyKind::Array { elem: be, .. },
                                    TyKind::Array { elem: ie, .. },
                                ) => {
                                    let be_unresolved = matches!(
                                        self.tcx.kind_of(*be),
                                        TyKind::Var(_) | TyKind::Error
                                    );
                                    let ie_resolved = !matches!(
                                        self.tcx.kind_of(*ie),
                                        TyKind::Var(_) | TyKind::Error
                                    );
                                    be_unresolved && ie_resolved
                                }
                                _ => false,
                            };
                            let promote_vec_elem = match (binding_kind, init_kind) {
                                (TyKind::Vec(be), TyKind::Vec(ie)) => {
                                    let be_unresolved = matches!(
                                        self.tcx.kind_of(*be),
                                        TyKind::Var(_) | TyKind::Error
                                    );
                                    let ie_resolved = !matches!(
                                        self.tcx.kind_of(*ie),
                                        TyKind::Var(_) | TyKind::Error
                                    );
                                    be_unresolved && ie_resolved
                                }
                                _ => false,
                            };
                            // A carrier of a closure literal holds its counted
                            // environment, which the initialiser's type says
                            // and the checker's `fn(..)` arm does not.
                            let binding_ty = self.locals[local.0 as usize].ty;
                            let promote_env_callable = init_ty != binding_ty
                                && self.carrier_with_env_callable_arms(binding_ty) == init_ty;
                            let binding_kind = self.tcx.kind_of(binding_ty);
                            if !matches!(
                                binding_kind,
                                TyKind::Bool
                                    | TyKind::Char
                                    | TyKind::Int(_)
                                    | TyKind::Float(_)
                                    | TyKind::String
                                    | TyKind::Vec(_)
                                    | TyKind::Array { .. }
                                    | TyKind::Slice(_)
                                    | TyKind::Adt { .. }
                                    | TyKind::Tuple(_)
                                    | TyKind::Ref { .. }
                                    | TyKind::HashMap { .. }
                            ) || promote_inner
                                || promote_handle
                                || promote_array_elem
                                || promote_vec_elem
                                || promote_env_callable
                            {
                                self.locals[local.0 as usize].ty = init_ty;
                            }
                        }
                        if let Some(struct_name) = self.local_struct.get(&value).cloned() {
                            self.local_struct.insert(local, struct_name);
                        }
                        if let Some(elem) = self.local_elem_struct.get(&value).cloned() {
                            self.local_elem_struct.insert(local, elem);
                        }
                        // An assignment gives a mutable binding another
                        // closure, so its calls go through its value.
                        if !self.locals[local.0 as usize].mutable
                            && let Some(closure_name) = self.local_closure.get(&value).cloned()
                        {
                            self.local_closure.insert(local, closure_name);
                        }
                        if let Some(fn_name) = self.local_fn_name.get(&value).cloned() {
                            self.record_fn_name(local, fn_name);
                        }
                        // Only a binding that is never reassigned keeps
                        // calling the same function.
                        if !self.locals[local.0 as usize].mutable
                            && let Some(fn_name) = self.local_wrapped_fn.get(&value).cloned()
                        {
                            self.local_wrapped_fn.insert(local, fn_name);
                        }
                        if let Some(rk) = self.local_runtime_kind.get(&value).copied() {
                            self.local_runtime_kind.insert(local, rk);
                        }
                        if self
                            .local_runtime_kind
                            .get(&value)
                            .is_some_and(|rk| *rk == "collections::BinaryHeap")
                            && self
                                .binary_heap_elem_is_reverse_i64(self.locals[local.0 as usize].ty)
                        {
                            self.local_binary_heap_min_i64.insert(value);
                            self.local_binary_heap_min_i64.insert(local);
                        } else if self.local_binary_heap_min_i64.contains(&value) {
                            self.local_binary_heap_min_i64.insert(local);
                        }
                        if let Some(layout) = self.local_define_layout.get(&value).cloned() {
                            self.local_define_layout.insert(local, layout);
                        }
                        // Bind fresh call and constructor results directly.
                        // A binding holds the same lazy state its initialiser
                        // built, so it carries the same slot meaning: an
                        // address-carrying stream stays one under its name.
                        if self.local_aggr_iter.contains(&value) {
                            self.local_aggr_iter.insert(local);
                        }
                        // A map literal's block answers the map it built
                        // under a name that leaves scope with the block.
                        if gossamer_hir::is_map_literal_block(init) {
                            self.named_locals.remove(&value);
                            self.fresh_results.insert(value);
                        }
                        if !self.try_rebind_fresh_result(value, local)
                            && !self.try_rebind_ctor_call(value, local)
                            && !self.try_rebind_scope_bound_call_result(value, local)
                        {
                            let init_ty = self.locals[value.0 as usize].ty;
                            let binding_ty = self.locals[local.0 as usize].ty;
                            if gossamer_hir::is_capture_env_load(init) {
                                // A closure capture aliases the enclosing
                                // scope's value, so a heap type mutated
                                // through it reaches the original. That value
                                // lives in the environment, not in a region
                                // the closure's body opens, so the binding
                                // gives back the share it takes.
                                self.locals[local.0 as usize].region = false;
                                self.locals[value.0 as usize].region = false;
                                self.emit_assign(
                                    Place::local(local),
                                    Rvalue::Use(Operand::Copy(Place::local(value))),
                                    stmt.span,
                                );
                            } else if gossamer_hir::is_capture_env_load(init)
                                || self.is_fresh_user_call_result(value)
                                || self.fresh_results.contains(&value)
                                || self.is_owned_carrier_payload(value)
                                || self.holds_owned_carrier_payload(value)
                                // A struct literal is a value of its own: each
                                // field it stores already took storage of its
                                // own where its source can still see it.
                                || (!self.named_locals.contains(&value)
                                    && is_struct_literal(init))
                                // A `.clone()` result already took its deep
                                // per-field copy at the dispatch, so the
                                // binding takes the handles as they are - a
                                // second walk would clone once per hop.
                                || matches!(
                                    &init.kind,
                                    gossamer_hir::HirExprKind::MethodCall { name, .. }
                                        if name.name.as_str() == "clone"
                                )
                            {
                                // Neither shape owns a fresh value. A closure's
                                // capture prologue reads the environment slot,
                                // and the closure observes the captured value
                                // rather than a copy of it; a call-result
                                // temporary has no source-language identity.
                                // Copy the aggregate words and managed child
                                // handles so RC insertion retains the children,
                                // rather than deep-cloning a nested Vec into a
                                // detached buffer whose element metadata no
                                // longer describes the original.
                                self.emit_assign(
                                    Place::local(local),
                                    Rvalue::Use(Operand::Copy(Place::local(value))),
                                    stmt.span,
                                );
                            } else if self.shares_unwritable_source(init, value, pattern) {
                                // Neither binding can be written, so both
                                // read one value; RC insertion retains the
                                // share the new binding holds, unless the
                                // copy is lent (see `Self::lend_copy`).
                                self.emit_assign(
                                    Place::local(local),
                                    Rvalue::Use(Operand::Copy(Place::local(value))),
                                    stmt.span,
                                );
                                self.lend_copy(init, value, local);
                            } else if self.is_vec_like_ty(self.referent_ty(init_ty))
                                && self.is_vec_like_ty(binding_ty)
                                || matches!(
                                    self.tcx.kind_of(binding_ty),
                                    gossamer_types::TyKind::Adt { .. }
                                        | gossamer_types::TyKind::Tuple(_)
                                        | gossamer_types::TyKind::Array { .. }
                                        | gossamer_types::TyKind::HashMap { .. }
                                )
                                || self.set_clone_symbol_for_local(value).is_some()
                            {
                                self.emit_owned_clone_binding(value, local, stmt.span);
                            } else {
                                self.emit_assign(
                                    Place::local(local),
                                    Rvalue::Use(Operand::Copy(Place::local(value))),
                                    stmt.span,
                                );
                            }
                        }
                        match &pattern.kind {
                            HirPatKind::Tuple(sub_patterns) => {
                                self.bind_tuple_pattern(local, sub_patterns, stmt.span);
                            }
                            HirPatKind::Struct { .. } | HirPatKind::Variant { .. } => {
                                self.bind_aggregate_let_pattern(local, pattern, stmt.span);
                            }
                            HirPatKind::Or(branches) => {
                                self.bind_or_let_pattern(local, branches, stmt.span);
                            }
                            _ => {}
                        }
                    }
                }
                // Bind the user-name AFTER the init has been
                // lowered, so a shadowing form like
                // `let x = x + 1` reads the previous `x` while
                // evaluating the RHS.
                if let HirPatKind::Binding { name, .. } = &pattern.kind {
                    self.bind_local(&name.name, local);
                }
            }
            HirStmtKind::Expr { expr, .. } => {
                let lowered = self.lower_expr(expr);
                // A call lowers to its destination local whatever its type,
                // unit included, and a diverging one leaves no live block. A
                // call statement that answers nothing while the block is still
                // live lost its lowering part way, so refuse it here rather than
                // hand the backends a body missing the call's effects.
                assert!(
                    lowered.is_some()
                        || self.current.is_none()
                        || !matches!(
                            expr.kind,
                            HirExprKind::Call { .. } | HirExprKind::MethodCall { .. }
                        ),
                    "MIR lower: the call statement at {:?} has no lowering; an operand's \
                     type or place did not reach the builder",
                    expr.span,
                );
            }
            HirStmtKind::Defer(expr) => {
                // Register for block-scoped execution: the expression runs
                // (LIFO) when control leaves the enclosing block, emitted by
                // `lower_block` (normal exit) or by `return` / `break` /
                // `continue` (the exit edges).
                self.push_defer(expr.clone(), stmt.span);
            }
            HirStmtKind::Item(_) => {}
        }
    }
}

/// Whether `e` builds a struct where it stands: a struct literal, or a block
/// that ends in one. Nothing else holds the value yet.
fn is_struct_literal(e: &HirExpr) -> bool {
    match &e.kind {
        HirExprKind::Block(block) => block.tail.as_deref().is_some_and(is_struct_literal),
        HirExprKind::Call { callee, .. } => {
            matches!(&callee.kind, HirExprKind::Path { segments, def: None }
                if matches!(segments.as_slice(), [only] if only.name == "__struct"))
        }
        _ => false,
    }
}

/// Runtime constructors whose results are fresh owned values: every shim the
/// registry declares as minting a `Vec`, plus the map, set, and queue
/// constructors. Other runtime calls may return a borrowed or write-back-related
/// handle and must keep their original temporary so the drop pass can honor
/// that ABI contract.
fn is_container_ctor(name: &str) -> bool {
    gossamer_abi::mints_owned_vec(name)
        || matches!(
            name,
            "Vec::new"
                | "Vec::with_capacity"
                | "gos_rt_arr_iter"
                | "Map::new"
                | "Map::with_capacity"
                | "HashMap::new"
                | "HashMap::with_capacity"
                | "collections::Map::new"
                | "collections::Map::with_capacity"
                | "collections::HashMap::new"
                | "Set::new"
                | "collections::Set::new"
                | "HashSet::new"
                | "collections::HashSet::new"
                | "BTreeSet::new"
                | "collections::BTreeSet::new"
                | "BTreeMap::new"
                | "collections::BTreeMap::new"
                | "Map::from"
                | "collections::Map::from"
                | "HashMap::from"
                | "collections::HashMap::from"
                | "BTreeMap::from"
                | "collections::BTreeMap::from"
                | "gos_rt_map_new"
                | "gos_rt_map_new_with_capacity"
                | "gos_rt_set_new"
                | "gos_rt_deque_from_vec_i64"
                | "gos_rt_queue_from_vec_i64"
                | "gos_rt_stack_from_vec_i64"
        )
}

/// The statements two questions about carrier payloads read, recorded as each
/// statement is emitted so neither question walks the whole body.
#[derive(Default)]
pub(crate) struct CarrierReads {
    /// `local = <payload read>(carrier, ..)`: per assigned local, the block
    /// and order each such statement was emitted in, and the carrier it read.
    loads: HashMap<Local, Vec<(usize, u64, Local)>>,
    /// `local = source`, whole local to whole local: per assigned local, the
    /// sources.
    copies: HashMap<Local, Vec<Local>>,
    emitted: u64,
}

impl CarrierReads {
    /// Notes `place = rvalue`, about to be appended to `block`.
    pub(crate) fn record(&mut self, block: usize, place: &Place, rvalue: &Rvalue) {
        if !place.projection.is_empty() {
            return;
        }
        match rvalue {
            Rvalue::CallIntrinsic { name, args }
                if matches!(
                    *name,
                    "gos_rt_result_payload"
                        | "gos_rt_result_payload_f64"
                        | "gos_enum_load"
                        | "gos_enum_slot_ptr"
                        | "gos_enum_word_addr"
                ) =>
            {
                if let Some(Operand::Copy(carrier)) = args.first()
                    && carrier.projection.is_empty()
                {
                    self.emitted += 1;
                    self.loads.entry(place.local).or_default().push((
                        block,
                        self.emitted,
                        carrier.local,
                    ));
                }
            }
            Rvalue::Use(Operand::Copy(source)) if source.projection.is_empty() => {
                self.copies
                    .entry(place.local)
                    .or_default()
                    .push(source.local);
            }
            _ => {}
        }
    }

    /// The carrier the first payload read into `value` reads, in block order.
    fn carrier_of(&self, value: Local) -> Option<Local> {
        self.loads
            .get(&value)?
            .iter()
            .min_by_key(|(block, order, _)| (*block, *order))
            .map(|(_, _, carrier)| *carrier)
    }

    /// The locals copied whole into `local`.
    fn copied_into(&self, local: Local) -> &[Local] {
        self.copies.get(&local).map_or(&[], Vec::as_slice)
    }

    /// Follows a rename of every mention of `from` to `to` in the body.
    pub(crate) fn rename(&mut self, from: Local, to: Local) {
        if let Some(moved) = self.loads.remove(&from) {
            self.loads.entry(to).or_default().extend(moved);
        }
        for (_, _, carrier) in self.loads.values_mut().flatten() {
            if *carrier == from {
                *carrier = to;
            }
        }
        if let Some(moved) = self.copies.remove(&from) {
            self.copies.entry(to).or_default().extend(moved);
        }
        for source in self.copies.values_mut().flatten() {
            if *source == from {
                *source = to;
            }
        }
    }
}

/// Replaces every mention of `from` in `block` with `to`.
pub(crate) fn rename_local_in_block(block: &mut crate::ir::BasicBlock, from: Local, to: Local) {
    use crate::ir::{Projection, StatementKind as S};
    let place = |p: &mut Place| {
        if p.local == from {
            p.local = to;
        }
        for step in &mut p.projection {
            if let Projection::Index(l) = step
                && *l == from
            {
                *l = to;
            }
        }
    };
    let operand = |op: &mut Operand| {
        if let Operand::Copy(p) = op {
            place(p);
        }
    };
    for stmt in &mut block.stmts {
        match &mut stmt.kind {
            S::Assign { place: dst, rvalue } => {
                place(dst);
                match rvalue {
                    Rvalue::Use(op)
                    | Rvalue::UnaryOp { operand: op, .. }
                    | Rvalue::Cast { operand: op, .. }
                    | Rvalue::Repeat { value: op, .. } => operand(op),
                    Rvalue::BinaryOp { lhs, rhs, .. } => {
                        operand(lhs);
                        operand(rhs);
                    }
                    Rvalue::Aggregate { operands, .. } => operands.iter_mut().for_each(operand),
                    Rvalue::CallIntrinsic { args, .. } => args.iter_mut().for_each(operand),
                    Rvalue::Len(p) | Rvalue::Ref { place: p, .. } => place(p),
                    Rvalue::StaticLoad(_) => {}
                }
            }
            S::SetDiscriminant { place: p, .. } => place(p),
            S::StaticStore { value, .. } => operand(value),
            S::IterSource { dst, source, .. } => {
                place(dst);
                operand(source);
            }
            S::IterAdapter {
                dst,
                upstream,
                closure_or_arg,
                ..
            } => {
                place(dst);
                place(upstream);
                if let Some(arg) = closure_or_arg {
                    operand(arg);
                }
            }
            S::IterNext {
                dst_option,
                iter_place,
                ..
            } => {
                place(dst_option);
                place(iter_place);
            }
            S::StorageLive(l) | S::StorageDead(l) => {
                if *l == from {
                    *l = to;
                }
            }
            S::Nop => {}
        }
    }
    match &mut block.terminator {
        Terminator::SwitchInt { discriminant, .. } => operand(discriminant),
        Terminator::Call {
            callee,
            args,
            destination,
            ..
        } => {
            operand(callee);
            args.iter_mut().for_each(operand);
            place(destination);
        }
        Terminator::Assert { cond, msg, .. } => {
            operand(cond);
            msg.operands_mut().for_each(operand);
        }
        Terminator::Drop { place: p, .. } => place(p),
        Terminator::Goto { .. }
        | Terminator::Return
        | Terminator::Unreachable
        | Terminator::Resume
        | Terminator::Panic { .. } => {}
    }
}

/// Whether a value of runtime kind `kind` is a handle the checker types as
/// the primitive it holds or answers (a flag cell, an HTTP response, a regex
/// pattern, ...), so only the runtime kind says the word is a handle.
pub(crate) fn is_collapsed_handle_kind(kind: &str) -> bool {
    kind.starts_with("flag::Cell::")
        || kind.starts_with("http::")
        || kind.starts_with("regex::")
        || kind.starts_with("bufio::")
        || kind == "errors::Error"
        || kind == "flag::Set"
}

/// Whether `stmt` is a cleanup-point operation the HIR places after a
/// statement: `__gos_release_binding(x)`, `__gos_release_answered(x)`, or
/// `__gos_run_cleanups()`.
fn is_cleanup_op(stmt: &HirStmt) -> bool {
    let HirStmtKind::Expr { expr, .. } = &stmt.kind else {
        return false;
    };
    let HirExprKind::Call { callee, .. } = &expr.kind else {
        return false;
    };
    matches!(&callee.kind, HirExprKind::Path { segments, .. }
        if matches!(segments.as_slice(), [only]
            if only.name == "__gos_run_cleanups"
                || only.name == "__gos_release_binding"
                || only.name == "__gos_release_answered"))
}

/// Whether `arms` are those of a desugared `expect` or `unwrap`: the first
/// answers the payload it binds, the other panics.
fn answers_carrier_payload(arms: &[gossamer_hir::HirMatchArm]) -> bool {
    let [found, _missing] = arms else {
        return false;
    };
    found.guard.is_none() && is_single_path(&found.body, "__gos_expect_value")
}

/// Whether `expr` is the one-segment path `name`.
fn is_single_path(expr: &HirExpr, name: &str) -> bool {
    matches!(&expr.kind, HirExprKind::Path { segments, .. }
        if matches!(segments.as_slice(), [segment] if segment.name == name))
}
