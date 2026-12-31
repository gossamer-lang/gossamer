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

/// The runtime calls that serve a handler until the server stops. The others
/// that take a handler run once per request or per test.
const SERVES_UNTIL_SHUTDOWN: &[&str] = &[
    "gos_rt_http_serve",
    "gos_rt_http_serve_tls",
    "gos_rt_http_serve_tls_live",
    "gos_rt_http_server_serve",
    "gos_rt_ws_serve",
];

/// What the runtime's stored handler answers when a dispatch shim calls it.
///
/// Win64 returns a `Result` carrier through xmm0 rather than the general
/// register pair, and the backends emit that thunk only for a shim named
/// in `gossamer_abi::I128_HANDLER_REGISTRATIONS`. A handler that answers
/// nothing needs no such arrangement.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HandlerReturn {
    Carrier,
    Unit,
}

use super::*;

use super::Builder;

impl<'a> Builder<'a> {
    pub(crate) fn emit_single_arg_call(
        &mut self,
        name: &'static str,
        receiver: Local,
        ret_ty: Ty,
        span: Span,
    ) -> Local {
        let dest = self.fresh(ret_ty);
        let next = self.new_block(span);
        self.terminate(Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name.to_string())),
            args: vec![Operand::Copy(Place::local(receiver))],
            destination: Place::local(dest),
            target: Some(next),
        });
        self.set_current(next);
        dest
    }

    /// `param` with the generic arguments the call site instantiated
    /// `callee_ty` with substituted into it.
    ///
    /// A callee's declared parameter types name its own type parameters, so
    /// a `Fn(T) -> U` parameter reaches the argument lowering as the
    /// template wrote it. Anything that reads register classes off that
    /// signature needs the types the call site actually passes.
    pub(crate) fn instantiate_param_ty(&mut self, callee_ty: Ty, param: Ty) -> Ty {
        let gossamer_types::TyKind::FnDef { substs, .. } = self.tcx.kind_of(callee_ty).clone()
        else {
            return param;
        };
        if substs.as_slice().is_empty() {
            return param;
        }
        let subst_tys = crate::monomorph::subst_type_arguments(&substs);
        crate::monomorph::subst_param_ty(self.tcx, param, &subst_tys)
    }

    /// The `Fn` type of the function in `local`, or `None` when there is none
    /// or its signature is generic.
    pub(crate) fn callable_type_of(&mut self, local: Local) -> Option<Ty> {
        use gossamer_types::TyKind;
        let sig = match self.tcx.kind_of(self.locals[local.0 as usize].ty) {
            TyKind::FnDef { def, substs } if substs.is_empty() => gossamer_types::FnSig {
                inputs: self.fn_inputs.get(def)?.clone(),
                output: *self.fn_returns.get(def)?,
            },
            TyKind::FnPtr(sig) if self.local_fn_name.contains_key(&local) => sig.clone(),
            _ => return None,
        };
        let callable = self.tcx.intern(TyKind::FnTrait(sig));
        (!self.tcx.ty_contains_param(callable)).then_some(callable)
    }

    /// [`Self::instantiate_param_ty`] for a callee named without a `FnDef`, a
    /// method among them: the instantiation is read off the argument's own
    /// type, matched position by position against the parameter's.
    pub(crate) fn instantiate_param_ty_from_arg(&mut self, param: Ty, arg: Ty) -> Ty {
        // A named function binds a callable parameter through its signature:
        // `commands` handed to `Fn(M) -> Vec<Command>` says what `M` is.
        let arg = match self.tcx.kind_of(arg).clone() {
            gossamer_types::TyKind::FnDef { def, .. } => {
                match (self.fn_inputs.get(&def), self.fn_returns.get(&def)) {
                    (Some(inputs), Some(output)) => {
                        let sig = gossamer_types::FnSig {
                            inputs: inputs.clone(),
                            output: *output,
                        };
                        self.tcx.intern(gossamer_types::TyKind::FnTrait(sig))
                    }
                    _ => arg,
                }
            }
            _ => arg,
        };
        let mut resolved = Vec::new();
        crate::monomorph::bind_template_params(self.tcx, param, arg, &mut resolved);
        if resolved.is_empty() {
            return param;
        }
        crate::monomorph::subst_param_ty(self.tcx, param, &resolved)
    }

    pub(crate) fn coerce_to_fn_trait_if_needed(
        &mut self,
        source_local: Local,
        expected: Ty,
        span: Span,
    ) -> Local {
        use gossamer_types::TyKind;
        let expected_kind = self.tcx.kind_of(expected).clone();
        let sig_opt = match &expected_kind {
            TyKind::FnTrait(sig) | TyKind::FnPtr(sig) => Some(sig.clone()),
            _ => return source_local,
        };
        let Some(sig) = sig_opt else {
            return source_local;
        };
        let source_ty = self.locals[source_local.0 as usize].ty;
        let source_kind = self.tcx.kind_of(source_ty);
        let source_kind_owned = source_kind.clone();
        // Wrap when the source is a genuine fn item (`FnDef`)
        // OR a local that the MIR builder marked as holding a
        // function-name string constant (the lift-closures pass
        // produces these for non-capturing closures: the local
        // ends up Copy(Const(Str("__closure_N"))) - a rodata
        // pointer, NOT a callable address). FnPtr-typed locals
        // are already env_ptr-shaped after this round of fixes,
        // so re-wrapping them would double-indirect; FnTrait and
        // Closure values are env-shaped by construction.
        let names_a_fn = self.local_fn_name.contains_key(&source_local);
        let needs_wrap = matches!(source_kind, TyKind::FnDef { .. }) || names_a_fn;
        if !needs_wrap {
            return source_local;
        }
        let env_ty = expected;
        // Only the environment carries the callable type, so that type says an
        // environment is owned here and the drop passes reclaim it. The sizes,
        // offsets, thunk address, and store sinks around it are plain words.
        let i64_ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
        let unit_ty = self.tcx.unit();
        // Allocate the env blob: 16 bytes (thunk ptr + real fn ptr). It is
        // reference-counted like a capturing closure's, so every callable
        // value reaches its owner in one shape and one predicate decides who
        // reclaims it. The blob holds two code addresses and no managed
        // child, hence the empty meta symbol.
        let size_local = self.fresh(i64_ty);
        self.emit_assign(
            Place::local(size_local),
            Rvalue::Use(Operand::Const(ConstValue::Int(16))),
            span,
        );
        let env_local = self.fresh(env_ty);
        self.emit_assign(
            Place::local(env_local),
            Rvalue::CallIntrinsic {
                name: "gos_rc_alloc",
                args: vec![
                    Operand::Copy(Place::local(size_local)),
                    Operand::Const(ConstValue::Str(String::new())),
                ],
            },
            span,
        );
        // Resolve the per-shape thunk name. Encodes input + return
        // types so the backend can synthesize a thunk with the
        // correct calling convention regardless of arg / ret types.
        let thunk_name = mangle_callable_shape(self.tcx, &sig);
        let tramp_addr_local = self.fresh(i64_ty);
        self.emit_assign(
            Place::local(tramp_addr_local),
            Rvalue::CallIntrinsic {
                name: "gos_fn_addr",
                args: vec![Operand::Const(ConstValue::Str(thunk_name))],
            },
            span,
        );
        let zero_local = self.fresh(i64_ty);
        self.emit_assign(
            Place::local(zero_local),
            Rvalue::Use(Operand::Const(ConstValue::Int(0))),
            span,
        );
        let sink_a = self.fresh(unit_ty);
        self.emit_assign(
            Place::local(sink_a),
            Rvalue::CallIntrinsic {
                name: "gos_store",
                args: vec![
                    Operand::Copy(Place::local(env_local)),
                    Operand::Copy(Place::local(zero_local)),
                    Operand::Copy(Place::local(tramp_addr_local)),
                ],
            },
            span,
        );
        let eight_local = self.fresh(i64_ty);
        self.emit_assign(
            Place::local(eight_local),
            Rvalue::Use(Operand::Const(ConstValue::Int(8))),
            span,
        );
        // When the source local was bound to a fn name via
        // `let c = some_fn_name` (e.g. a lifted non-capturing
        // closure), its slot holds the address of the *string*
        // (the way the MIR encodes a `def: None` path), not the
        // function. Resolve to the real fn address via
        // `gos_fn_addr` so the trampoline forwards to the actual
        // code. Direct fn references (FnDef/FnPtr-typed locals)
        // already hold the right value.
        // A generic function item named as a value carries its instantiation
        // in its own type, and monomorphisation points that value at the
        // specialised copy. Its name alone would take the template's address.
        let instantiated_item = matches!(
            source_kind_owned,
            TyKind::FnDef { ref substs, .. } if !substs.is_empty()
        );
        let real_fn_operand = if instantiated_item {
            Operand::Copy(Place::local(source_local))
        } else if let Some(name) = self.local_fn_name.get(&source_local).cloned() {
            self.local_wrapped_fn.insert(env_local, name.clone());
            let addr_local = self.fresh(i64_ty);
            self.emit_assign(
                Place::local(addr_local),
                Rvalue::CallIntrinsic {
                    name: "gos_fn_addr",
                    args: vec![Operand::Const(ConstValue::Str(name))],
                },
                span,
            );
            Operand::Copy(Place::local(addr_local))
        } else {
            Operand::Copy(Place::local(source_local))
        };
        let sink_b = self.fresh(unit_ty);
        self.emit_assign(
            Place::local(sink_b),
            Rvalue::CallIntrinsic {
                name: "gos_store",
                args: vec![
                    Operand::Copy(Place::local(env_local)),
                    Operand::Copy(Place::local(eight_local)),
                    real_fn_operand,
                ],
            },
            span,
        );
        env_local
    }

    /// Lowers `spawn(f) -> JoinHandle<T>`. The callable `f` is coerced
    /// into the closure env-blob shape (`[code_ptr, captures…]`); the
    /// entry address sits at offset 0 and the blob itself is the env
    /// passed as the implicit first argument. The runtime helper runs
    /// it on a goroutine and threads the outcome back through the
    /// handle's `gos_rt_join`.
    pub(crate) fn lower_spawn(
        &mut self,
        f_expr: &HirExpr,
        reason: Option<&HirExpr>,
        span: Span,
    ) -> Option<Local> {
        use gossamer_types::TyKind;
        // The spawned closure's captures escape to the new goroutine:
        // switch any RC-managed capture to atomic reference counting
        // before it's copied into the env. Captures are free-variable
        // expressions (paths), so re-lowering them here is idempotent.
        if let gossamer_hir::HirExprKind::LiftedClosure { captures, .. } = &f_expr.kind {
            for cap in captures.clone() {
                if let Some(c) = self.lower_expr(&cap) {
                    self.emit_mark_shared_if_rc(c, span);
                }
            }
        }
        let f_local = self.lower_expr(f_expr)?;
        let f_ty = self.locals[f_local.0 as usize].ty;
        let i64_ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
        // The handle's element type is the callable's return type when
        // it is statically known; otherwise default to i64 (the raw
        // 8-byte slot the runtime carries).
        let elem = match self.tcx.kind_of(f_ty).clone() {
            TyKind::FnTrait(sig) | TyKind::FnPtr(sig) => sig.output,
            _ => i64_ty,
        };
        // Coerce a bare fn / non-capturing closure into the env-blob
        // shape so `code = load(env+0)` is uniform; capturing closures
        // are already env-shaped and pass through unchanged.
        let fn_trait_ty = self.tcx.intern(TyKind::FnTrait(gossamer_types::FnSig {
            inputs: Vec::new(),
            output: elem,
        }));
        let env_local = self.coerce_to_fn_trait_if_needed(f_local, fn_trait_ty, span);
        // The environment reaches a second goroutine, so its count becomes
        // atomic and the child takes a share of its own. The child gives that
        // share back however it leaves, which is what lets the spawning frame
        // release its own share at the end of the scope that built it - a loop
        // that spawns per iteration then holds one environment, not all of them.
        self.emit_mark_shared_if_rc(env_local, span);
        let unit_ty = self.tcx.unit();
        let child_share = self.fresh(unit_ty);
        self.emit_assign(
            Place::local(child_share),
            Rvalue::CallIntrinsic {
                name: "gos_rt_rc_retain",
                args: vec![Operand::Copy(Place::local(env_local))],
            },
            span,
        );
        let code_local = self.fresh(i64_ty);
        self.emit_assign(
            Place::local(code_local),
            Rvalue::CallIntrinsic {
                name: "gos_load",
                args: vec![
                    Operand::Copy(Place::local(env_local)),
                    Operand::Const(ConstValue::Int(0)),
                ],
            },
            span,
        );
        let handle_ty = self.tcx.intern(TyKind::JoinHandle(elem));
        let dest = self.fresh(handle_ty);
        let next = self.new_block(span);
        // How the callable's return crosses the spawn boundary. A
        // `Result` or an `Option` comes back in two registers, so the
        // runtime has to read both and copy them into a cell; reading
        // one word would keep the discriminant and drop the payload.
        let (ret_words, err_kind) = self.spawn_return_shape(elem);
        let ret_words_local = self.fresh(i64_ty);
        self.emit_assign(
            Place::local(ret_words_local),
            Rvalue::Use(Operand::Const(ConstValue::Int(i128::from(ret_words)))),
            span,
        );
        let err_kind_local = self.fresh(i64_ty);
        self.emit_assign(
            Place::local(err_kind_local),
            Rvalue::Use(Operand::Const(ConstValue::Int(i128::from(err_kind)))),
            span,
        );
        // The `reason:` label, or the empty string when the spawn carried
        // none. The cohort reads it on this goroutine, before the child is
        // queued, and names the child by it in its reports.
        let reason_operand = match reason {
            Some(expr) => match self.lower_expr(expr) {
                Some(local) => Operand::Copy(Place::local(local)),
                None => Operand::Const(ConstValue::Str(String::new())),
            },
            None => Operand::Const(ConstValue::Str(String::new())),
        };
        self.terminate(Terminator::Call {
            callee: Operand::Const(ConstValue::Str("gos_rt_spawn_ex".to_string())),
            args: vec![
                Operand::Copy(Place::local(code_local)),
                Operand::Copy(Place::local(env_local)),
                Operand::Copy(Place::local(ret_words_local)),
                Operand::Copy(Place::local(err_kind_local)),
                reason_operand,
            ],
            destination: Place::local(dest),
            target: Some(next),
        });
        self.set_current(next);
        // What the goroutine returns, so the runtime can free a result that is
        // never joined, and count one that is wider than a word.
        let carrier = self.is_result_or_option_adt(elem);
        let copied = carrier
            || self.tcx.is_wide_int(elem)
            || (self.tcx.elem_is_addressed_aggregate(elem) && !self.is_by_value_enum_ty(elem));
        let meta = if copied {
            // As for any boxed value, the layout that lists every counted field
            // is used when the type has one.
            let copy_meta = self.ensure_aggr_copy_meta(elem);
            let box_meta = if carrier {
                self.ensure_carrier_box_meta(elem)
            } else {
                None
            };
            self.ensure_aggr_struct_meta(elem)
                .or(box_meta)
                .or(copy_meta)
        } else {
            None
        };
        let returned = match self.tcx.kind_of(elem) {
            _ if meta.is_some() => {
                let bytes = if carrier {
                    16
                } else {
                    self.type_slot_bytes(elem).max(8)
                };
                Some(format!("B{bytes}"))
            }
            TyKind::String => Some("S".to_string()),
            TyKind::Vec(_) | TyKind::Slice(_) => Some("V".to_string()),
            TyKind::JsonValue => Some("J".to_string()),
            // A closure comes back as its environment, which is counted.
            TyKind::FnPtr(_) => Some("R".to_string()),
            _ if self.tcx.is_counted_node(elem) => Some("R".to_string()),
            _ => crate::lower::helpers::table_payload_kind(self.tcx, elem).map(|kind| {
                let table = match kind {
                    5 => "M",
                    6 => "E",
                    7 => "D",
                    _ => "V",
                };
                table.to_string()
            }),
        };
        let setters = [
            ("gos_rt_chan_set_elem_desc", returned),
            ("gos_rt_chan_set_result_meta", meta),
        ];
        for (name, shape) in setters {
            let Some(shape) = shape else { continue };
            let unit = self.tcx.unit();
            let sink = self.fresh(unit);
            self.emit_assign(
                Place::local(sink),
                Rvalue::CallIntrinsic {
                    name,
                    args: vec![
                        Operand::Copy(Place::local(dest)),
                        Operand::Const(ConstValue::Str(shape)),
                    ],
                },
                span,
            );
        }
        Some(dest)
    }

    /// `httptest::record(handler, method, path, body)` - calls a handler
    /// with a request built in memory. Same handler dispatch as
    /// [`Self::lower_http_serve`], with the request's parts in place of an
    /// address and no listener at all.
    pub(crate) fn lower_httptest_record(
        &mut self,
        handler_expr: &HirExpr,
        method_expr: &HirExpr,
        path_expr: &HirExpr,
        body_expr: &HirExpr,
        span: Span,
    ) -> Option<Local> {
        let method_local = self.lower_expr(method_expr)?;
        let path_local = self.lower_expr(path_expr)?;
        let body_local = self.lower_expr(body_expr)?;
        let handler_local = self.lower_expr(handler_expr)?;
        let fn_addr_local = self.handler_fn_addr_local(handler_local, "serve", span)?;
        let result_ty = self.result_response_error_adt_ty();
        let dest = self.terminate_handler_dispatch(
            "gos_rt_httptest_record",
            &[method_local, path_local, body_local],
            handler_local,
            fn_addr_local,
            HandlerReturn::Carrier,
            result_ty,
            span,
        );
        Some(dest)
    }

    /// `server.serve(handler)` - the `http::Server` counterpart of
    /// [`Self::lower_http_serve`]. The server carries its own listener and
    /// limits, so only the handler's environment and dispatch address
    /// cross with it.
    pub(crate) fn lower_http_server_serve(
        &mut self,
        server_local: Local,
        handler_expr: &HirExpr,
        span: Span,
    ) -> Option<Local> {
        let handler_local = self.lower_expr(handler_expr)?;
        let fn_addr_local = self.handler_fn_addr_local(handler_local, "serve", span)?;
        let result_ty = self.result_unit_error_adt_ty();
        let dest = self.terminate_handler_dispatch(
            "gos_rt_http_server_serve",
            &[server_local],
            handler_local,
            fn_addr_local,
            HandlerReturn::Carrier,
            result_ty,
            span,
        );
        Some(dest)
    }

    pub(crate) fn lower_http_serve(
        &mut self,
        addr_expr: &HirExpr,
        handler_expr: &HirExpr,
        _ty: Ty,
        span: Span,
    ) -> Option<Local> {
        let addr_local = self.lower_expr(addr_expr)?;
        let handler_local = self.lower_expr(handler_expr)?;
        let fn_addr_local = self.handler_fn_addr_local(handler_local, "serve", span)?;
        // The runtime shim returns the packed `Result<(), Error>`
        // directly: `Err` on bind failure, `Ok(())` when the accept
        // loop exits. Typing the destination as the Result ADT keeps
        // `match http::serve(..) { Err(e) => println!("{}", e) }`
        // lowering with a DynError-typed `e` instead of a void
        // binding (the LLVM `sext void` regression).
        let result_ty = self.result_unit_error_adt_ty();
        let dest = self.terminate_handler_dispatch(
            "gos_rt_http_serve",
            &[addr_local],
            handler_local,
            fn_addr_local,
            HandlerReturn::Carrier,
            result_ty,
            span,
        );
        Some(dest)
    }

    /// `http::serve_tls(addr, cert_pem, key_pem, handler)` - TLS variant
    /// of [`Self::lower_http_serve`]. Threads the certificate and key
    /// PEM ahead of the handler env + serve-method address so the
    /// runtime terminates TLS before dispatching back into Gossamer.
    pub(crate) fn lower_http_serve_tls(
        &mut self,
        addr_expr: &HirExpr,
        cert_expr: &HirExpr,
        key_expr: &HirExpr,
        handler_expr: &HirExpr,
        _ty: Ty,
        span: Span,
    ) -> Option<Local> {
        let addr_local = self.lower_expr(addr_expr)?;
        let cert_local = self.lower_expr(cert_expr)?;
        let key_local = self.lower_expr(key_expr)?;
        let handler_local = self.lower_expr(handler_expr)?;
        let fn_addr_local = self.handler_fn_addr_local(handler_local, "serve", span)?;
        let result_ty = self.result_unit_error_adt_ty();
        let dest = self.terminate_handler_dispatch(
            "gos_rt_http_serve_tls",
            &[addr_local, cert_local, key_local],
            handler_local,
            fn_addr_local,
            HandlerReturn::Carrier,
            result_ty,
            span,
        );
        Some(dest)
    }

    /// `http::__serve_tls_live(addr, config_id, handler)`: serves TLS with
    /// the live configuration the id names, which the runtime reads for each
    /// accepted connection.
    pub(crate) fn lower_http_serve_tls_live(
        &mut self,
        addr_expr: &HirExpr,
        id_expr: &HirExpr,
        handler_expr: &HirExpr,
        span: Span,
    ) -> Option<Local> {
        let addr_local = self.lower_expr(addr_expr)?;
        let id_local = self.lower_expr(id_expr)?;
        let handler_local = self.lower_expr(handler_expr)?;
        let fn_addr_local = self.handler_fn_addr_local(handler_local, "serve", span)?;
        let result_ty = self.result_unit_error_adt_ty();
        let dest = self.terminate_handler_dispatch(
            "gos_rt_http_serve_tls_live",
            &[addr_local, id_local],
            handler_local,
            fn_addr_local,
            HandlerReturn::Carrier,
            result_ty,
            span,
        );
        Some(dest)
    }

    /// Terminates the current block with a handler-dispatch call to
    /// `symbol`: the `leading` arguments, then the handler's environment
    /// and its dispatch address, answering the call's destination local.
    ///
    /// The address argument's position is what a backend keys the Win64
    /// carrier-return thunk on, so a dispatch whose handler answers a
    /// `Result` must be listed in [`gossamer_abi::I128_HANDLER_REGISTRATIONS`]
    /// at exactly the position this builds.
    fn terminate_handler_dispatch(
        &mut self,
        symbol: &str,
        leading: &[Local],
        handler_local: Local,
        fn_addr_local: Local,
        returns: HandlerReturn,
        result_ty: Ty,
        span: Span,
    ) -> Local {
        let addr_index = leading.len() + 1;
        debug_assert!(
            returns == HandlerReturn::Unit
                || gossamer_abi::I128_HANDLER_REGISTRATIONS.contains(&(symbol, addr_index)),
            "{symbol} dispatches a carrier-returning handler, so it belongs in \
             I128_HANDLER_REGISTRATIONS at address index {addr_index}"
        );
        self.mark_handler_shared(handler_local, span);
        if SERVES_UNTIL_SHUTDOWN.contains(&symbol) {
            let server = (symbol == "gos_rt_http_server_serve").then(|| leading[0]);
            self.pin_handler(handler_local, server, span);
        }
        let mut args: Vec<Operand> = leading
            .iter()
            .map(|local| Operand::Copy(Place::local(*local)))
            .collect();
        args.push(Operand::Copy(Place::local(handler_local)));
        args.push(Operand::Copy(Place::local(fn_addr_local)));
        let dest = self.fresh(result_ty);
        let next = self.new_block(span);
        self.terminate(Terminator::Call {
            callee: Operand::Const(ConstValue::Str(symbol.to_string())),
            args,
            destination: Place::local(dest),
            target: Some(next),
        });
        self.set_current(next);
        dest
    }

    /// Pins a handler's data before a server starts using it.
    /// Requests on every core read the same routes, settings, and startup data.
    /// Without pinning, each copy would update a reference count shared by all
    /// cores. Pinned data is never freed, so this is only for calls that serve
    /// until the server stops. The runtime pins its own handlers (routers and
    /// middleware), because it knows their layout.
    /// The runtime decides whether pinning is allowed, since a program that keeps
    /// replacing its server must free the old handlers. `server` is the
    /// `http::Server`, if there is one.
    fn pin_handler(&mut self, handler_local: Local, server: Option<Local>, span: Span) {
        if self.is_runtime_handler(handler_local) {
            return;
        }
        let ty = self.locals[handler_local.0 as usize].ty;
        let value = Operand::Copy(Place::local(handler_local));
        let (name, args) = if self.is_closure_handler(handler_local) || self.tcx.is_rc_managed(ty) {
            ("gos_rt_rc_pin", vec![value])
        } else if self.is_inline_aggregate_ty(ty)
            && let Some(meta) = self.ensure_aggr_struct_meta(ty)
        {
            let meta = Operand::Const(ConstValue::Str(meta));
            ("gos_rt_aggr_pin_children", vec![value, meta])
        } else {
            return;
        };
        let int_ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
        let keeps = self.fresh(int_ty);
        let asked = self.new_block(span);
        self.terminate(Terminator::Call {
            callee: Operand::Const(ConstValue::Str("gos_rt_http_keeps_handler".to_string())),
            args: vec![
                server.map_or(Operand::Const(ConstValue::Int(-1)), |server| {
                    Operand::Copy(Place::local(server))
                }),
            ],
            destination: Place::local(keeps),
            target: Some(asked),
        });
        self.set_current(asked);
        let pins = self.new_block(span);
        let next = self.new_block(span);
        self.terminate(Terminator::SwitchInt {
            discriminant: Operand::Copy(Place::local(keeps)),
            arms: vec![(0, next)],
            default: pins,
        });
        self.set_current(pins);
        let unit_ty = self.tcx.unit();
        let dest = self.fresh(unit_ty);
        self.emit_assign(
            Place::local(dest),
            Rvalue::CallIntrinsic { name, args },
            span,
        );
        self.terminate(Terminator::Goto { target: next });
        self.set_current(next);
    }

    /// Whether a handler is the runtime's own (a router, a middleware) or a
    /// named function, which holds nothing.
    fn is_runtime_handler(&self, handler_local: Local) -> bool {
        let handler_ty = self.locals[handler_local.0 as usize].ty;
        self.local_runtime_kind
            .get(&handler_local)
            .copied()
            .or_else(|| self.runtime_kind_from_ty(handler_ty))
            .is_some()
            || self.local_fn_name.contains_key(&handler_local)
    }

    /// Whether a handler is a closure, whose value is its environment.
    fn is_closure_handler(&self, handler_local: Local) -> bool {
        self.local_closure.contains_key(&handler_local)
            || matches!(
                self.tcx.kind_of(self.locals[handler_local.0 as usize].ty),
                gossamer_types::TyKind::FnTrait(_) | gossamer_types::TyKind::Closure { .. }
            )
    }

    /// Marks what a handler holds as shared before a server is handed it.
    ///
    /// A server runs the handler for each connection on a goroutine of its
    /// own, so the values it reaches are counted from several workers at once
    /// and have to count their shares atomically. The mark runs here, on the
    /// thread that built the handler, before any connection exists. A closure
    /// is its environment, a counted node; a struct handler marks its counted
    /// fields; a runtime handler (a router, a middleware) was marked when the
    /// handler it wraps was registered with it.
    pub(crate) fn mark_handler_shared(&mut self, handler_local: Local, span: Span) {
        if self.is_runtime_handler(handler_local) {
            return;
        }
        if !self.is_closure_handler(handler_local) {
            self.emit_mark_shared_if_rc(handler_local, span);
            return;
        }
        let unit_ty = self.tcx.unit();
        let dest = self.fresh(unit_ty);
        let next = self.new_block(span);
        self.terminate(Terminator::Call {
            callee: Operand::Const(ConstValue::Str("gos_rt_rc_mark_shared".to_string())),
            args: vec![Operand::Copy(Place::local(handler_local))],
            destination: Place::local(dest),
            target: Some(next),
        });
        self.set_current(next);
    }

    /// Resolves a handler value's dispatch method (`method`) to a
    /// `gos_fn_addr` local. If the handler is a stateful runtime type
    /// (Router / FileServer / Proxy / Middleware), its `serve` lives in
    /// gossamer-runtime; otherwise the user-defined `{T}::{method}` is
    /// looked up. Shared by the HTTP serve lowerings (`serve`) and the
    /// WebSocket serve lowering (`handle`).
    fn handler_fn_addr_local(
        &mut self,
        handler_local: Local,
        method: &str,
        span: Span,
    ) -> Option<Local> {
        // A handler built here carries its construction tag; one arriving
        // as a parameter - the shape `go run(server, app)` takes - carries
        // none, so its named type answers instead. Without that a `Router`
        // passed in reached a struct-method symbol nothing declares.
        let handler_ty = self.locals[handler_local.0 as usize].ty;
        let handler_runtime_kind = self
            .local_runtime_kind
            .get(&handler_local)
            .copied()
            .or_else(|| self.runtime_kind_from_ty(handler_ty));
        let serve_fn_name = match handler_runtime_kind {
            Some("http::Router") => "gos_rt_router_serve".to_string(),
            Some("http::FileServer") => "gos_rt_file_server_serve".to_string(),
            Some("http::Proxy") => "gos_rt_proxy_forward".to_string(),
            Some("http::Middleware") => "gos_rt_middleware_serve".to_string(),
            _ => {
                // A plain `fn` is a handler in its own right. It carries no
                // environment, so it dispatches through its synthesized
                // env-ignoring thunk and the runtime keeps one call shape for
                // every handler form. A closure is already env-shaped: the
                // handler value IS its environment.
                if let Some(fn_name) = self.local_fn_name.get(&handler_local).cloned() {
                    crate::lower::helpers::handler_env_wrap_name(&fn_name)
                } else if let Some(closure_name) = self.local_closure.get(&handler_local).cloned() {
                    self.handler_dispatch_symbol(closure_name)
                } else if let Some(fn_addr_local) = self.callable_handler_code(handler_local, span)
                {
                    return Some(fn_addr_local);
                } else {
                    let handler_ty = self.locals[handler_local.0 as usize].ty;
                    self.handler_method_symbol(handler_ty, method)?
                }
            }
        };
        let i64_ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
        let fn_addr_local = self.fresh(i64_ty);
        self.emit_assign(
            Place::local(fn_addr_local),
            Rvalue::CallIntrinsic {
                name: "gos_fn_addr",
                args: vec![Operand::Const(ConstValue::Str(serve_fn_name))],
            },
            span,
        );
        Some(fn_addr_local)
    }

    /// `websocket::serve(addr, handler)` - binds a WebSocket listener and
    /// dispatches each upgraded connection to the handler's
    /// `handle(&self, ws: i64)` method. Mirrors [`Self::lower_http_serve`]:
    /// passes the handler env + `gos_fn_addr("{T}::handle")` so the
    /// runtime can call back into Gossamer code per connection.
    pub(crate) fn lower_websocket_serve(
        &mut self,
        addr_expr: &HirExpr,
        handler_expr: &HirExpr,
        _ty: Ty,
        span: Span,
    ) -> Option<Local> {
        let addr_local = self.lower_expr(addr_expr)?;
        let handler_local = self.lower_expr(handler_expr)?;
        let fn_addr_local = self.handler_fn_addr_local(handler_local, "handle", span)?;
        let result_ty = self.result_unit_error_adt_ty();
        let dest = self.terminate_handler_dispatch(
            "gos_rt_ws_serve",
            &[addr_local],
            handler_local,
            fn_addr_local,
            HandlerReturn::Unit,
            result_ty,
            span,
        );
        Some(dest)
    }

    /// `websocket::upgrade(request, handler)` - answers the `101` handshake
    /// and offers the request's connection to the handler's
    /// `handle(&self, ws)` method, passed as for [`Self::lower_websocket_serve`].
    pub(crate) fn lower_websocket_upgrade(
        &mut self,
        request_expr: &HirExpr,
        handler_expr: &HirExpr,
        span: Span,
    ) -> Option<Local> {
        let request_local = self.lower_expr(request_expr)?;
        let handler_local = self.lower_expr(handler_expr)?;
        let fn_addr_local = self.handler_fn_addr_local(handler_local, "handle", span)?;
        let result_ty = self.result_response_error_adt_ty();
        let dest = self.terminate_handler_dispatch(
            "gos_rt_ws_upgrade",
            &[request_local],
            handler_local,
            fn_addr_local,
            HandlerReturn::Unit,
            result_ty,
            span,
        );
        Some(dest)
    }

    pub(crate) fn lower_http2_bind_and_run_h2c(
        &mut self,
        addr_expr: &HirExpr,
        handler_expr: &HirExpr,
        _ty: Ty,
        span: Span,
    ) -> Option<Local> {
        let addr_local = self.lower_expr(addr_expr)?;
        let handler_local = self.lower_expr(handler_expr)?;
        let handler_ty = self.locals[handler_local.0 as usize].ty;
        let serve_fn_name = self.handler_serve_symbol(handler_ty)?;
        self.mark_handler_shared(handler_local, span);
        self.pin_handler(handler_local, None, span);
        let i64_ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
        let fn_addr_local = self.fresh(i64_ty);
        self.emit_assign(
            Place::local(fn_addr_local),
            Rvalue::CallIntrinsic {
                name: "gos_fn_addr",
                args: vec![Operand::Const(ConstValue::Str(serve_fn_name))],
            },
            span,
        );
        // Same Result-typed destination shape as `lower_http_serve`.
        let result_ty = self.result_unit_error_adt_ty();
        let dest = self.fresh(result_ty);
        let next = self.new_block(span);
        self.terminate(Terminator::Call {
            callee: Operand::Const(ConstValue::Str("gos_rt_http2_bind_and_run_h2c".to_string())),
            args: vec![
                Operand::Copy(Place::local(addr_local)),
                Operand::Copy(Place::local(handler_local)),
                Operand::Copy(Place::local(fn_addr_local)),
            ],
            destination: Place::local(dest),
            target: Some(next),
        });
        self.set_current(next);
        Some(dest)
    }

    pub(crate) fn lower_flag_define(
        &mut self,
        name_expr: &HirExpr,
        specs_expr: &HirExpr,
        _ty: Ty,
        span: Span,
    ) -> Option<Local> {
        // Only handle the inline-array literal form. Dynamic specs
        // would need real runtime support - fall through to the
        // generic call dispatch (which produces a stub) so the rest
        // of the program still compiles.
        let HirExprKind::Array(gossamer_hir::HirArrayExpr::List(specs)) = &specs_expr.kind else {
            return None;
        };

        let i64_ty = self.tcx.int_ty(gossamer_types::IntTy::I64);

        // Step 1: `flag::Set::new(name)` -> set_local.
        let name_local = self.lower_expr(name_expr)?;
        let set_local = self.fresh(i64_ty);
        let after_new = self.new_block(span);
        self.terminate(Terminator::Call {
            callee: Operand::Const(ConstValue::Str("gos_rt_flag_set_new".to_string())),
            args: vec![Operand::Copy(Place::local(name_local))],
            destination: Place::local(set_local),
            target: Some(after_new),
        });
        self.set_current(after_new);
        self.local_runtime_kind.insert(set_local, "flag::Set");

        // Step 2: walk each spec, register it on the set, and stash
        // the resulting cell local + kind for the aggregate that
        // becomes the return value.
        let mut layout: Vec<(String, &'static str)> = Vec::with_capacity(specs.len());
        let mut cell_locals: Vec<Local> = Vec::with_capacity(specs.len());
        for spec in specs {
            let HirExprKind::Call {
                callee: spec_callee,
                args: spec_args,
            } = &spec.kind
            else {
                return None;
            };
            let HirExprKind::Path {
                segments: spec_segs,
                ..
            } = &spec_callee.kind
            else {
                return None;
            };
            let spec_path: String = spec_segs
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>()
                .join("::");
            let (rt_helper, cell_kind, default_ty): (&'static str, &'static str, Ty) =
                match spec_path.as_str() {
                    "flag::int" => ("gos_rt_flag_set_int", "flag::Cell::Int", i64_ty),
                    "flag::string" => (
                        "gos_rt_flag_set_string",
                        "flag::Cell::String",
                        self.tcx.string_ty(),
                    ),
                    "flag::bool" => (
                        "gos_rt_flag_set_bool",
                        "flag::Cell::Bool",
                        self.tcx.bool_ty(),
                    ),
                    _ => return None,
                };
            // spec args: (long, default, help, short)
            if spec_args.len() < 3 {
                return None;
            }
            let long_local = self.lower_expr(&spec_args[0])?;
            let default_local = self.lower_expr(&spec_args[1])?;
            let help_local = self.lower_expr(&spec_args[2])?;
            let short_expr = spec_args.get(3);

            // Recover the long-name string for the layout table. Only
            // string-literal long names are supported; dynamic names
            // would have to be looked up at runtime, defeating the
            // purpose of a static field map.
            let long_name = match &spec_args[0].kind {
                HirExprKind::Literal(gossamer_hir::HirLiteral::String(s)) => s.clone(),
                _ => return None,
            };

            // Coerce the default operand's type so cranelift's
            // signature for the runtime helper picks the right ABI
            // slot (string ptr / i64 / i8). The lowered local already
            // has the literal's type from `lower_expr`; the helper
            // still wants its own pinned ABI.
            let _ = default_ty;

            let cell_local = self.fresh(i64_ty);
            let after_reg = self.new_block(span);
            self.terminate(Terminator::Call {
                callee: Operand::Const(ConstValue::Str(rt_helper.to_string())),
                args: vec![
                    Operand::Copy(Place::local(set_local)),
                    Operand::Copy(Place::local(long_local)),
                    Operand::Copy(Place::local(default_local)),
                    Operand::Copy(Place::local(help_local)),
                ],
                destination: Place::local(cell_local),
                target: Some(after_reg),
            });
            self.set_current(after_reg);
            self.local_runtime_kind.insert(cell_local, cell_kind);

            // Optional short alias: `flag::int("count", ..., 'c')`.
            if let Some(short_arg) = short_expr {
                if let HirExprKind::Literal(gossamer_hir::HirLiteral::Char(ch)) = &short_arg.kind {
                    let short_local = self.fresh(i64_ty);
                    self.emit_assign(
                        Place::local(short_local),
                        Rvalue::Use(Operand::Const(ConstValue::Int(i128::from(*ch as u32)))),
                        span,
                    );
                    let unit_ty = self.tcx.unit();
                    let unit_dest = self.fresh(unit_ty);
                    let after_short = self.new_block(span);
                    self.terminate(Terminator::Call {
                        callee: Operand::Const(ConstValue::Str(
                            "gos_rt_flag_set_short".to_string(),
                        )),
                        args: vec![
                            Operand::Copy(Place::local(set_local)),
                            Operand::Copy(Place::local(short_local)),
                        ],
                        destination: Place::local(unit_dest),
                        target: Some(after_short),
                    });
                    self.set_current(after_short);
                }
            }

            layout.push((long_name, cell_kind));
            cell_locals.push(cell_local);
        }

        // Step 3: `set.parse(os::args())`. `gos_rt_os_args` returns
        // a pointer the parser recognises as the `argv + 1`
        // sentinel.
        let args_local = self.fresh(i64_ty);
        let after_args = self.new_block(span);
        self.terminate(Terminator::Call {
            callee: Operand::Const(ConstValue::Str("gos_rt_os_args".to_string())),
            args: vec![],
            destination: Place::local(args_local),
            target: Some(after_args),
        });
        self.set_current(after_args);
        let parse_dest = self.fresh(i64_ty);
        let after_parse = self.new_block(span);
        self.terminate(Terminator::Call {
            callee: Operand::Const(ConstValue::Str("gos_rt_flag_set_parse".to_string())),
            args: vec![
                Operand::Copy(Place::local(set_local)),
                Operand::Copy(Place::local(args_local)),
            ],
            destination: Place::local(parse_dest),
            target: Some(after_parse),
        });
        self.set_current(after_parse);

        // Step 4: build an aggregate of cell pointers as the result.
        // The aggregate's local picks up the layout table so field
        // access dispatches positionally. Each cell is i64-shaped
        // (a pointer) for codegen purposes.
        let agg_ty = self.tcx.intern(gossamer_types::TyKind::Tuple(
            (0..cell_locals.len()).map(|_| i64_ty).collect(),
        ));
        let dest = self.fresh(agg_ty);
        let operands: Vec<Operand> = cell_locals
            .iter()
            .map(|l| Operand::Copy(Place::local(*l)))
            .collect();
        self.emit_assign(
            Place::local(dest),
            Rvalue::Aggregate {
                kind: crate::AggregateKind::Tuple,
                operands,
            },
            span,
        );
        self.local_runtime_kind.insert(dest, "flag::DefineResult");
        self.local_define_layout.insert(dest, layout);
        Some(dest)
    }

    pub(crate) fn lower_result_no_payload(
        &mut self,
        disc: i64,
        ty: Ty,
        span: Span,
    ) -> Option<Local> {
        let i64_ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
        let disc_local = self.fresh(i64_ty);
        self.emit_assign(
            Place::local(disc_local),
            Rvalue::Use(Operand::Const(ConstValue::Int(i128::from(disc)))),
            span,
        );
        let zero_local = self.fresh(i64_ty);
        self.emit_assign(
            Place::local(zero_local),
            Rvalue::Use(Operand::Const(ConstValue::Int(0))),
            span,
        );
        // Pin the dest to the i128 Result/Option representation even
        // when inference left `ty` an unresolved `Var` (else the
        // i128 truncates through a `ptr` slot) - mirrors
        // `lower_result_ctor`.
        let ty = self.result_repr_ty(ty);
        let dest = self.fresh(ty);
        self.emit_assign(
            Place::local(dest),
            Rvalue::CallIntrinsic {
                name: "gos_rt_result_new",
                args: vec![
                    Operand::Copy(Place::local(disc_local)),
                    Operand::Copy(Place::local(zero_local)),
                ],
            },
            span,
        );
        Some(dest)
    }

    /// True when an enum-variant payload of type `ty` is a multi-slot
    /// by-value aggregate (struct / tuple / fixed array > 1 word) that must
    /// be heap-boxed to fit the one-word payload slot. Sentinel ADTs
    /// (`Option` / `Result`, `u32::MAX` / `- 1`), opaque handles, and
    /// inline-able enums are by-value or single-pointer values handled
    /// elsewhere and are never boxed here.
    /// Shapes a payload argument for the variant field it fills. A callable
    /// field holds the env-shaped callable every callable slot holds, so a
    /// bare fn item or capture-free closure is wrapped. A fixed-array
    /// argument becomes a heap GosVec when the field is `Vec<T>` / `[T]`: an
    /// unannotated array-literal local (`let inner = [1, 2, 3]`) infers as
    /// `[T; N]`, and its inline bytes are not a GosVec header. A direct
    /// array-literal argument already lowers as a GosVec because its type is
    /// inferred in the field's `Vec`/`Slice` context.
    pub(crate) fn coerce_enum_payload(
        &mut self,
        payload: Local,
        expected: Option<Ty>,
        span: Span,
    ) -> Local {
        use gossamer_types::TyKind;
        let Some(expected) = expected else {
            return payload;
        };
        let payload = self.coerce_to_fn_trait_if_needed(payload, expected, span);
        let peel = |b: &Self, t: Ty| match b.tcx.kind_of(t) {
            TyKind::Ref { inner, .. } => *inner,
            _ => t,
        };
        if !matches!(
            self.tcx.kind_of(peel(self, expected)),
            TyKind::Vec(_) | TyKind::Slice(_)
        ) {
            return payload;
        }
        let payload_inner = peel(self, self.locals[payload.0 as usize].ty);
        if let TyKind::Array { elem, len } = self.tcx.kind_of(payload_inner).clone() {
            return self.coerce_array_to_vec(payload, elem, len, span);
        }
        payload
    }

    /// How a spawned callable's return type crosses the spawn boundary:
    /// how many registers it occupies, and - when it is a `Result` -
    /// what its `Err` payload is, so a cohort can name a failed child's
    /// error. `Option` reports two words and no error kind: its `None`
    /// shares `Err`'s discriminant but is not a failure.
    fn spawn_return_shape(&mut self, elem: Ty) -> (i64, i64) {
        use gossamer_types::TyKind;
        const ERR_KIND_NONE: i64 = 0;
        const ERR_KIND_ERROR: i64 = 1;
        const ERR_KIND_STRING: i64 = 2;
        const ERR_KIND_OTHER: i64 = 3;
        // A float answer comes back in a floating-point register, so the
        // runtime has to call the callable through a float-returning signature
        // and keep the bits; reading the integer register hands the joiner
        // whatever happened to be in it.
        const RET_F64: i64 = 3;
        const RET_WIDE: i64 = 4;
        // A `bool` result sets only the low byte of its register.
        const RET_BOOL: i64 = 5;
        if matches!(self.tcx.kind_of(elem), TyKind::Float(_)) {
            return (RET_F64, ERR_KIND_NONE);
        }
        if matches!(self.tcx.kind_of(elem), TyKind::Bool) {
            return (RET_BOOL, ERR_KIND_NONE);
        }
        // A 128-bit integer comes back in two registers.
        if self.tcx.is_wide_int(elem) {
            return (RET_WIDE, ERR_KIND_NONE);
        }
        let TyKind::Adt { def, substs } = self.tcx.kind_of(elem).clone() else {
            return (1, ERR_KIND_NONE);
        };
        // Option is the sentinel one below Result; both are two-word.
        if def.local == u32::MAX - 1 {
            return (2, ERR_KIND_NONE);
        }
        if def.local != u32::MAX {
            return (1, ERR_KIND_NONE);
        }
        let err_kind = match substs.types().get(1).map(|ty| self.tcx.kind_of(*ty)) {
            Some(TyKind::DynError) => ERR_KIND_ERROR,
            Some(TyKind::String) => ERR_KIND_STRING,
            _ => ERR_KIND_OTHER,
        };
        (2, err_kind)
    }

    pub(crate) fn is_boxable_aggregate_payload(&self, ty: Ty) -> bool {
        // A single-slot aggregate fits the payload word and is stored in it,
        // unless that word is a counted handle: the node owns a share of what
        // it holds, and the box is what carries the child meta saying so.
        self.is_aggregate_payload(ty)
            && (self.type_slot_bytes(ty) > 8 || !self.aggr_child_entries(ty).is_empty())
    }

    /// Whether an enum payload of type `ty` is a struct, tuple, or array,
    /// whether boxed or stored in the payload word.
    pub(crate) fn is_aggregate_payload(&self, ty: Ty) -> bool {
        use gossamer_types::TyKind;
        match self.tcx.kind_of(ty) {
            TyKind::Adt { def, .. } => def.local < u32::MAX - 16 && !self.tcx.is_inline_enum_ty(ty),
            TyKind::Tuple(_) | TyKind::Array { .. } => true,
            _ => false,
        }
    }

    /// Boxes the multi-slot aggregate in `payload_local` into an RC cell and
    /// returns a fresh local holding the box pointer. The box carries the
    /// aggregate's `RC_KIND_STRUCT` child-word meta (so its release reclaims
    /// `String` / nested-node children) and retains those children at copy
    /// time (so they outlive the source aggregate's scope-end teardown).
    pub(crate) fn box_aggregate_payload(
        &mut self,
        payload_local: Local,
        agg_ty: Ty,
        span: Span,
    ) -> Local {
        self.tcx.register_boxed_enum_payload(agg_ty);
        let i64_ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
        let size_bytes = i128::from(self.type_slot_bytes(agg_ty));
        let meta_sym = self.ensure_aggr_struct_meta(agg_ty).unwrap_or_default();
        let size_local = self.fresh(i64_ty);
        self.emit_assign(
            Place::local(size_local),
            Rvalue::Use(Operand::Const(ConstValue::Int(size_bytes))),
            span,
        );
        let boxed = self.fresh(i64_ty);
        self.emit_assign(
            Place::local(boxed),
            Rvalue::CallIntrinsic {
                name: "gos_rt_enum_box_aggr",
                args: vec![
                    Operand::Copy(Place::local(size_local)),
                    Operand::Const(ConstValue::Str(meta_sym)),
                    Operand::Copy(Place::local(payload_local)),
                ],
            },
            span,
        );
        boxed
    }

    pub(crate) fn lower_user_enum_ctor(
        &mut self,
        enum_name: &str,
        variant_idx: u32,
        args: &[HirExpr],
        ty: Ty,
        span: Span,
    ) -> Option<Local> {
        let mut payload = Vec::with_capacity(args.len());
        for arg in args {
            payload.push(self.lower_expr(arg)?);
        }
        self.lower_user_enum_ctor_from_locals(enum_name, variant_idx, &payload, ty, span)
    }

    /// Builds one variant of a user enum from payload values already lowered
    /// into locals. The expression form above is this with its arguments
    /// lowered first; a caller that computes a payload at run time - a Rust
    /// binding's declared arm set, decoded into the enum it names - reaches
    /// the same construction here.
    pub(crate) fn lower_user_enum_ctor_from_locals(
        &mut self,
        enum_name: &str,
        variant_idx: u32,
        payload: &[Local],
        ty: Ty,
        span: Span,
    ) -> Option<Local> {
        // A variant built where the checker left its type open (a field of a
        // literal the program fills from another package's enum) is still a
        // value of the enum it names.
        let ty = match self.tcx.kind_of(ty) {
            gossamer_types::TyKind::Var(_) | gossamer_types::TyKind::Error => {
                self.tcx.enum_ty_by_name(enum_name).unwrap_or(ty)
            }
            _ => ty,
        };
        let i64_ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
        let n_args = payload.len();

        // Declared field types of this variant (tuple and struct payloads
        // both record theirs), used to materialize a fixed-array argument
        // into a heap GosVec when the field is `Vec<T>` / `[T]`, and to place
        // each field within the node's slot slab.
        let field_tys: Vec<Ty> = self
            .enums
            .by_enum
            .get(enum_name)
            .and_then(|vs| vs.get(variant_idx as usize))
            .and_then(|vname| self.enums.field_tys_of(enum_name, vname))
            .unwrap_or_default();
        // A value a type parameter stands for is placed by the type it has here.
        let field_tys: Vec<Ty> = field_tys
            .iter()
            .enumerate()
            .map(|(i, &declared)| match payload.get(i) {
                Some(value) => self.placed_payload_ty(declared, self.locals[value.0 as usize].ty),
                None => declared,
            })
            .collect();
        let payload_offsets = self.variant_payload_offsets(&field_tys, n_args);
        // Payload bytes only: the discriminant lives in the RC header byte.
        let bytes = i128::from(self.variant_payload_bytes(&field_tys, n_args));

        // Inline-able enums (every variant <=1 field that fits in 8 bytes) use
        // the 2-word by-value `i128` [disc, payload] representation - pack the
        // discriminant and the single field inline, no heap node. Mirrors the
        // Result/Option lowering and eliminates the per-node allocation storm
        // for JSON-DOM-shaped enums.
        if self.tcx.is_inline_enum_ty(ty) {
            let disc_local = self.fresh(i64_ty);
            self.emit_assign(
                Place::local(disc_local),
                Rvalue::Use(Operand::Const(ConstValue::Int(i128::from(variant_idx)))),
                span,
            );
            let (payload_local, is_f64) = if let Some(first) = payload.first().copied() {
                let p = self.coerce_enum_payload(first, field_tys.first().copied(), span);
                let pty = self.locals[p.0 as usize].ty;
                let is_f64 = matches!(self.tcx.kind_of(pty), gossamer_types::TyKind::Float(_));
                (p, is_f64)
            } else {
                let p = self.fresh(i64_ty);
                self.emit_assign(
                    Place::local(p),
                    Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                    span,
                );
                (p, false)
            };
            let ctor = if is_f64 {
                "gos_rt_result_new_f64"
            } else {
                "gos_rt_result_new"
            };
            let dest = self.fresh(ty);
            self.emit_assign(
                Place::local(dest),
                Rvalue::CallIntrinsic {
                    name: ctor,
                    args: vec![
                        Operand::Copy(Place::local(disc_local)),
                        Operand::Copy(Place::local(payload_local)),
                    ],
                },
                span,
            );
            return Some(dest);
        }

        if self.tcx.is_flat_enum_ty(ty) {
            return self.lower_flat_enum_ctor(variant_idx, payload, &field_tys, ty, span);
        }

        // Every heap-allocated user enum is reference counted. Record
        // this construction's type so the drop pass recognises locals of
        // it as RC-managed (the enum's HIR `self_ty` is a placeholder, so
        // this is the only reliable source of the real `Adt` handle).
        self.tcx.register_rc_managed_ty(ty);

        // Payload-less variants (e.g. `Tree::Leaf`) carry only a discriminant
        // and are never mutated, so every construction shares one pinned
        // per-tag singleton instead of allocating a fresh 8-byte node - a
        // large RAM win for recursive enums (a full binary tree is ~half
        // leaves). The runtime returns a borrow; the enclosing aggregate's
        // store retains it and teardown releases it (balanced).
        if n_args == 0 {
            // Tagged repr: a unit variant needs no object at all - the
            // value is a TAGGED NULL (`disc << 1`, base pointer zero),
            // the niche encoding Rust uses for `Option<Box<T>>`. No
            // allocation, no singleton cache, and every accounting
            // entry sees a null base and no-ops. Payload loads are
            // null-guarded in `gos_enum_load`, and unit variants have
            // no fields to load anyway.
            if self.enum_repr_tagged(enum_name) {
                let dest = self.fresh(ty);
                self.emit_assign(
                    Place::local(dest),
                    Rvalue::Use(Operand::Const(ConstValue::Int(
                        i128::from(variant_idx) << 1,
                    ))),
                    span,
                );
                return Some(dest);
            }
            let tag_local = self.fresh(i64_ty);
            self.emit_assign(
                Place::local(tag_local),
                Rvalue::Use(Operand::Const(ConstValue::Int(i128::from(variant_idx)))),
                span,
            );
            let dest = self.fresh(ty);
            let next = self.new_block(span);
            self.terminate(Terminator::Call {
                callee: Operand::Const(ConstValue::Str("gos_rt_enum_unit".to_string())),
                args: vec![Operand::Copy(Place::local(tag_local))],
                destination: Place::local(dest),
                target: Some(next),
            });
            self.set_current(next);
            return Some(dest);
        }

        // Lower the payload args first so we know each field's type, and
        // record which payload words hold RC-managed child pointers
        // (heap-allocated user enums). Word 0 is the discriminant; field
        // `i` lands at word `i + 1`. A field is an RC child when it is the
        // same enum (direct recursion) or an already-registered RC enum
        // (mutual recursion / forward reference).
        let mut payload_locals = Vec::with_capacity(n_args);
        let mut counted_payloads: Vec<Option<&'static str>> = vec![None; n_args];
        let mut inline_payloads = vec![false; n_args];
        let mut blob_carrier_payloads = vec![false; n_args];
        let mut child_offsets: Vec<i64> = Vec::new();
        for (i, value) in payload.iter().copied().enumerate() {
            let payload_local = self.coerce_enum_payload(value, field_tys.get(i).copied(), span);
            // The variant's child layout is registered once and shared by
            // every construction of it, so it follows the declared field type
            // rather than one argument's: a bare `None` argument carries an
            // `Option` whose payload type was never settled. A generic enum's
            // declared fields name its parameters, which only the argument
            // resolves.
            let payload_ty = match field_tys.get(i) {
                Some(&declared) if !self.adt_has_type_args(ty) => declared,
                _ => self.locals[payload_local.0 as usize].ty,
            };
            // A set, deque, or heap reaches its storage through a handle word
            // its binding still names, so the node takes a table of its own;
            // a clone of a temporary nothing reads again becomes a move.
            let payload_local = match self.map_or_set_clone_symbol(payload_ty) {
                Some(symbol)
                    if matches!(
                        self.tcx.kind_of(self.locals[payload_local.0 as usize].ty),
                        gossamer_types::TyKind::Int(_)
                    ) =>
                {
                    let copy = self.fresh(self.locals[payload_local.0 as usize].ty);
                    if let Some(kind) = self.local_runtime_kind.get(&payload_local).copied() {
                        self.local_runtime_kind.insert(copy, kind);
                    }
                    let next = self.new_block(span);
                    self.terminate(Terminator::Call {
                        callee: Operand::Const(ConstValue::Str(symbol.to_string())),
                        args: vec![Operand::Copy(Place::local(payload_local))],
                        destination: Place::local(copy),
                        target: Some(next),
                    });
                    self.set_current(next);
                    copy
                }
                _ => payload_local,
            };
            // A child entry names the field's WORD within the slot slab, so
            // it follows the field's placement rather than its position.
            let child_word = payload_offsets.get(i).copied().unwrap_or((i * 8) as i64) / 8;
            // A multi-slot aggregate payload (struct / tuple / array > 1 word)
            // does not fit the one-word payload slot. Heap-box it into an RC
            // cell and store the POINTER; the box owns its RC children (a
            // `String` / nested node field) and is reclaimed when the enum's
            // child release frees it. Sentinel ADTs (Option / Result) are
            // by-value 2-word values that occupy both of their words in
            // place, the way a struct field of the same type does.
            // A struct, tuple, or array payload is stored in the node itself:
            // its words follow the fields before it, and the node's child
            // entries name the strings, vectors, and nodes inside it.
            if self.declared_inline_payload(&field_tys, i) {
                // Both back ends read this type as an aggregate payload.
                self.tcx.register_boxed_enum_payload(payload_ty);
                child_offsets.extend(self.inline_payload_child_entries(payload_ty, child_word));
                inline_payloads[i] = true;
                payload_locals.push(payload_local);
            } else if self.is_boxable_aggregate_payload(payload_ty) {
                // A type parameter's payload takes one word, so a struct
                // passed for it is boxed.
                let boxed = self.box_aggregate_payload(payload_local, payload_ty, span);
                child_offsets.push(child_word);
                payload_locals.push(boxed);
            } else {
                if self.tcx.is_weak_ty(payload_ty) {
                    // The node holds the payload's weak share, which its death
                    // gives back without touching the target's strong count.
                    use gossamer_abi::rc::{RC_CHILD_KIND_SHIFT, RC_CHILD_WEAK};
                    child_offsets.push(child_word | (RC_CHILD_WEAK << RC_CHILD_KIND_SHIFT));
                } else if payload_ty == ty || self.tcx.is_rc_managed(payload_ty) {
                    child_offsets.push(child_word);
                } else if matches!(
                    self.tcx.kind_of(payload_ty),
                    gossamer_types::TyKind::Vec(_) | gossamer_types::TyKind::Slice(_)
                ) {
                    // A Vec/[T] payload is a refcounted container the node
                    // must own: the store below retains the node's share
                    // and the kind-tagged meta entry has release free it,
                    // so the vec survives the constructing frame however
                    // the node escapes (return, call argument, container).
                    use gossamer_abi::rc::{RC_CHILD_KIND_SHIFT, RC_CHILD_VEC};
                    child_offsets.push(child_word | (RC_CHILD_VEC << RC_CHILD_KIND_SHIFT));
                    counted_payloads[i] = Some("gos_rt_vec_retain");
                } else if matches!(
                    self.tcx.kind_of(payload_ty),
                    gossamer_types::TyKind::JsonValue
                ) {
                    // The node frees the handle it stores, so it stores a new one.
                    use gossamer_abi::rc::{RC_CHILD_JSON, RC_CHILD_KIND_SHIFT};
                    child_offsets.push(child_word | (RC_CHILD_JSON << RC_CHILD_KIND_SHIFT));
                    payload_locals.push(self.own_json_handle(payload_local, span));
                    continue;
                } else if let Some((kind, retain)) = self.shared_handle_capture(payload_ty) {
                    // A map, set, deque, or heap is owned by the node the same
                    // way, through the count its handle keeps.
                    use gossamer_abi::rc::RC_CHILD_KIND_SHIFT;
                    child_offsets.push(child_word | (kind << RC_CHILD_KIND_SHIFT));
                    counted_payloads[i] = Some(retain);
                } else if let Some(gate) = self.carrier_blob_gate(payload_ty) {
                    // An `Option` / `Result` holding an aggregate: the payload
                    // word names a counted blob on the gated arm, and the node
                    // takes a share of its own beside the carrier's. A heap
                    // value on the other arm is named as well.
                    use gossamer_abi::rc::{RC_CHILD_KIND_SHIFT, rc_child_blob_kind};
                    child_offsets
                        .push((rc_child_blob_kind(gate) << RC_CHILD_KIND_SHIFT) | (child_word + 1));
                    child_offsets.extend(crate::lower::helpers::carrier_heap_child_entries(
                        self.tcx, payload_ty, child_word,
                    ));
                    blob_carrier_payloads[i] = true;
                } else {
                    if self.carries_json(payload_ty) {
                        payload_locals.push(self.own_json_handle(payload_local, span));
                        child_offsets.extend(crate::lower::helpers::carrier_heap_child_entries(
                            self.tcx, payload_ty, child_word,
                        ));
                        continue;
                    }
                    // An `Option` / `Result` holding a heap value hands the
                    // carrier's share to the node, whose release gives it back.
                    child_offsets.extend(crate::lower::helpers::carrier_heap_child_entries(
                        self.tcx, payload_ty, child_word,
                    ));
                }
                payload_locals.push(payload_local);
            }
        }

        // Register this variant's child-layout meta and obtain the
        // codegen symbol to reference. A variant with no RC-pointer
        // children needs no descriptor - the empty symbol lowers to a
        // null meta pointer, which the runtime treats as a leaf.
        let meta_symbol = if child_offsets.is_empty() {
            String::new()
        } else {
            let acyclic = !self.tcx.can_join_cycle(ty);
            self.register_rc_variant_meta(enum_name, variant_idx, &child_offsets, acyclic)
        };

        let size_local = self.fresh(i64_ty);
        self.emit_assign(
            Place::local(size_local),
            Rvalue::Use(Operand::Const(ConstValue::Int(bytes))),
            span,
        );
        let dest = self.fresh(ty);
        let tagged = self.enum_repr_tagged(enum_name);
        self.emit_assign(
            Place::local(dest),
            Rvalue::CallIntrinsic {
                name: if tagged {
                    "gos_rc_alloc_tagged"
                } else {
                    "gos_rc_alloc"
                },
                args: vec![
                    Operand::Copy(Place::local(size_local)),
                    Operand::Const(ConstValue::Str(meta_symbol)),
                ],
            },
            span,
        );
        let unit_ty = self.tcx.unit();
        let disc_local = self.fresh(i64_ty);
        self.emit_assign(
            Place::local(disc_local),
            Rvalue::Use(Operand::Const(ConstValue::Int(i128::from(variant_idx)))),
            span,
        );
        if !tagged {
            // Header representation: write the discriminant byte.
            let store_dest = self.fresh(unit_ty);
            self.emit_assign(
                Place::local(store_dest),
                Rvalue::CallIntrinsic {
                    name: "gos_enum_set_disc",
                    args: vec![
                        Operand::Copy(Place::local(dest)),
                        Operand::Copy(Place::local(disc_local)),
                    ],
                },
                span,
            );
        }
        // Write each payload at offset i*8 (already lowered above).
        for (i, payload_local) in payload_locals.into_iter().enumerate() {
            // The node's share of a sequence or table payload (see the
            // kind-tagged meta entry above); the constructing frame keeps its
            // own release, so the count stays balanced whether or not the node
            // escapes.
            if let Some(retain) = counted_payloads[i] {
                let retain_dest = self.fresh(unit_ty);
                self.emit_assign(
                    Place::local(retain_dest),
                    Rvalue::CallIntrinsic {
                        name: retain,
                        args: vec![Operand::Copy(Place::local(payload_local))],
                    },
                    span,
                );
            }
            // The node's share of a carrier's blob payload, which the blob
            // child entry above has the node's release give back.
            if blob_carrier_payloads[i] {
                let retain_dest = self.fresh(unit_ty);
                self.emit_assign(
                    Place::local(retain_dest),
                    Rvalue::CallIntrinsic {
                        name: "gos_rt_option_slot_retain",
                        args: vec![Operand::Copy(Place::local(payload_local))],
                    },
                    span,
                );
            }
            let off_local = self.fresh(i64_ty);
            self.emit_assign(
                Place::local(off_local),
                Rvalue::Use(Operand::Const(ConstValue::Int(i128::from(
                    payload_offsets.get(i).copied().unwrap_or((i * 8) as i64),
                )))),
                span,
            );
            if inline_payloads[i] {
                // The payload's words are written where they sit in the node.
                let unit_ty = self.tcx.unit();
                let sink = self.fresh(unit_ty);
                self.emit_assign(
                    Place::local(sink),
                    Rvalue::CallIntrinsic {
                        name: "gos_enum_init_aggr",
                        args: vec![
                            Operand::Copy(Place::local(dest)),
                            Operand::Copy(Place::local(off_local)),
                            Operand::Copy(Place::local(payload_local)),
                        ],
                    },
                    span,
                );
                continue;
            }
            // A two-word carrier field, or a 128-bit integer, owns both of
            // its words in the node, so its write takes the store sized for it.
            let payload_ty = self.locals[payload_local.0 as usize].ty;
            let wide = crate::lower::carrier_ref::is_two_word_carrier(self.tcx, payload_ty)
                || self.tcx.is_wide_int(payload_ty);
            let payload_dest = self.fresh(unit_ty);
            self.emit_assign(
                Place::local(payload_dest),
                Rvalue::CallIntrinsic {
                    name: if wide { "gos_store_i128" } else { "gos_store" },
                    args: vec![
                        Operand::Copy(Place::local(dest)),
                        Operand::Copy(Place::local(off_local)),
                        Operand::Copy(Place::local(payload_local)),
                    ],
                },
                span,
            );
        }
        if tagged {
            // Fold the discriminant into pointer bits 1-2; the tagged
            // pointer is the value every consumer sees.
            let tagged_dest = self.fresh(ty);
            self.emit_assign(
                Place::local(tagged_dest),
                Rvalue::CallIntrinsic {
                    name: "gos_enum_tag",
                    args: vec![
                        Operand::Copy(Place::local(dest)),
                        Operand::Copy(Place::local(disc_local)),
                    ],
                },
                span,
            );
            return Some(tagged_dest);
        }
        Some(dest)
    }

    /// Builds the single-record RC type-meta blob for one enum variant
    /// and registers it on the `TyCtxt` under a stable codegen symbol,
    /// returning that symbol. Because each allocation stores its own
    /// meta pointer, the descriptor only needs to describe *this*
    /// variant's children - so it uses the struct-kind shape (one
    /// record, discriminant ignored at release time). See the blob
    /// format in `gossamer-runtime` `c_abi::rc`.
    /// True when `enum_name`'s heap representation carries the
    /// discriminant in pointer bits 1-2 instead of a header byte:
    /// at most 4 variants. Bit 0 stays 0 - odd pointers are string
    /// bodies - and 8-byte alignment frees exactly bits 0-2. Larger
    /// enums keep the header-disc representation. Every construction
    /// and match site for a type must agree, so both consult this.
    /// Whether `ty` is an instantiation of a generic type.
    fn adt_has_type_args(&self, ty: Ty) -> bool {
        matches!(self.tcx.kind_of(ty), gossamer_types::TyKind::Adt { substs, .. } if !substs.is_empty())
    }

    pub(crate) fn enum_repr_tagged(&self, enum_name: &str) -> bool {
        self.enums
            .by_enum
            .get(enum_name)
            .is_some_and(|v| !v.is_empty() && v.len() <= 4)
    }

    fn register_rc_variant_meta(
        &mut self,
        enum_name: &str,
        variant_idx: u32,
        child_offsets: &[i64],
        acyclic: bool,
    ) -> String {
        use gossamer_abi::rc::{RC_KIND_ACYCLIC, RC_KIND_STRUCT};
        let sanitised: String = enum_name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        // Two instances of a generic enum may hold different counted words, so
        // the layout is part of the name.
        let layout = Self::layout_suffix(child_offsets);
        let cyclic = if acyclic { "" } else { "_c" };
        let symbol = format!("gos_rc_meta_{sanitised}_v{variant_idx}{cyclic}{layout}");
        let kind = if acyclic {
            RC_KIND_STRUCT | RC_KIND_ACYCLIC
        } else {
            RC_KIND_STRUCT
        };
        let mut blob = vec![kind, 1, i64::from(variant_idx), child_offsets.len() as i64];
        blob.extend_from_slice(child_offsets);
        self.tcx.register_rc_meta(symbol.clone(), blob);
        symbol
    }

    pub(crate) fn lower_result_ctor(
        &mut self,
        disc: i64,
        payload_expr: &HirExpr,
        ty: Ty,
        span: Span,
    ) -> Option<Local> {
        if std::env::var("GOS_MIR_TRACE").is_ok() {
            eprintln!("[lower_result_ctor] disc={disc}");
        }
        let i64_ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
        let disc_local = self.fresh(i64_ty);
        self.emit_assign(
            Place::local(disc_local),
            Rvalue::Use(Operand::Const(ConstValue::Int(i128::from(disc)))),
            span,
        );
        let payload_local = self.lower_expr(payload_expr)?;
        let ty = self.carrier_with_env_callable_arms(ty);
        // A callable payload slot holds the env-shaped callable every callable
        // slot holds, so a bare fn item is wrapped for the arm it fills.
        let payload_local = match self.carrier_arm_payload_ty(ty, disc) {
            Some(expected) => self.coerce_to_fn_trait_if_needed(payload_local, expected, span),
            None => payload_local,
        };
        Some(self.lower_result_ctor_local(disc_local, payload_local, ty, span))
    }

    /// Carrier type `ty` with each `fn(..)` arm typed `Fn(..)`.
    ///
    /// A callable a carrier holds is always the counted environment every
    /// callable slot holds (a closure literal is one, and a function item is
    /// wrapped into one as it is stored), while the checker types a closure
    /// literal `fn(..)`, the raw code-pointer shape that owns nothing. The
    /// environment type is what makes the carrier give its payload back.
    pub(crate) fn carrier_with_env_callable_arms(&mut self, ty: Ty) -> Ty {
        use gossamer_types::TyKind;
        let TyKind::Adt { def, substs } = self.tcx.kind_of(ty).clone() else {
            return ty;
        };
        if def.local != u32::MAX && def.local != u32::MAX - 1 {
            return ty;
        }
        let arms = substs.types();
        if !arms
            .iter()
            .any(|arm| matches!(self.tcx.kind_of(*arm), TyKind::FnPtr(_)))
        {
            return ty;
        }
        let arms: Vec<Ty> = arms
            .iter()
            .map(|arm| match self.tcx.kind_of(*arm).clone() {
                TyKind::FnPtr(sig) => self.tcx.intern(TyKind::FnTrait(sig)),
                _ => *arm,
            })
            .collect();
        self.tcx.intern(TyKind::Adt {
            def,
            substs: gossamer_types::Substs::from_types(arms),
        })
    }

    /// The payload type of the `Ok` / `Some` (`disc` 0) or `Err` (`disc` 1)
    /// arm of carrier type `ty`.
    fn carrier_arm_payload_ty(&self, ty: Ty, disc: i64) -> Option<Ty> {
        let gossamer_types::TyKind::Adt { def, substs } = self.tcx.kind_of(ty) else {
            return None;
        };
        if def.local != u32::MAX && def.local != u32::MAX - 1 {
            return None;
        }
        substs.types().get(usize::try_from(disc).ok()?).copied()
    }

    /// Wraps the already-lowered `payload_local` in the `Result`/`Option`
    /// carrier `ty` with discriminant `disc_local`.
    pub(crate) fn lower_result_ctor_local(
        &mut self,
        disc_local: Local,
        payload_local: Local,
        ty: Ty,
        span: Span,
    ) -> Local {
        let rty = self.result_repr_ty(ty);
        let dest = self.fresh(rty);
        self.lower_result_ctor_into(dest, disc_local, payload_local, span);
        dest
    }

    /// Builds the `Result`/`Option` carrier `dest` from `disc_local` and the
    /// already-lowered `payload_local`, writing it into `dest` itself.
    pub(crate) fn lower_result_ctor_into(
        &mut self,
        dest: Local,
        disc_local: Local,
        payload_local: Local,
        span: Span,
    ) {
        // Route f64 payloads through `gos_rt_result_new_f64` so the
        // bit pattern is preserved via `to_bits` (matching the
        // symmetric `gos_rt_result_payload_f64` extractor). Without
        // this, the LLVM tier coerces f64 → i64 via `fptosi`,
        // truncating values like `3.5` to `3`.
        let payload_ty = self.locals[payload_local.0 as usize].ty;
        // A multi-slot aggregate payload is heap-copied by the backend;
        // registering its guarded meta here turns that copy into a
        // reference-counted blob the drop pass can reclaim.
        let aggregate_payload = matches!(
            self.tcx.kind_of(payload_ty),
            gossamer_types::TyKind::Adt { .. }
                | gossamer_types::TyKind::Tuple(_)
                | gossamer_types::TyKind::Array { .. }
        );
        // A one-slot struct is boxed like any other aggregate, so its box owns
        // its heap field the same way, and the carrier owns the box: the copy
        // meta is what makes the drop pass give the box back.
        if aggregate_payload
            && self.type_slot_bytes(payload_ty) == 8
            && !self.is_result_or_option_adt(payload_ty)
            && !self.tcx.is_inline_enum_ty(payload_ty)
        {
            let _ = self.ensure_aggr_copy_meta(payload_ty);
            let _ = self.ensure_aggr_struct_meta(payload_ty);
        }
        // A 128-bit payload is boxed the same way, into a copy with no
        // children.
        if self.tcx.is_wide_int(payload_ty) {
            let _ = self.ensure_aggr_copy_meta(payload_ty);
        }
        if self.type_slot_bytes(payload_ty) > 8 && aggregate_payload {
            let _ = self.ensure_aggr_copy_meta(payload_ty);
            // The box owns every heap child of its payload through the
            // structural meta, the layout a map-boxed value uses too: a carrier
            // dropped unread gives them back with the box, and each extraction
            // takes shares of its own.
            let _ = self.ensure_aggr_struct_meta(payload_ty);
            if self.is_result_or_option_adt(payload_ty) {
                let _ = self.ensure_carrier_box_meta(payload_ty);
            }
        }
        let payload_is_f64 = matches!(
            self.tcx.kind_of(payload_ty),
            gossamer_types::TyKind::Float(_)
        );
        let intrinsic_name = if payload_is_f64 {
            "gos_rt_result_new_f64"
        } else {
            "gos_rt_result_new"
        };
        self.emit_assign(
            Place::local(dest),
            Rvalue::CallIntrinsic {
                name: intrinsic_name,
                args: vec![
                    Operand::Copy(Place::local(disc_local)),
                    Operand::Copy(Place::local(payload_local)),
                ],
            },
            span,
        );
    }
}
