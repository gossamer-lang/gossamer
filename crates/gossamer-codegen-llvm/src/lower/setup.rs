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
    BasicBlock, BinOp, Body, ConstValue, Local, Operand, Place, Projection, Rvalue, Statement,
    StatementKind, Terminator, UnOp,
};
use gossamer_types::{FloatTy, InlineRequest, IntTy, Ty, TyCtxt, TyKind};

impl<'a> Lowerer<'a> {
    pub(crate) fn new(body: &'a Body, tcx: &'a TyCtxt) -> Self {
        Self {
            body,
            tcx,
            out: String::new(),
            next_ssa: 0,
            runtime_refs: std::collections::BTreeSet::new(),
            last_frame_line: None,
            frame_line_preds: Vec::new(),
            frame_line_lowered: Vec::new(),
            frame_line_out: Vec::new(),
            pending_frame_line: None,
            cold_spans: Vec::new(),
            check_fail_edges: Vec::new(),
            unwind: None,
            frame_observed: false,
            frame_globals: None,
            fn_name_by_def: std::collections::HashMap::new(),
            param_tys_by_name: std::collections::HashMap::new(),
            payload_views: std::collections::HashMap::new(),
            strings: std::rc::Rc::new(std::cell::RefCell::new(StringPool::default())),
            current_block: None,
            preempt_headers: std::collections::HashSet::new(),
            unroll_latches: std::collections::HashSet::new(),
            appended_in_place: std::collections::HashSet::new(),
            capture_summary: gossamer_mir::CaptureSummary::default(),
            cabi_handlers: std::collections::BTreeMap::new(),
            cabi_thunk_sites: std::collections::BTreeSet::new(),
            cabi_env_trampoline_sites: std::collections::BTreeMap::new(),
            entry_allocas: Vec::new(),
            sret_bodies: std::collections::BTreeSet::new(),
            direct_bodies: std::collections::BTreeSet::new(),
            exclusive_refs: false,
            stack_check: None,
            stack_signature: super::stack_check::StackSignature::default(),
            address_taken: std::cell::OnceCell::new(),
            params_in_place: std::cell::OnceCell::new(),
            const_tables: gossamer_mir::constant_table_locals(body, tcx),
            node_aliases: super::node_aliases::node_alias_locals(body, tcx),
        }
    }

    /// Whether this body calls `runtime::backtrace()`.
    fn body_reads_backtrace(&self) -> bool {
        self.body.blocks.iter().any(|block| {
            matches!(
                &block.terminator,
                gossamer_mir::Terminator::Call {
                    callee: gossamer_mir::Operand::Const(gossamer_mir::ConstValue::Str(name)),
                    ..
                } if name == "gos_rt_runtime_backtrace" || name == "gos_rt_runtime_backtrace_at"
            )
        })
    }

    /// Whether this body answers its aggregate through the caller's storage.
    pub(crate) fn body_uses_sret(&self) -> Option<u64> {
        if !self.sret_bodies.contains(&self.body.name) {
            return None;
        }
        crate::lower::sret_return_bytes(self.tcx, self.body.local_ty(Local::RETURN))
    }

    /// Whether a direct call to `name` writes its answer into storage this
    /// caller supplies.
    /// Whether `local`'s slot is the caller's storage: the answer a sret body
    /// builds there, or a parameter it reads in place.
    pub(crate) fn answers_in_caller_storage(&self, local: Local) -> bool {
        if local == Local::RETURN {
            return self.body_uses_sret().is_some();
        }
        (1..=self.body.arity).contains(&local.0) && self.param_read_in_place(local.0 - 1)
    }

    /// Whether by-pointer parameter `i` is read in the caller's storage, with
    /// no copy of its own: the parameter is `noalias`, so that storage holds
    /// still for the whole call, and the body only reads it. A write, a
    /// borrow, or a helper handed the slot's address keeps the copy.
    pub(crate) fn param_read_in_place(&self, i: u32) -> bool {
        let flags = self.params_in_place.get_or_init(|| {
            if !self.direct_bodies.contains(&self.body.name) {
                return vec![false; self.body.arity as usize];
            }
            (0..self.body.arity)
                .map(|i| {
                    self.param_is_by_pointer(i)
                        && param_only_read(self.body, Local(i + 1), &|callee, n| {
                            self.call_may_write_arg(callee, n)
                        })
                })
                .collect()
        });
        flags.get(i as usize).copied().unwrap_or(false)
    }

    /// Whether the call to `callee` may write through its argument `n`. A
    /// whole aggregate local handed to a `&mut` parameter crosses as the
    /// local itself, so only the callee's signature tells a write from a
    /// read; a callee reached through a value has no signature here.
    fn call_may_write_arg(&self, callee: &gossamer_mir::Operand, n: usize) -> bool {
        let name = match callee {
            gossamer_mir::Operand::FnRef { def, .. } => self.fn_name_by_def.get(&def.local),
            gossamer_mir::Operand::Const(gossamer_mir::ConstValue::Str(name)) => Some(name),
            _ => return true,
        };
        name.and_then(|name| self.param_tys_by_name.get(name))
            .and_then(|tys| tys.get(n))
            .is_some_and(|&ty| {
                matches!(
                    self.tcx.kind_of(ty),
                    gossamer_types::TyKind::Ref {
                        mutability: gossamer_types::Mutbl::Mut,
                        ..
                    }
                )
            })
    }

    pub(crate) fn callee_uses_sret(&self, name: &str) -> bool {
        self.sret_bodies.contains(name)
    }

    /// Whether `arg` is a bare local whose storage the call it is passed to
    /// reaches only through this argument: no address of it is taken, it is
    /// no view into another value, and no other argument nor the call's
    /// destination names it.
    pub(crate) fn arg_storage_unshared(
        &self,
        arg: &gossamer_mir::Operand,
        args: &[gossamer_mir::Operand],
        destination: &gossamer_mir::Place,
    ) -> bool {
        let gossamer_mir::Operand::Copy(place) = arg else {
            return false;
        };
        let local = place.local;
        let names = |op: &gossamer_mir::Operand| {
            matches!(op, gossamer_mir::Operand::Copy(p)
                if p.local == local
                    || p.projection.iter().any(|step|
                        matches!(step, gossamer_mir::Projection::Index(l) if *l == local)))
        };
        place.projection.is_empty()
            && !self.local_address_taken(local)
            && !self.payload_views.contains_key(&local)
            && destination.local != local
            && args.iter().filter(|op| names(op)).count() == 1
    }

    /// Whether this body takes the address of `local` anywhere.
    pub(crate) fn local_address_taken(&self, local: Local) -> bool {
        self.address_taken
            .get_or_init(|| {
                let mut taken = std::collections::HashSet::new();
                for block in &self.body.blocks {
                    for stmt in &block.stmts {
                        if let gossamer_mir::StatementKind::Assign {
                            rvalue: gossamer_mir::Rvalue::Ref { place, .. },
                            ..
                        } = &stmt.kind
                        {
                            taken.insert(place.local.0);
                        }
                    }
                }
                taken
            })
            .contains(&local.0)
    }

    /// Main entry point - emits the function's IR text in its
    /// entirety. The module-level global declarations (panic
    /// message constants, etc.) accumulated during lowering
    /// remain in `self.runtime_refs` and are read by the
    /// caller to prepend to the module.
    pub(crate) fn lower(&mut self) -> Result<String, BuildError> {
        // Closure bodies (`__closure_N`) used to fall back to
        // Cranelift because their MIR return slot was typed
        // `Unit`. The 2026-05-07 lift fix now propagates the
        // body's typeck-inferred return type into the lifted
        // fn signature, so the LLVM lowerer can emit them
        // through the same pipeline as user functions and the
        // generated `define`s become visible to the IR-shape
        // gates.
        self.unwind = super::unwind::UnwindPlan::of(self.body);
        self.emit_prelude();
        // Entry block opens with `alloca`s for every local.
        self.emit_allocas();
        if self
            .unwind
            .as_ref()
            .is_some_and(|plan| plan.entry == super::unwind::PadEntry::Landing)
        {
            writeln!(
                self.out,
                "  {} = alloca {{ ptr, i32 }}",
                super::unwind::EXCEPTION_SLOT
            )
            .unwrap();
        }
        self.emit_debug_variables();
        self.plan_preemption_polls();
        self.unroll_latches = unroll::full_unroll_latches(self.body);
        // Copy function parameters into their local slots so
        // the rest of the body uniformly reads through
        // `local_slot`. MIR reserves `_1..=_arity` as
        // parameter locals.
        self.emit_param_stores();
        self.plan_payload_views();
        // Where the call-scoped temporaries the blocks ask for are spliced
        // back in: they belong to the entry block, and the blocks that need
        // them have not been lowered yet.
        let entry_end = self.out.len();
        // Into the MIR entry block, past the stack check if the body makes
        // one.
        if self.stack_check == Some(crate::emit::StackCheck::InBody) {
            self.emit_stack_check();
        } else {
            writeln!(self.out, "  br label %bb0").unwrap();
        }
        self.frame_line_preds = block_predecessors(self.body);
        self.frame_line_lowered = vec![false; self.body.blocks.len()];
        self.frame_line_out = vec![None; self.body.blocks.len()];
        for block in &self.body.blocks {
            self.lower_block(block)?;
        }
        self.emit_shared_check_fail();
        writeln!(self.out, "}}").unwrap();
        if !self.entry_allocas.is_empty() {
            let hoisted = std::mem::take(&mut self.entry_allocas).concat();
            self.out.insert_str(entry_end, &hoisted);
        }
        self.elide_unobserved_frame();
        if let Some(plan) = self.unwind.clone() {
            self.connect_pads(&plan)?;
        }
        Ok(std::mem::take(&mut self.out))
    }

    /// Drains the module-level globals this body introduced
    /// (string constants for panic messages, etc.). Called by
    /// the emitter once the body text is in the module.
    pub(crate) fn take_module_globals(&mut self) -> Vec<String> {
        std::mem::take(&mut self.runtime_refs).into_iter().collect()
    }

    /// `true` when parameter `i` arrives as the address of the caller's
    /// flat-slot storage, which [`Self::emit_param_stores`] copies into this
    /// body's own slot.
    ///
    /// A heap-pointer aggregate (`slot_count` is `None`: a recursive or
    /// tagged enum, `http::Response`, an opaque blob handle) occupies one
    /// word, the handle itself, and crosses every call as that word - the
    /// shape a closure thunk, a C-ABI handler, and a direct caller all hand
    /// over. Only a flat-slot aggregate travels by address.
    ///
    /// This is the single predicate for the convention: the parameter
    /// attributes in [`Self::emit_prelude`], the entry copies in
    /// [`Self::emit_param_stores`], and the argument shape
    /// `lower_call_arg` produces all read it, so the three cannot disagree.
    pub(crate) fn param_is_by_pointer(&self, i: u32) -> bool {
        let local_ty = self.body.local_ty(Local(i + 1));
        !is_unit(self.tcx, local_ty)
            && is_aggregate(self.tcx, local_ty)
            && slot_count(self.tcx, local_ty).is_some()
    }

    pub(crate) fn emit_prelude(&mut self) {
        let ret_ty = if self.body_uses_sret().is_some() {
            "void".to_string()
        } else {
            render_ty(self.tcx, self.body.local_ty(Local::RETURN))
        };
        let mut params = String::new();
        let mut args = Vec::new();
        // Limited to types that need no release: a panic releases the other
        // parameters even when the body never reads them.
        let mut unread: Vec<bool> = gossamer_mir::params_only_passed_on(self.body)
            .into_iter()
            .zip(1..)
            .map(|(unread, local)| {
                unread
                    && matches!(
                        self.tcx.kind(self.body.local_ty(Local(local))),
                        Some(
                            TyKind::Ref { .. }
                                | TyKind::Int(_)
                                | TyKind::Float(_)
                                | TyKind::Bool
                                | TyKind::Char
                        )
                    )
            })
            .collect();
        for i in 0..self.body.arity {
            if i > 0 {
                params.push_str(", ");
            }
            let p_ty = crate::ty::body_param_llvm_ty(self.tcx, self.body, i);
            args.push((p_ty.clone(), format!("%p{i}")));
            // `readonly nocapture`: the body's only use of a by-pointer
            // aggregate parameter is the entry memcpy that copies it into this
            // frame's own slot - it never writes through the pointer and never
            // stores it anywhere, so callers may keep their copy of the
            // aggregate in registers across the call.
            //
            // `noalias` only where every call is one this module emits, which
            // passes storage nothing else reaches for the whole call: a
            // projected argument is an interior address (`f(v[0], &mut v)`
            // hands over a pointer into `v`'s buffer alongside `v` itself),
            // so those call sites copy it into a slot of their own first.
            // With it, LLVM reads the caller's copy in place and drops the
            // entry memcpy of a parameter the body only reads.
            let attrs = if self.exclusive_refs
                && p_ty == "ptr"
                && matches!(
                    self.tcx.kind(self.body.local_ty(Local(i + 1))),
                    Some(TyKind::Ref {
                        mutability: gossamer_types::Mutbl::Mut,
                        ..
                    })
                ) {
                " noalias"
            } else if !self.param_is_by_pointer(i) {
                ""
            } else if self.direct_bodies.contains(&self.body.name) {
                " noalias readonly nocapture"
            } else {
                " readonly nocapture"
            };
            let _ = write!(params, "{p_ty}{attrs} %p{i}");
        }
        // `#0` carries the frame-pointer decision. It has to be a
        // function attribute in the IR: `clang -x ir` ignores
        // `-fno-omit-frame-pointer`, which only sets this attribute when
        // clang is the one generating the IR.
        if self.body_uses_sret().is_some() {
            if !params.is_empty() {
                params.push_str(", ");
            }
            // The caller answers into storage nothing else reaches during
            // the call: a local whose address it took, or one it passes as an
            // argument, answers through a slot of its own instead (see the
            // call lowering). Nothing keeps the address either. The body
            // builds its answer there and may read it back, so the slot is
            // not `writeonly`.
            params.push_str("ptr noalias nocapture %sret");
            args.push(("ptr".to_string(), "%sret".to_string()));
            unread.push(false);
        }
        let symbol = escape_ident(&mangle_fn_name(&self.body.name));
        let ret_ext = if ret_ty == "i1" { "zeroext " } else { "" };
        self.stack_signature = super::stack_check::StackSignature {
            ret_ty: ret_ty.clone(),
            symbol: symbol.clone(),
            args,
            unread,
        };
        // A body with a large frame is reached through a wrapper that takes
        // its name; the body itself must keep its frame out of the wrapper's.
        let wrapped = self.stack_check == Some(crate::emit::StackCheck::Wrapper);
        if wrapped {
            self.emit_stack_wrapper(ret_ext, &params);
        }
        let (linkage, name) = if wrapped {
            (
                "internal ",
                format!("{symbol}{}", super::stack_check::WRAPPED_BODY_SUFFIX),
            )
        } else {
            ("", symbol)
        };
        // A body that reads its own call stack keeps a frame of its own, so
        // `runtime::backtrace()` names its caller in an optimized build: it is
        // never inlined, its calls are never turned into jumps that would
        // leave its frame before the stack is read, and it carries the unwind
        // table the stack walk steps through it with.
        let keep_frame = if self.body_reads_backtrace() {
            " noinline uwtable \"disable-tail-calls\"=\"true\""
        } else if wrapped {
            " noinline"
        } else {
            match self.tcx.inline_request(self.body.span) {
                Some(InlineRequest::Hint) => " inlinehint",
                Some(InlineRequest::Always) => " alwaysinline",
                Some(InlineRequest::Never) => " noinline",
                None => "",
            }
        };
        writeln!(
            self.out,
            // The runtime reads a closure's `bool` result as a full byte, so
            // `ret_ext` keeps the upper bits zero.
            "define {linkage}{ret_ext}{ret_ty} @\"{name}\"({params}) #0{keep_frame}{personality} {{",
            personality = if self
                .unwind
                .as_ref()
                .is_some_and(|plan| plan.entry == super::unwind::PadEntry::Landing)
            {
                self.runtime_refs
                    .insert("declare i32 @rust_eh_personality(...)".to_string());
                " personality ptr @rust_eh_personality"
            } else {
                ""
            },
        )
        .unwrap();
        writeln!(self.out, "entry:").unwrap();
        self.emit_stack_frame_push();
    }

    /// Registers this body on the runtime's call-stack so a panic report
    /// names it with the source position the VM's report shows. Debug builds
    /// only: the frame bookkeeping is a call per entry, per return, and per
    /// statement, which a release build must not pay for.
    pub(crate) fn emit_stack_frame_push(&mut self) {
        if !crate::emit::want_stack_frames() {
            return;
        }
        let Some((file, line, column)) = crate::emit::source_position(self.body.span.start) else {
            return;
        };
        declare_rt(&mut self.runtime_refs, "gos_rt_stack_push");
        let display = frame_name(&self.body.name, self.tcx);
        let (name_global, _) = self.strings.borrow_mut().intern(display);
        let (file_global, _) = self.strings.borrow_mut().intern(&file);
        writeln!(
            self.out,
            "  call void @gos_rt_stack_push(ptr {name_global}, ptr {file_global}, i32 {line}, i32 {column})"
        )
        .unwrap();
        self.frame_globals = Some((name_global, file_global));
    }

    /// Drops this body's call-stack frame. Emitted on every return path.
    pub(crate) fn emit_stack_frame_pop(&mut self) {
        if !crate::emit::want_stack_frames() {
            return;
        }
        declare_rt(&mut self.runtime_refs, "gos_rt_stack_pop");
        writeln!(self.out, "  call void @gos_rt_stack_pop()").unwrap();
    }

    /// Marks the source position the instructions written next belong to,
    /// for the debug-info pass to attach as their locations.
    pub(crate) fn emit_debug_location(&mut self, offset: u32) {
        if !crate::emit::want_dwarf() {
            return;
        }
        if let Some(at) = crate::emit::source_location(offset) {
            writeln!(
                self.out,
                "  {}{} {} {}",
                crate::emit::DEBUG_LOCATION_MARKER,
                at.line,
                at.column,
                at.file
            )
            .unwrap();
        }
    }

    /// Records `span`'s line and column as the position this body's frame
    /// stands at, so a panic names the statement that raised it rather than
    /// the function's first line.
    ///
    /// The update is written where the line can be read - ahead of a call,
    /// which a report can reach through its callee, and inside the cold block
    /// a trap raises its own report from. A run of arithmetic between two
    /// calls can raise nothing, so it carries no update: the call the frame
    /// line is written for is what a report walks.
    pub(crate) fn emit_stack_frame_line(&mut self, offset: u32) {
        if !crate::emit::want_stack_frames() {
            return;
        }
        let Some((_, line, column)) = crate::emit::source_position(offset) else {
            return;
        };
        self.pending_frame_line = Some((line, column));
    }

    /// Lowers through `f`, then writes the pending frame-line update ahead of
    /// the text it produced when that text can reach a report through a call.
    pub(crate) fn with_frame_line<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        if !crate::emit::want_stack_frames() {
            return f(self);
        }
        let mark = self.out.len();
        self.cold_spans.clear();
        let result = f(self);
        // A call on any path keeps this body's frame: a cold one can report
        // and return, so the frame it names has to already be there.
        self.frame_observed |= text_reads_frame_line(&self.out[mark..]);
        let Some((line, column)) = self.pending_frame_line else {
            return result;
        };
        if self.last_frame_line == Some((line, column))
            || !hot_text_reads_frame_line(&self.out, mark, &self.cold_spans)
        {
            return result;
        }
        self.last_frame_line = Some((line, column));
        declare_rt(&mut self.runtime_refs, "gos_rt_stack_set_line");
        self.out.insert_str(
            mark,
            &format!("  call void @gos_rt_stack_set_line(i32 {line}, i32 {column})\n"),
        );
        result
    }

    /// Drops the entry push and its pops from a body no report can read a
    /// frame of while it runs, and names the frame at each of its own panic
    /// sites instead. A body that calls nothing that can report raises only
    /// from its own cold blocks, so the frame is built where the report is,
    /// and the call path pays nothing for it.
    fn elide_unobserved_frame(&mut self) {
        if !crate::emit::want_stack_frames() || self.frame_observed {
            return;
        }
        let Some((name_global, file_global)) = self.frame_globals.clone() else {
            return;
        };
        let push_prefix = "  call void @gos_rt_stack_push(";
        let pop_line = "  call void @gos_rt_stack_pop()";
        let set_line_prefix = "  call void @gos_rt_stack_set_line(i32 ";
        let mut rewritten = String::with_capacity(self.out.len());
        for line in self.out.lines() {
            if line.starts_with(push_prefix) || line == pop_line {
                continue;
            }
            if let Some(rest) = line.strip_prefix(set_line_prefix)
                && let Some(position) = rest.strip_suffix(')')
            {
                writeln!(
                    rewritten,
                    "  call void @gos_rt_stack_push(ptr {name_global}, ptr {file_global}, i32 {position})"
                )
                .unwrap();
                continue;
            }
            rewritten.push_str(line);
            rewritten.push('\n');
        }
        self.out = rewritten;
    }

    /// Records everything written since `start` as reachable only on a
    /// raising path. The calls in it say nothing about whether the hot path
    /// needs its frame line written, and the block writes its own line with
    /// [`Self::emit_panic_site_line`].
    pub(crate) fn mark_cold(&mut self, start: usize) {
        if !crate::emit::want_stack_frames() {
            return;
        }
        self.cold_spans.push((start, self.out.len()));
    }

    /// Writes the frame-line update inside a cold block that is about to
    /// raise. The block is reached only on the raising path, so this is
    /// unconditional: the hot path's own last update says nothing about the
    /// line this trap belongs to.
    pub(crate) fn emit_panic_site_line(&mut self) {
        if !crate::emit::want_stack_frames() {
            return;
        }
        // A body whose raising statement carries no source position still
        // needs its frame named, so the entry line stands in for it: a report
        // that names the function at its first line beats one missing it.
        let (line, column) = match self.pending_frame_line {
            Some(position) => position,
            None => match crate::emit::source_position(self.body.span.start) {
                Some((_, line, column)) => (line, column),
                None => return,
            },
        };
        declare_rt(&mut self.runtime_refs, "gos_rt_stack_set_line");
        writeln!(
            self.out,
            "  call void @gos_rt_stack_set_line(i32 {line}, i32 {column})"
        )
        .unwrap();
    }

    /// A fresh stack slot for a call-scoped temporary, declared in the entry
    /// block.
    ///
    /// `spec` is the `alloca` operand text (`"i64"`, `"i128, align 16"`).
    /// The slot is allocated once per call site rather than once per
    /// execution of it: an `alloca` inside a loop body allocates again on
    /// every iteration, and nothing reclaims it until the function returns,
    /// so a long-running loop exhausts the stack on a target whose default
    /// is small.
    pub(crate) fn entry_alloca(&mut self, spec: &str) -> String {
        let slot = self.fresh();
        self.entry_allocas
            .push(format!("  {slot} = alloca {spec}\n"));
        slot
    }

    pub(crate) fn emit_allocas(&mut self) {
        for (i, decl) in self.body.locals.iter().enumerate() {
            if is_unit(self.tcx, decl.ty) {
                // Zero-sized: skip. Reads return the singleton
                // `()` directly via emit-time folding.
                continue;
            }
            let slot = local_slot(Local(i as u32));
            if i == 0 && self.body_uses_sret().is_some() {
                // The answer is built in the caller's storage, which outlives
                // this frame, so it needs no slot of its own or copy at return.
                writeln!(
                    self.out,
                    "  {slot} = getelementptr inbounds i8, ptr %sret, i64 0"
                )
                .unwrap();
                continue;
            }
            if i >= 1 && self.answers_in_caller_storage(Local(i as u32)) {
                writeln!(
                    self.out,
                    "  {slot} = getelementptr inbounds i8, ptr %p{}, i64 0",
                    i - 1
                )
                .unwrap();
                continue;
            }
            if let Some(words) = self.const_tables.get(&Local(i as u32)).cloned() {
                let table = self.const_table_global(&words);
                writeln!(
                    self.out,
                    "  {slot} = getelementptr inbounds i8, ptr {table}, i64 0"
                )
                .unwrap();
                continue;
            }
            if self.node_aliases.contains(&Local(i as u32)) {
                writeln!(self.out, "  {slot} = alloca ptr").unwrap();
                continue;
            }
            if is_aggregate(self.tcx, decl.ty) {
                if let Some(bytes) = self.heap_spilled_local_bytes(Local(i as u32)) {
                    declare_rt(&mut self.runtime_refs, "gos_rt_aggr_alloc");
                    // `noalias`: the allocator hands back a block no live
                    // pointer reaches yet, so this local's storage stands in
                    // for the `alloca` it spilled from.
                    writeln!(
                        self.out,
                        "  {slot} = call noalias ptr @gos_rt_aggr_alloc(i64 {bytes})"
                    )
                    .unwrap();
                    continue;
                }
                // Aggregates use Cranelift's flat layout:
                // 8-byte i64-sized slots, one per scalar
                // field, struct-of-struct flattened in
                // declaration order. `alloca [N x i64]`
                // gets us the same footprint and honours
                // 8-byte alignment the runtime expects.
                let slots = slot_count(self.tcx, decl.ty).unwrap_or(1).max(1);
                writeln!(self.out, "  {slot} = alloca [{slots} x i64]").unwrap();
            } else {
                let ty = render_ty(self.tcx, decl.ty);
                if ty == "i128" {
                    // Explicit ABI alignment: without it opt and llc can
                    // disagree about the slot's alignment (the module
                    // carries no datalayout string) and opt's memcpy
                    // expansion then emits 16-byte *aligned* vector ops
                    // against a frame slot llc placed at 8-mod-16 - a
                    // SIGSEGV at the first `vmovaps`.
                    writeln!(self.out, "  {slot} = alloca i128, align 16").unwrap();
                } else {
                    writeln!(self.out, "  {slot} = alloca {ty}").unwrap();
                }
            }
        }
    }

    /// Names each source-level local and parameter for the debugger: one
    /// [`crate::emit::DEBUG_VARIABLE_MARKER`] line per binding, which the
    /// DWARF pass turns into its `DILocalVariable` and the declaration that
    /// ties it to its slot.
    pub(crate) fn emit_debug_variables(&mut self) {
        if !crate::emit::want_dwarf() {
            return;
        }
        for (i, decl) in self.body.locals.iter().enumerate() {
            let Some(name) = &decl.debug_name else {
                continue;
            };
            if is_unit(self.tcx, decl.ty) || name.name.starts_with("__") || name.is_error() {
                continue;
            }
            let local = Local(i as u32);
            let arg = if (1..=self.body.arity as usize).contains(&i) {
                i
            } else {
                0
            };
            let offset = self
                .body
                .blocks
                .iter()
                .flat_map(|block| &block.stmts)
                .find(|stmt| {
                    matches!(&stmt.kind, gossamer_mir::StatementKind::Assign { place, .. }
                        if place.local == local && place.projection.is_empty())
                })
                .map_or(self.body.span.start, |stmt| stmt.span.start);
            let Some(at) = crate::emit::source_location(offset) else {
                continue;
            };
            let (line, column, file) = (at.line, at.column, at.file);
            let ty = self.debug_type_descriptor(decl.ty);
            writeln!(
                self.out,
                "  {marker}{slot} {arg} {line} {column} {file} {ty} {name}",
                marker = crate::emit::DEBUG_VARIABLE_MARKER,
                slot = local_slot(local),
                name = name.name,
            )
            .unwrap();
        }
    }

    /// How the debugger reads a value of `ty` from its slot, as one token:
    /// `s<bits>` / `u<bits>` / `f<bits>` / `bool` / `char` for a scalar,
    /// `words<N>:<name>` for an aggregate held inline, and `ptr:<name>` for
    /// anything reached through a handle.
    fn debug_type_descriptor(&self, ty: Ty) -> String {
        use gossamer_types::{FloatTy, IntTy};
        let name = gossamer_types::render_ty(self.tcx, ty)
            .chars()
            .map(|c| if c.is_whitespace() { '_' } else { c })
            .collect::<String>();
        match self.tcx.kind(ty) {
            Some(TyKind::Bool) => "bool".to_string(),
            Some(TyKind::Char) => "char".to_string(),
            Some(TyKind::Float(FloatTy::F32)) => "f32".to_string(),
            Some(TyKind::Float(_)) => "f64".to_string(),
            Some(TyKind::Int(int)) => match int {
                IntTy::I8 => "s8",
                IntTy::I16 => "s16",
                IntTy::I32 => "s32",
                IntTy::I64 | IntTy::Isize => "s64",
                IntTy::I128 => "s128",
                IntTy::U8 => "u8",
                IntTy::U16 => "u16",
                IntTy::U32 => "u32",
                IntTy::U64 | IntTy::Usize => "u64",
                IntTy::U128 => "u128",
            }
            .to_string(),
            _ if is_aggregate(self.tcx, ty) && self.heap_spilled_local_bytes_of(ty).is_none() => {
                let words = slot_count(self.tcx, ty).unwrap_or(1).max(1);
                format!("words{words}:{name}")
            }
            _ => format!("ptr:{name}"),
        }
    }

    fn heap_spilled_local_bytes_of(&self, ty: Ty) -> Option<u64> {
        let bytes = aggregate_storage_bytes(self.tcx, ty)?;
        (bytes > STACK_AGGREGATE_SPILL_BYTES).then_some(bytes)
    }

    pub(crate) fn heap_spilled_local_bytes(&self, local: Local) -> Option<u64> {
        let ty = self.body.local_ty(local);
        if !is_aggregate(self.tcx, ty)
            || self.answers_in_caller_storage(local)
            || self.const_tables.contains_key(&local)
        {
            return None;
        }
        let bytes = aggregate_storage_bytes(self.tcx, ty)?;
        (bytes > STACK_AGGREGATE_SPILL_BYTES).then_some(bytes)
    }

    /// The read-only global holding a constant table's `words`, named by its
    /// contents so every use of one table shares one copy.
    fn const_table_global(&mut self, words: &[u64]) -> String {
        // FNV-1a: a stable name for the same contents on every build.
        let hash = words.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, w| {
            w.to_le_bytes()
                .iter()
                .fold(h, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3))
        });
        let name = format!("@__gos_ctab_{hash:016x}_{}", words.len());
        let body: Vec<String> = words.iter().map(|w| format!("i64 {}", *w as i64)).collect();
        self.runtime_refs.insert(format!(
            "{name} = private unnamed_addr constant [{} x i64] [{}], align 8",
            words.len(),
            body.join(", ")
        ));
        name
    }

    /// Bytes of the storage `local`'s slot occupies.
    pub(crate) fn local_storage_bytes(&self, local: Local) -> u64 {
        let ty = self.body.local_ty(local);
        aggregate_storage_bytes(self.tcx, ty)
            .unwrap_or_else(|| u64::from(slot_count(self.tcx, ty).unwrap_or(1)) * 8)
    }

    pub(crate) fn emit_heap_spill_frees(&mut self) {
        for (i, _) in self.body.locals.iter().enumerate() {
            let local = Local(i as u32);
            let Some(bytes) = self.heap_spilled_local_bytes(local) else {
                continue;
            };
            declare_rt(&mut self.runtime_refs, "gos_rt_aggr_free");
            writeln!(
                self.out,
                "  call void @\"gos_rt_aggr_free\"(ptr {slot}, i64 {bytes})",
                slot = local_slot(local)
            )
            .unwrap();
        }
    }

    pub(crate) fn emit_param_stores(&mut self) {
        // A flat-slot aggregate arrives as the address of the caller's
        // storage and is copied into this frame's own slot; every other
        // parameter, a one-word heap-pointer aggregate included, arrives as
        // the word its slot holds and is stored like a scalar. The shape is
        // the parameter's alone - the same for a lifted closure a runtime
        // shim calls through a C function pointer, a C-ABI handler, and a
        // direct call - so caller and callee agree without either knowing
        // what kind of body the other is.
        for i in 0..self.body.arity {
            let local = Local(i + 1);
            let local_ty = self.body.local_ty(local);
            if is_unit(self.tcx, local_ty) {
                continue;
            }
            let slot = local_slot(local);
            if self.body.address_params.contains(&local) {
                let ty = render_ty(self.tcx, local_ty);
                let value = self.fresh();
                writeln!(self.out, "  {value} = load {ty}, ptr %p{i}").unwrap();
                writeln!(self.out, "  store {ty} {value}, ptr {slot}").unwrap();
                continue;
            }
            if self.param_read_in_place(i) {
                continue;
            }
            if self.param_is_by_pointer(i) {
                let bytes = crate::ty::aggregate_copy_bytes(self.tcx, local_ty);
                writeln!(
                    self.out,
                    "  call void @llvm.memcpy.p0.p0.i64(ptr {slot}, ptr %p{i}, i64 {bytes}, i1 false)"
                )
                .unwrap();
            } else {
                let ty = render_ty(self.tcx, local_ty);
                writeln!(self.out, "  store {ty} %p{i}, ptr {slot}").unwrap();
            }
        }
    }
}

/// `true` when `text` holds a call a panic report can be raised under, so the
/// frame line the report shows has to be written ahead of it.
///
/// A panic helper is excluded: the cold block it sits in writes its own line.
/// An LLVM intrinsic is excluded too - it runs no Gossamer code, so no report
/// reads a frame while it runs. A call through a value is included, since a
/// closure body raises like any other callee.
/// The blocks that jump to each block of `body`, by block id. A landing pad,
/// which only an unwinding call reaches, has none.
fn block_predecessors(body: &gossamer_mir::Body) -> Vec<Vec<usize>> {
    use gossamer_mir::Terminator;
    let mut preds = vec![Vec::new(); body.blocks.len()];
    for (index, block) in body.blocks.iter().enumerate() {
        let targets: Vec<usize> = match &block.terminator {
            Terminator::Goto { target }
            | Terminator::Assert { target, .. }
            | Terminator::Drop { target, .. } => vec![target.as_u32() as usize],
            Terminator::SwitchInt { arms, default, .. } => arms
                .iter()
                .map(|(_, target)| target.as_u32() as usize)
                .chain(std::iter::once(default.as_u32() as usize))
                .collect(),
            Terminator::Call { target, .. } => target
                .iter()
                .map(|target| target.as_u32() as usize)
                .collect(),
            _ => Vec::new(),
        };
        for target in targets {
            if let Some(list) = preds.get_mut(target) {
                list.push(index);
            }
        }
    }
    preds
}

fn text_reads_frame_line(text: &str) -> bool {
    text.lines().any(|line| {
        let trimmed = line.trim_start();
        let after = trimmed
            .strip_prefix("call ")
            .or_else(|| trimmed.split_once(" = call ").map(|(_, rest)| rest));
        let Some(after) = after else {
            return false;
        };
        match after.find('@') {
            None => true,
            Some(at) => {
                let symbol = &after[at..];
                !(symbol.starts_with("@gos_rt_panic")
                    || symbol.starts_with("@gos_rt_stack_")
                    || symbol.starts_with("@llvm."))
            }
        }
    })
}

/// `true` when the text written since `mark`, outside the `cold` ranges,
/// holds a call a panic report can be raised under.
fn hot_text_reads_frame_line(out: &str, mark: usize, cold: &[(usize, usize)]) -> bool {
    let mut spans: Vec<(usize, usize)> = cold.iter().copied().filter(|(s, _)| *s >= mark).collect();
    spans.sort_unstable();
    let mut cursor = mark;
    for (start, end) in spans {
        if start > cursor && text_reads_frame_line(&out[cursor..start]) {
            return true;
        }
        cursor = cursor.max(end);
    }
    cursor < out.len() && text_reads_frame_line(&out[cursor..])
}

/// Whether every mention of `param` in `body` reads its value: no store to it
/// or into it, no borrow, no call answering into it or that `call_writes`
/// says may write the argument it is handed, and no helper handed the address
/// of its slot, which may write through it.
fn param_only_read(
    body: &gossamer_mir::Body,
    param: Local,
    call_writes: &dyn Fn(&gossamer_mir::Operand, usize) -> bool,
) -> bool {
    use gossamer_mir::{Operand, Rvalue, StatementKind, Terminator};
    let mentions = |op: &Operand| matches!(op, Operand::Copy(p) if p.local == param);
    for block in &body.blocks {
        for stmt in &block.stmts {
            match &stmt.kind {
                StatementKind::Assign { place, rvalue } => {
                    if place.local == param {
                        return false;
                    }
                    match rvalue {
                        Rvalue::Ref { place, .. } if place.local == param => return false,
                        Rvalue::CallIntrinsic { name, args }
                            if args.iter().any(mentions)
                                && (!name.starts_with("gos_rt_")
                                    || super::stmt::takes_slot_address(name)) =>
                        {
                            return false;
                        }
                        _ => {}
                    }
                }
                StatementKind::Nop
                | StatementKind::StorageLive(_)
                | StatementKind::StorageDead(_) => {}
                _ => return false,
            }
        }
        match &block.terminator {
            Terminator::Call { destination, .. } if destination.local == param => return false,
            Terminator::Call { callee, args, .. }
                if args
                    .iter()
                    .enumerate()
                    .any(|(n, arg)| mentions(arg) && call_writes(callee, n)) =>
            {
                return false;
            }
            Terminator::Drop { place, .. } if place.local == param => return false,
            _ => {}
        }
    }
    true
}

/// The name a panic report gives the body `name`.
pub(super) fn frame_name<'a>(name: &'a str, tcx: &'a gossamer_types::TyCtxt) -> &'a str {
    gossamer_mir::report_name(name, tcx)
}
