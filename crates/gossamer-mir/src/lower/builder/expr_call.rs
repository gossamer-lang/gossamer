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
use gossamer_types::{Ty, TyCtxt, TyKind};

use crate::ir::{
    BasicBlock, BinOp, BlockId, Body, ConstValue, Local, LocalDecl, Operand, Place, Rvalue,
    Statement, StatementKind, Terminator, UnOp,
};

use super::*;

use super::Builder;

impl Builder<'_> {
    /// A struct or enum rendered through the method its channel names, so a
    /// value the concat planner cannot route reaches it as the String it
    /// renders as. Any other local passes through unchanged.
    ///
    /// `method` is `to_string` for `Display` (`{}`) and `fmt` for `Debug`
    /// (`{:?}`); a struct with no `impl Display` still carries the
    /// synthesized structural `fmt`, so the two channels stay distinct.
    pub(crate) fn adt_fmt_rendered(&mut self, local: Local, method: &str, span: Span) -> Local {
        let arg_ty = self.locals[local.0 as usize].ty;
        let Some(sname) = self
            .adt_dispatch_name(arg_ty)
            .or_else(|| self.local_struct.get(&local).cloned())
            .or_else(|| self.runtime_kind_dispatch_name(local))
        else {
            return local;
        };
        if !self
            .impl_methods
            .contains_key(&format!("{sname}::{method}"))
        {
            return local;
        }
        let str_ty = self.tcx.string_ty();
        let dest = self.fresh(str_ty);
        let next = self.new_block(span);
        self.terminate(Terminator::Call {
            callee: Operand::Const(ConstValue::Str(format!("{sname}::{method}"))),
            args: vec![Operand::Copy(Place::local(local))],
            destination: Place::local(dest),
            target: Some(next),
        });
        self.set_current(next);
        dest
    }
}

impl<'a> Builder<'a> {
    /// `true` if `ty` mentions a generic `Param` anywhere in its
    /// structure. A generic function's declared return type carries rigid
    /// `Param` slots; grounding a call's result from such a return would
    /// leak the un-instantiated parameter into codegen instead of the
    /// call's already-instantiated concrete type.
    pub(crate) fn ty_mentions_param(&self, ty: Ty) -> bool {
        use gossamer_types::TyKind;
        match self.tcx.kind_of(ty) {
            TyKind::Param { .. } => true,
            TyKind::Ref { inner, .. }
            | TyKind::Slice(inner)
            | TyKind::Vec(inner)
            | TyKind::Sender(inner)
            | TyKind::Receiver(inner)
            | TyKind::JoinHandle(inner) => self.ty_mentions_param(*inner),
            TyKind::Array { elem, .. } => self.ty_mentions_param(*elem),
            TyKind::Tuple(elems) => elems.iter().any(|e| self.ty_mentions_param(*e)),
            TyKind::HashMap { key, value, .. } => {
                self.ty_mentions_param(*key) || self.ty_mentions_param(*value)
            }
            TyKind::Adt { substs, .. } | TyKind::Alias { substs, .. } => {
                substs.types().iter().any(|t| self.ty_mentions_param(*t))
            }
            TyKind::FnPtr(sig) | TyKind::FnTrait(sig) => {
                let sig = sig.clone();
                sig.inputs.iter().any(|t| self.ty_mentions_param(*t))
                    || self.ty_mentions_param(sig.output)
            }
            _ => false,
        }
    }

    /// Substitutes `subst[i]` for each `Param(i)` in `ty`, recursing through
    /// composite types and interning new ones. Used to instantiate a generic
    /// method's `Param` return / field type from the receiver's concrete
    /// generic arguments, so a method call's destination carries the real
    /// type (`Wrapper<i64>::get -> i64`) instead of an opaque `Param` slot.
    pub(crate) fn subst_params_with(&mut self, ty: Ty, subst: &[Ty]) -> Ty {
        use gossamer_types::{GenericArg, Substs, TyKind};
        match self.tcx.kind_of(ty).clone() {
            TyKind::Param { idx, .. } => subst.get(idx.0 as usize).copied().unwrap_or(ty),
            TyKind::Ref { inner, mutability } => {
                let inner = self.subst_params_with(inner, subst);
                self.tcx.intern(TyKind::Ref { inner, mutability })
            }
            TyKind::Vec(elem) => {
                let elem = self.subst_params_with(elem, subst);
                self.tcx.intern(TyKind::Vec(elem))
            }
            TyKind::Slice(elem) => {
                let elem = self.subst_params_with(elem, subst);
                self.tcx.intern(TyKind::Slice(elem))
            }
            TyKind::Array { elem, len } => {
                let elem = self.subst_params_with(elem, subst);
                self.tcx.intern(TyKind::Array { elem, len })
            }
            TyKind::Tuple(elems) => {
                let elems = elems
                    .iter()
                    .map(|&e| self.subst_params_with(e, subst))
                    .collect();
                self.tcx.intern(TyKind::Tuple(elems))
            }
            TyKind::HashMap {
                key,
                value,
                ordered,
            } => {
                let key = self.subst_params_with(key, subst);
                let value = self.subst_params_with(value, subst);
                self.tcx.intern(TyKind::HashMap {
                    key,
                    value,
                    ordered,
                })
            }
            TyKind::Adt { def, substs } => {
                let new_args = substs
                    .as_slice()
                    .iter()
                    .map(|a| match a {
                        GenericArg::Type(t) => GenericArg::Type(self.subst_params_with(*t, subst)),
                        other @ (GenericArg::Const(_) | GenericArg::ConstParam(_)) => other.clone(),
                    })
                    .collect();
                self.tcx.intern(TyKind::Adt {
                    def,
                    substs: Substs::from_args(new_args),
                })
            }
            _ => ty,
        }
    }

    /// The concrete type arguments of an ADT receiver (`Wrapper<i64>` ->
    /// `[i64]`), seeing through a single `&`/`&mut`. Empty for a non-ADT or
    /// non-generic receiver.
    pub(crate) fn adt_substs_vec(&self, mut ty: Ty) -> Vec<Ty> {
        use gossamer_types::TyKind;
        if let TyKind::Ref { inner, .. } = self.tcx.kind_of(ty) {
            ty = *inner;
        }
        match self.tcx.kind_of(ty) {
            TyKind::Adt { substs, .. } => substs.types(),
            _ => Vec::new(),
        }
    }

    /// `runtime::at_exit(hook)` and `runtime::set_panic_hook(hook)`: hands
    /// the runtime the hook as a callable environment taking `inputs`, which
    /// it keeps a share of while it may call it.
    fn lower_runtime_hook(
        &mut self,
        runtime_fn: &str,
        hook: &HirExpr,
        inputs: Vec<Ty>,
        span: Span,
    ) -> Option<Local> {
        let raw = self.lower_expr(hook)?;
        let unit = self.tcx.unit();
        let sig = gossamer_types::FnSig {
            inputs,
            output: unit,
        };
        let fn_ty = self.tcx.intern(TyKind::FnTrait(sig));
        let env = self.coerce_to_fn_trait_if_needed(raw, fn_ty, span);
        let dest = self.fresh(unit);
        let next = self.new_block(span);
        self.terminate(Terminator::Call {
            callee: Operand::Const(ConstValue::Str(runtime_fn.to_string())),
            args: vec![Operand::Copy(Place::local(env))],
            destination: Place::local(dest),
            target: Some(next),
        });
        self.set_current(next);
        Some(self.lower_unit(span))
    }

    /// `__gos_sql_register_dispatch_raw(name, f)`: registers a SQL driver
    /// whose ops run through `f`, handed over as an `Fn(i64, i64) -> i64`
    /// environment the runtime keeps a share of.
    fn lower_sql_register_dispatch(
        &mut self,
        name: &HirExpr,
        dispatch: &HirExpr,
        span: Span,
    ) -> Option<Local> {
        let name = self.lower_expr(name)?;
        let raw = self.lower_expr(dispatch)?;
        let i64_ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
        let sig = gossamer_types::FnSig {
            inputs: vec![i64_ty, i64_ty],
            output: i64_ty,
        };
        let fn_ty = self.tcx.intern(TyKind::FnTrait(sig));
        let env = self.coerce_to_fn_trait_if_needed(raw, fn_ty, span);
        let unit = self.tcx.unit();
        let dest = self.fresh(unit);
        let next = self.new_block(span);
        self.terminate(Terminator::Call {
            callee: Operand::Const(ConstValue::Str("gos_rt_sql_register_dispatch".to_string())),
            args: vec![
                Operand::Copy(Place::local(name)),
                Operand::Copy(Place::local(env)),
            ],
            destination: Place::local(dest),
            target: Some(next),
        });
        self.set_current(next);
        Some(self.lower_unit(span))
    }

    /// `__gos_http_server_on_panic_raw(server, hook)`: the server keeps a
    /// share of the hook's environment.
    fn lower_http_server_on_panic(
        &mut self,
        server: &HirExpr,
        hook: &HirExpr,
        span: Span,
    ) -> Option<Local> {
        let server = self.lower_expr(server)?;
        let raw = self.lower_expr(hook)?;
        let fn_ty = match self.tcx.kind_of(hook.ty).clone() {
            TyKind::FnTrait(sig) | TyKind::FnPtr(sig) => self.tcx.intern(TyKind::FnTrait(sig)),
            _ => hook.ty,
        };
        let env = self.coerce_to_fn_trait_if_needed(raw, fn_ty, span);
        let i64_ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
        let dest = self.fresh(i64_ty);
        let next = self.new_block(span);
        self.terminate(Terminator::Call {
            callee: Operand::Const(ConstValue::Str("gos_rt_http_server_on_panic".to_string())),
            args: vec![
                Operand::Copy(Place::local(server)),
                Operand::Copy(Place::local(env)),
            ],
            destination: Place::local(dest),
            target: Some(next),
        });
        self.set_current(next);
        Some(self.lower_unit(span))
    }

    pub(crate) fn lower_call(
        &mut self,
        call: gossamer_hir::HirId,
        callee: &HirExpr,
        args: &[HirExpr],
        ty: Ty,
        span: Span,
    ) -> Option<Local> {
        // A synthesized `fmt` / `to_string` renders a field typed by one of
        // its own type parameters through `__gos_field_debug` /
        // `__gos_field_display`. This instantiation knows the field's type: a
        // `String` or `char` reads quoted, as a field declared so does, and
        // anything else renders through the channel the placeholder names.
        if let HirExprKind::Path {
            segments,
            def: None,
        } = &callee.kind
            && let [only] = segments.as_slice()
            && matches!(
                only.name.as_str(),
                "__gos_field_debug" | "__gos_field_display"
            )
            && let [value] = args
        {
            let quoted = matches!(
                self.tcx.kind_of(self.peel_ref_ty(value.ty)),
                gossamer_types::TyKind::String | gossamer_types::TyKind::Char
            );
            let target = match (quoted, only.name.as_str()) {
                (true, _) => "__gos_debug_quote",
                (false, "__gos_field_debug") => "__debug",
                (false, _) => "__concat",
            };
            let mut renamed = callee.clone();
            if let HirExprKind::Path { segments, .. } = &mut renamed.kind {
                segments[0] = gossamer_ast::Ident::new(target);
            }
            return self.lower_call(call, &renamed, args, ty, span);
        }
        if let HirExprKind::Path {
            segments,
            def: None,
        } = &callee.kind
            && let [only] = segments.as_slice()
            && only.name == gossamer_hir::FOREIGN_DISPATCHER
        {
            return self.lower_foreign_call(args, ty, span);
        }
        // A whole-vector `Simd` operation is one intrinsic over its operands.
        if let HirExprKind::Path {
            segments,
            def: None,
        } = &callee.kind
            && let [only] = segments.as_slice()
            && let Some(name) = gossamer_hir::whole_vector_intrinsic(&only.name)
        {
            let intrinsic = super::foreign::FfiIntrinsic::Runtime(name);
            return self.lower_ffi_intrinsic(intrinsic, args, ty, span);
        }
        if let HirExprKind::Path {
            segments,
            def: None,
        } = &callee.kind
            && let [only] = segments.as_slice()
            && let Some(intrinsic) = super::foreign::FfiIntrinsic::named(&only.name)
        {
            return self.lower_ffi_intrinsic(intrinsic, args, ty, span);
        }
        // A step of a generated serde walk is one call to the runtime entry of
        // the same name.
        if let HirExprKind::Path {
            segments,
            def: None,
        } = &callee.kind
            && let [only] = segments.as_slice()
            && let Some(symbol) = gossamer_hir::serde_step_symbol(&only.name)
        {
            let mut locals = Vec::with_capacity(args.len());
            for arg in args {
                locals.push(self.lower_expr(arg)?);
            }
            return Some(self.emit_rt_call(&symbol, locals, ty, span));
        }
        // The exclusive-access marks and checks the HIR places around a call
        // that holds `&mut` to an element are calls to the runtime entries
        // of the same names.
        if let HirExprKind::Path {
            segments,
            def: None,
        } = &callee.kind
            && let [only] = segments.as_slice()
            && let Some(tail) = only.name.strip_prefix("__gos_vec_excl_")
        {
            let mut locals = Vec::with_capacity(args.len());
            for arg in args {
                locals.push(self.lower_expr(arg)?);
            }
            return Some(self.emit_rt_call(&format!("gos_rt_vec_excl_{tail}"), locals, ty, span));
        }
        // A callee the resolver bound to a program function is that
        // function, whatever its path spells: a user module may declare
        // `json::render` or `fs::read`, and the standard library's lowering
        // for those names must never capture the call.
        let user_fn = matches!(
            &callee.kind,
            HirExprKind::Path { def: Some(def), .. } if self.fn_inputs.contains_key(def)
        );
        // `http::serve(addr, handler)` shortcut: pass the handler's
        // serve method address as a third argument so the runtime
        // can dispatch back into Gossamer code per request.
        if !user_fn && let HirExprKind::Path { segments, .. } = &callee.kind {
            let joined: String = segments
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>()
                .join("::");
            // `runtime::at_exit(f)` keeps the closure until the program ends,
            // so it crosses as the `Fn()` environment the runtime calls.
            if matches!(
                joined.as_str(),
                "runtime::at_exit" | "std::runtime::at_exit"
            ) && let [hook] = args
            {
                return self.lower_runtime_hook("gos_rt_at_exit", hook, Vec::new(), span);
            }
            // `runtime::set_panic_hook(f)` keeps the closure for every later
            // panic, so it crosses as the `Fn(String)` environment the
            // runtime calls with the rendered message.
            if matches!(
                joined.as_str(),
                "runtime::set_panic_hook" | "std::runtime::set_panic_hook"
            ) && let [hook] = args
            {
                let string = self.tcx.string_ty();
                return self.lower_runtime_hook("gos_rt_set_panic_hook", hook, vec![string], span);
            }
            if joined == "http::serve" && args.len() == 2 {
                if let Some(local) = self.lower_http_serve(&args[0], &args[1], ty, span) {
                    return Some(local);
                }
            }
            // `httptest::record(handler, method, path, body)` - the handler
            // is called with a request built in memory, so it needs the
            // same dispatch address `http::serve` resolves.
            if joined == "httptest::record" && args.len() == 4 {
                if let Some(local) =
                    self.lower_httptest_record(&args[0], &args[1], &args[2], &args[3], span)
                {
                    return Some(local);
                }
            }
            // `http::serve_tls(addr, cert_pem, key_pem, handler)` - the
            // TLS-terminating variant. Same handler-fn-ptr dispatch as
            // `http::serve`, with the cert + key PEM threaded ahead of
            // the handler.
            // `http::serve_tls_config(addr, config, handler)`, which the
            // front end spells with the configuration's registry id.
            if joined == "http::__serve_tls_live" && args.len() == 3 {
                if let Some(local) =
                    self.lower_http_serve_tls_live(&args[0], &args[1], &args[2], span)
                {
                    return Some(local);
                }
            }
            if joined == "http::serve_tls" && args.len() == 4 {
                if let Some(local) =
                    self.lower_http_serve_tls(&args[0], &args[1], &args[2], &args[3], ty, span)
                {
                    return Some(local);
                }
            }
            // `websocket::serve(addr, handler)` - same handler-fn-ptr
            // dispatch as `http::serve`, but resolves the handler's
            // `handle(&self, ws: i64)` method and emits `gos_rt_ws_serve`.
            if matches!(
                joined.as_str(),
                "websocket::serve" | "http::websocket::serve"
            ) && args.len() == 2
            {
                if let Some(local) = self.lower_websocket_serve(&args[0], &args[1], ty, span) {
                    return Some(local);
                }
            }
            // `websocket::upgrade(request, handler)` - the request leads, and
            // the handler's `handle(&self, ws)` method is resolved as for
            // `websocket::serve`.
            if matches!(
                joined.as_str(),
                "websocket::upgrade" | "http::websocket::upgrade"
            ) && let [request, handler] = args
                && let Some(local) = self.lower_websocket_upgrade(request, handler, span)
            {
                return Some(local);
            }
            // The injected `sql::register_native` hands the runtime the
            // closure that runs a driver's ops, so it crosses as the
            // `Fn(i64, i64) -> i64` environment the runtime calls.
            if joined == "__gos_sql_register_dispatch_raw"
                && let [name, dispatch] = args
            {
                return self.lower_sql_register_dispatch(name, dispatch, span);
            }
            // The injected `server.on_panic(f)` hands the runtime the closure
            // it calls with the request, the panic's message and its call
            // stack, as the environment of that `Fn`.
            if joined == "__gos_http_server_on_panic_raw"
                && let [server, hook] = args
            {
                return self.lower_http_server_on_panic(server, hook, span);
            }
            // `http::serve_h2c(addr, handler, config)` - ignore the
            // config argument in compiled mode and use the runtime
            // default; reuses the same handler-fn-ptr dispatch as
            // http::serve. Renamed from the original `http2::*`
            // spelling when HTTP/2 was folded into std::http per
            // the Go model (0.4.0).
            if joined == "http::serve_h2c" && args.len() >= 2 {
                if let Some(local) = self.lower_http2_bind_and_run_h2c(&args[0], &args[1], ty, span)
                {
                    return Some(local);
                }
            }
            // `flag::define(name, [flag::int(...), flag::string(...),
            // flag::bool(...)])` - declarative one-shot construction.
            // Expand to the imperative `flag::Set` builder pattern at
            // MIR level so the compiled tier reuses the now-working
            // cell-load helpers.
            if joined == "flag::define" && args.len() == 2 {
                if let Some(local) = self.lower_flag_define(&args[0], &args[1], ty, span) {
                    return Some(local);
                }
            }
            // `Box::new(x)` / `Arc::new(x)` / `Rc::new(x)` are identity
            // wrappers in a managed language - every value already lives on
            // the managed heap - so the argument itself is the answer, and a
            // generic dispatch on the name would hand back a typed zero in
            // its place. A program that declares one of these names owns its
            // associated functions, so `impl Box { fn new(p: i64) -> Box }`
            // is what `Box::new(5)` reaches; the passthrough answers only for
            // the wrapper nothing in the program declares.
            if matches!(joined.as_str(), "Box::new" | "Arc::new" | "Rc::new")
                && args.len() == 1
                && !self.impl_methods.contains_key(joined.as_str())
            {
                return self.lower_expr(&args[0]);
            }
            // `String::from(s)` is identity for a string argument - gos
            // `String` is already the owned C-string representation and a
            // string literal is already a `String`, mirroring Rust's
            // `String::from(&str)` without a separate conversion.
            if joined == "String::from"
                && args.len() == 1
                && !self.impl_methods.contains_key(joined.as_str())
            {
                return self.lower_expr(&args[0]);
            }
            // There is nothing to join to a single literal.
            if joined == "__concat"
                && let [
                    HirExpr {
                        kind: HirExprKind::Literal(gossamer_hir::HirLiteral::String(_)),
                        ..
                    },
                ] = args
            {
                return self.lower_expr(&args[0]);
            }
            // Fuse the common `format!("prefix{:08}", integer)` shape all
            // the way through concatenation. `__fmt_pad` already avoids an
            // intermediate decimal string; recognizing it as a concat piece
            // also avoids allocating the padded fragment only to copy it
            // immediately into the final string.
            if joined == "__concat"
                && args.len() == 2
                && let HirExprKind::Call {
                    callee: pad_callee,
                    args: pad_args,
                } = &args[1].kind
                && let HirExprKind::Path {
                    segments: pad_segments,
                    ..
                } = &pad_callee.kind
                && pad_segments.len() == 1
                && pad_segments[0].name.as_str() == "__fmt_pad"
                && pad_args.len() == 4
                && let HirExprKind::Call {
                    callee: rendered_callee,
                    args: rendered_args,
                } = &pad_args[0].kind
                && let HirExprKind::Path {
                    segments: rendered_segments,
                    ..
                } = &rendered_callee.kind
                && rendered_segments.len() == 1
                && rendered_segments[0].name.as_str() == "__concat"
                && rendered_args.len() == 1
                // The helper renders an `i64`; a `u64` / `usize` above
                // `i64::MAX` would print negative, so it keeps the general
                // path, which renders it unsigned.
                && matches!(
                    self.tcx.kind_of(rendered_args[0].ty),
                    gossamer_types::TyKind::Int(int)
                        if !matches!(int, gossamer_types::IntTy::U64 | gossamer_types::IntTy::Usize)
                )
            {
                let mut locals = Vec::with_capacity(5);
                locals.push(self.lower_expr(&args[0])?);
                locals.push(self.lower_expr(&rendered_args[0])?);
                for arg in &pad_args[1..] {
                    locals.push(self.lower_expr(arg)?);
                }
                // The helper answers the joined `String`, so the destination
                // carries that type: a backend that reads the MIR type to pick
                // the value's machine shape needs it to say `String`, not the
                // word a string handle happens to fit in.
                let string_ty = self.tcx.string_ty();
                let dest = self.fresh(string_ty);
                let next = self.new_block(span);
                self.terminate(Terminator::Call {
                    callee: Operand::Const(ConstValue::Str("gos_rt_concat_pad_i64".to_string())),
                    args: locals
                        .into_iter()
                        .map(|local| Operand::Copy(Place::local(local)))
                        .collect(),
                    destination: Place::local(dest),
                    target: Some(next),
                });
                self.set_current(next);
                return Some(dest);
            }
            if matches!(
                joined.as_str(),
                "Vec::from" | "collections::Vec::from" | "std::collections::Vec::from"
            ) && args.len() == 1
            {
                if let HirExprKind::Array(gossamer_hir::HirArrayExpr::List(elems)) = &args[0].kind {
                    let dest = self.fresh(ty);
                    if self.lower_let_array_as_vec(dest, elems, span) {
                        return Some(dest);
                    }
                }
                if let HirExprKind::Array(gossamer_hir::HirArrayExpr::Repeat { value, count }) =
                    &args[0].kind
                {
                    let dest = self.fresh(ty);
                    return self.lower_array_repeat_into(value, count, ty, span, Some(dest));
                }
                let source = self.lower_expr(&args[0])?;
                if let TyKind::Array { elem, len } =
                    self.tcx.kind_of(self.locals[source.0 as usize].ty).clone()
                {
                    return Some(self.fixed_array_to_vec(source, elem, len, span));
                }
                return Some(source);
            }
            if args.is_empty()
                && let Some(local) = self.try_lower_slot_container_new(joined.as_str(), ty, span)
            {
                return Some(local);
            }
            if matches!(
                joined.as_str(),
                "Deque::from"
                    | "VecDeque::from"
                    | "collections::Deque::from"
                    | "collections::VecDeque::from"
                    | "std::collections::Deque::from"
                    | "std::collections::VecDeque::from"
                    | "Queue::from"
                    | "VecQueue::from"
                    | "collections::Queue::from"
                    | "collections::VecQueue::from"
                    | "std::collections::Queue::from"
                    | "std::collections::VecQueue::from"
                    | "Stack::from"
                    | "VecStack::from"
                    | "collections::Stack::from"
                    | "collections::VecStack::from"
                    | "std::collections::Stack::from"
                    | "std::collections::VecStack::from"
            ) && args.len() == 1
            {
                let (callee, runtime_kind) = match joined.as_str() {
                    "Queue::from"
                    | "VecQueue::from"
                    | "collections::Queue::from"
                    | "collections::VecQueue::from"
                    | "std::collections::Queue::from"
                    | "std::collections::VecQueue::from" => {
                        ("gos_rt_queue_from_vec_i64", "collections::VecQueue")
                    }
                    "Stack::from"
                    | "VecStack::from"
                    | "collections::Stack::from"
                    | "collections::VecStack::from"
                    | "std::collections::Stack::from"
                    | "std::collections::VecStack::from" => {
                        ("gos_rt_stack_from_vec_i64", "collections::VecStack")
                    }
                    _ => ("gos_rt_deque_from_vec_i64", "collections::VecDeque"),
                };
                let mut source = self.lower_expr(&args[0])?;
                if let TyKind::Array { elem, len } =
                    self.tcx.kind_of(self.locals[source.0 as usize].ty).clone()
                {
                    source = self.coerce_array_to_vec(source, elem, len, span);
                }
                // The container's own type says what its elements are, which a
                // rendering reads.
                let handle_ty = if self.tcx.is_container_handle(ty) {
                    ty
                } else {
                    self.tcx.int_ty(gossamer_types::IntTy::I64)
                };
                let dest = self.fresh(handle_ty);
                let next = self.new_block(span);
                self.terminate(Terminator::Call {
                    callee: Operand::Const(ConstValue::Str(callee.to_string())),
                    args: vec![Operand::Copy(Place::local(source))],
                    destination: Place::local(dest),
                    target: Some(next),
                });
                self.set_current(next);
                self.local_runtime_kind.insert(dest, runtime_kind);
                return Some(dest);
            }
            if matches!(
                joined.as_str(),
                "BinaryHeap::from"
                    | "collections::BinaryHeap::from"
                    | "std::collections::BinaryHeap::from"
                    | "MaxBinaryHeap::from"
                    | "collections::MaxBinaryHeap::from"
                    | "std::collections::MaxBinaryHeap::from"
                    | "MaxHeap::from"
                    | "collections::MaxHeap::from"
                    | "std::collections::MaxHeap::from"
                    | "MinBinaryHeap::from"
                    | "collections::MinBinaryHeap::from"
                    | "std::collections::MinBinaryHeap::from"
                    | "MinHeap::from"
                    | "collections::MinHeap::from"
                    | "std::collections::MinHeap::from"
            ) && args.len() == 1
            {
                let mut source = self.lower_expr(&args[0])?;
                if let TyKind::Array { elem, len } =
                    self.tcx.kind_of(self.locals[source.0 as usize].ty).clone()
                {
                    source = self.coerce_array_to_vec(source, elem, len, span);
                }
                let is_min = matches!(
                    joined.as_str(),
                    "MinBinaryHeap::from"
                        | "collections::MinBinaryHeap::from"
                        | "std::collections::MinBinaryHeap::from"
                        | "MinHeap::from"
                        | "collections::MinHeap::from"
                        | "std::collections::MinHeap::from"
                ) || self.binary_heap_ty_is_min(ty)
                    || self.binary_heap_elem_is_reverse_i64(ty);
                let float_elem = self.heap_elem_is_float(ty);
                // An element the one-word entry points cannot order carries
                // its ordering descriptor into the heapify.
                let desc = self
                    .first_generic_of(ty)
                    .filter(|elem| !float_elem && self.heap_elem_needs_desc(*elem))
                    .and_then(|elem| self.ordering_stream(elem));
                let symbol = match (is_min, float_elem, desc.is_some()) {
                    (true, _, true) => "gos_rt_bheap_min_from_vec_desc",
                    (false, _, true) => "gos_rt_bheap_max_from_vec_desc",
                    (true, true, _) => "gos_rt_bheap_min_from_vec_f64",
                    (true, false, _) => "gos_rt_bheap_min_from_vec_i64",
                    (false, true, _) => "gos_rt_bheap_max_from_vec_f64",
                    (false, false, _) => "gos_rt_bheap_max_from_vec_i64",
                };
                let mut call_args = vec![Operand::Copy(Place::local(source))];
                if let Some(stream) = desc {
                    let text: String = stream.iter().map(|&b| b as char).collect();
                    call_args.push(Operand::Const(ConstValue::Str(text)));
                }
                let dest = self.fresh(ty);
                let next = self.new_block(span);
                self.terminate(Terminator::Call {
                    callee: Operand::Const(ConstValue::Str(symbol.to_string())),
                    args: call_args,
                    destination: Place::local(dest),
                    target: Some(next),
                });
                self.set_current(next);
                self.local_runtime_kind.insert(
                    dest,
                    if is_min {
                        "collections::MinHeap"
                    } else {
                        "collections::MaxHeap"
                    },
                );
                if is_min && self.binary_heap_elem_is_reverse_i64(ty) {
                    self.local_binary_heap_min_i64.insert(dest);
                }
                return Some(dest);
            }
            if joined == "String::from_utf8" && args.len() == 1 {
                let mut bytes_local = self.lower_expr(&args[0])?;
                if let TyKind::Array { elem, len } = self
                    .tcx
                    .kind_of(self.locals[bytes_local.0 as usize].ty)
                    .clone()
                {
                    bytes_local = self.coerce_array_to_vec(bytes_local, elem, len, span);
                }
                let result_ty = self.result_string_error_adt_ty();
                let dest = self.fresh(result_ty);
                let next = self.new_block(span);
                self.terminate(Terminator::Call {
                    callee: Operand::Const(ConstValue::Str("gos_rt_string_from_utf8".to_string())),
                    args: vec![Operand::Copy(Place::local(bytes_local))],
                    destination: Place::local(dest),
                    target: Some(next),
                });
                self.set_current(next);
                return Some(dest);
            }
            // `String::new()` / `String::with_capacity(_)` materialise
            // an empty owned String. Gos `String` is the runtime's
            // C-string representation, and the empty literal is the
            // canonical zero value. Without this passthrough the
            // call ends up as a typed-zero stub at codegen and any
            // downstream `push_str` (rewritten to `__concat`) sees
            // a null/garbage receiver instead of a real empty bytes
            // pointer.
            if joined == "String::with_capacity" && args.len() == 1 {
                let cap = self.lower_expr(&args[0])?;
                let str_ty = self.tcx.string_ty();
                let dest = self.fresh(str_ty);
                let next = self.new_block(span);
                self.terminate(Terminator::Call {
                    callee: Operand::Const(ConstValue::Str("gos_rt_str_with_capacity".to_string())),
                    args: vec![Operand::Copy(Place::local(cap))],
                    destination: Place::local(dest),
                    target: Some(next),
                });
                self.set_current(next);
                return Some(dest);
            }
            if joined == "String::new" && args.is_empty() {
                let str_ty = self.tcx.string_ty();
                let dest = self.fresh(str_ty);
                self.emit_assign(
                    Place::local(dest),
                    Rvalue::Use(Operand::Const(ConstValue::Str(String::new()))),
                    span,
                );
                return Some(dest);
            }
            // Every spelling of the empty map's constructor is the one name the
            // ownership passes read as a fresh map of the frame's own, which
            // also records how the map keeps vector or string values.
            if matches!(
                joined.as_str(),
                "collections::Map::new"
                    | "std::collections::Map::new"
                    | "HashMap::new"
                    | "collections::HashMap::new"
                    | "std::collections::HashMap::new"
            ) && args.is_empty()
                && matches!(self.tcx.kind_of(ty), gossamer_types::TyKind::HashMap { .. })
            {
                let mut renamed = callee.clone();
                if let HirExprKind::Path { segments, .. } = &mut renamed.kind {
                    *segments = vec![
                        gossamer_ast::Ident::new("Map"),
                        gossamer_ast::Ident::new("new"),
                    ];
                }
                return self.lower_call(call, &renamed, args, ty, span);
            }
            // `Map::with_capacity(n)` is the constructor `{}` lowers to once a
            // capacity is known, so it takes the runtime name every ownership
            // pass reads as a fresh map of the frame's own.
            if matches!(
                joined.as_str(),
                "Map::with_capacity"
                    | "collections::Map::with_capacity"
                    | "std::collections::Map::with_capacity"
                    | "HashMap::with_capacity"
                    | "collections::HashMap::with_capacity"
                    | "std::collections::HashMap::with_capacity"
            ) && args.len() == 1
                && matches!(self.tcx.kind_of(ty), gossamer_types::TyKind::HashMap { .. })
            {
                let cap_local = self.lower_expr(&args[0])?;
                let dest = self.fresh(ty);
                let after = self.new_block(span);
                self.terminate(Terminator::Call {
                    callee: Operand::Const(ConstValue::Str(
                        "gos_rt_map_new_with_capacity".to_string(),
                    )),
                    args: vec![Operand::Copy(Place::local(cap_local))],
                    destination: Place::local(dest),
                    target: Some(after),
                });
                self.set_current(after);
                return Some(dest);
            }
            // `Vec::with_capacity(n)` / `Vec::<T>::with_capacity(n)` reserves
            // an n-element buffer up front. The runtime helper takes
            // `(elem_bytes, cap)`, but the surface form passes only the
            // count, so derive the element width from the destination vec
            // type and emit the canonical two-argument call - the same shape
            // the `[v; n]` repeat lowering uses. Keyed under
            // `gos_rt_vec_with_capacity`, so the drop pass frees the result
            // like any other constructor-owned vec.
            if matches!(
                joined.as_str(),
                "Vec::with_capacity" | "collections::Vec::with_capacity"
            ) && args.len() == 1
            {
                use gossamer_types::{IntTy, TyKind};
                if let TyKind::Vec(e) | TyKind::Slice(e) = self.tcx.kind_of(ty) {
                    let elem_ty = *e;
                    let cap_local = self.lower_expr(&args[0])?;
                    let i64_ty = self.tcx.int_ty(IntTy::I64);
                    let elem_bytes_val = i128::from(self.elem_bytes_of(elem_ty).max(1));
                    let elem_bytes_local = self.fresh(i64_ty);
                    self.emit_assign(
                        Place::local(elem_bytes_local),
                        Rvalue::Use(Operand::Const(ConstValue::Int(elem_bytes_val))),
                        span,
                    );
                    let dest = self.fresh(ty);
                    let after = self.new_block(span);
                    self.terminate(Terminator::Call {
                        callee: Operand::Const(ConstValue::Str(
                            "gos_rt_vec_with_capacity".to_string(),
                        )),
                        args: vec![
                            Operand::Copy(Place::local(elem_bytes_local)),
                            Operand::Copy(Place::local(cap_local)),
                        ],
                        destination: Place::local(dest),
                        target: Some(after),
                    });
                    self.set_current(after);
                    return Some(dest);
                }
            }
        }
        // Variant constructor shortcut for `Result<T, E>` and
        // `Option<T>`: `Ok(v)` / `Err(v)` / `Some(v)` lower to
        // a `gos_rt_result_new(disc, payload)` call so the
        // resulting handle carries a real discriminant. Match
        // dispatch and `?`-propagation rely on the disc bit being
        // present at runtime.
        if let HirExprKind::Path { segments, .. } = &callee.kind {
            let last = segments.last().map(|s| s.name.as_str());
            // A user enum's own `Some` / `Ok` / `Err` is built as that enum.
            let user_variant = last.is_some_and(|variant| {
                self.enum_index_name_of(ty)
                    .is_some_and(|en| self.enums.variant_of_enum(&en, variant).is_some())
            });
            let disc = match last {
                _ if user_variant => None,
                Some("Ok" | "Some") => Some(0),
                Some("Err") => Some(1),
                _ => None,
            };
            if let Some(disc) = disc {
                if args.len() == 1 {
                    return self.lower_result_ctor(disc, &args[0], ty, span);
                }
            }
            // User-defined enum variants with payloads: `List::Cons
            // (v, rest)`. Allocate `[disc, p0, p1, ...]` on the heap
            // and return the pointer. Match dispatch reads disc from
            // offset 0 via `gos_rt_enum_disc`.
            if !args.is_empty()
                && let Some((enum_name, idx)) = self.enums.lookup(segments)
            {
                let result = self.lower_user_enum_ctor(
                    &enum_name,
                    u32::try_from(idx).unwrap_or(0),
                    args,
                    ty,
                    span,
                );
                // Tag the result local with its enum name. The checker leaves a
                // variant constructor's type a `Var`, so `==` / `.method()` /
                // `{:?}` on the value (or a `let`-bound copy of it, propagated
                // by the Let lowering) recover the enum from `local_struct`.
                if let Some(local) = result {
                    self.local_struct.insert(local, enum_name);
                }
                return result;
            }
            // F#-style iter / option / result combinator surface
            // (SPEC §10.4 / §10.4a / §10.4b). Data-last; closures
            // pass through `coerce_to_fn_trait_if_needed` so the
            // unified callable infra builds a real env pointer.
            if !user_fn {
                let joined: String = segments
                    .iter()
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>()
                    .join("::");
                if let Some(local) = self.try_lower_iter_call(&joined, args, ty, span) {
                    return Some(local);
                }
                if let Some(local) = self.try_lower_option_call(&joined, args, ty, span) {
                    return Some(local);
                }
                if let Some(local) = self.try_lower_combinator_call(&joined, args, ty, span) {
                    return Some(local);
                }
            }
        }
        // When the callee's `DefId` is known and its declared
        // return type is on record, prefer the callee's return
        // type over the call-expression's HIR type - the latter
        // may still be an inference variable.
        let ty = if let HirExprKind::Path { def: Some(def), .. } = &callee.kind {
            // Ground an unresolved call-expression type from the callee's
            // declared return type; the checker often leaves the former an
            // inference variable for cross-function calls. A concrete call
            // type is already the instantiated result - a generic call's
            // `id(s): String` is authoritative - so it is kept. A generic
            // declared return carries rigid `Param` slots that never ground
            // anything, so such a return is skipped in favor of the call's
            // own type.
            use gossamer_types::TyKind;
            if matches!(self.tcx.kind_of(ty), TyKind::Error | TyKind::Var(_)) {
                if let Some(registered) = self.fn_returns.get(def).copied() {
                    if matches!(self.tcx.kind_of(registered), TyKind::Error)
                        || self.ty_mentions_param(registered)
                    {
                        ty
                    } else {
                        registered
                    }
                } else {
                    ty
                }
            } else {
                ty
            }
        } else {
            ty
        };
        // Pin the call's dest type for known stdlib path callees
        // whose return kind is fixed. The typechecker leaves most
        // stdlib call-expression types as `Var` because no impl
        // index tracks them; the codegen then defaults to pointer-
        // or int-typed registers. Fix the printable kind here.
        let ty = {
            use gossamer_types::TyKind;
            if let HirExprKind::Path {
                segments,
                def: None,
                ..
            } = &callee.kind
            {
                let joined = segments
                    .iter()
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>()
                    .join("::");
                if matches!(self.tcx.kind_of(ty), TyKind::Error | TyKind::Var(_)) {
                    match joined.as_str() {
                        "math::sqrt" | "math::sin" | "math::cos" | "math::ln" | "math::log"
                        | "math::exp" | "math::abs" | "math::floor" | "math::ceil"
                        | "math::pow" | "time::now" => {
                            self.tcx.float_ty(gossamer_types::FloatTy::F64)
                        }
                        "time::now_ns" | "time::now_ms" | "strconv::parse_i64"
                        | "gos_rt_math_sqrt" => self.tcx.int_ty(gossamer_types::IntTy::I64),
                        // String-returning stdlib helpers. The
                        // runtime returns a `*mut c_char` which the
                        // codegen needs to know is a String so
                        // `.len()` / `.trim()` / `.as_bytes()` etc.
                        // dispatch to the `gos_rt_str_*` family
                        // instead of the generic `gos_rt_len`. The
                        // typechecker leaves these as `Var` because
                        // it doesn't index stdlib free functions;
                        // pin here as the last grounding step.
                        "io::read_line" | "std::io::read_line" | "format" => self.tcx.string_ty(),
                        _ => ty,
                    }
                } else {
                    ty
                }
            } else {
                ty
            }
        };
        // When the callee is a single-segment Path bound to a
        // local whose static type is a callable (`FnPtr` /
        // `FnTrait`), and the call expression's HIR type is
        // unresolved, extract the return type from the callee
        // signature directly. Without this, `add5(3)` (for
        // `add5: fn(i64) -> i64`) leaves the result as an
        // inference variable, which the print path then treats
        // as String - producing a `strlen` segfault on the i64
        // bit pattern returned from the closure body.
        let ty = {
            use gossamer_types::TyKind;
            if matches!(self.tcx.kind_of(ty), TyKind::Error | TyKind::Var(_)) {
                if let HirExprKind::Path {
                    segments,
                    def: None,
                    ..
                } = &callee.kind
                {
                    if segments.len() == 1 {
                        if let Some(local) = self.lookup_local(&segments[0].name) {
                            let local_ty = self.locals[local.0 as usize].ty;
                            match self.tcx.kind_of(local_ty) {
                                TyKind::FnPtr(sig) | TyKind::FnTrait(sig) => sig.output,
                                TyKind::FnDef { def, substs } => {
                                    let _ = substs;
                                    self.fn_returns.get(def).copied().unwrap_or(ty)
                                }
                                _ => ty,
                            }
                        } else {
                            ty
                        }
                    } else {
                        ty
                    }
                } else {
                    ty
                }
            } else {
                ty
            }
        };
        if let Some(local) = self.lower_struct_call(call, callee, args, ty, span) {
            return Some(local);
        }
        // Free-function `json::*` calls that route to runtime
        // helpers. Detect by joined path so the same lowering fires
        // whether the user wrote `use std::encoding::json` and
        // `json::parse(...)` or the fully-qualified
        // `std::encoding::json::parse(...)` form.
        if !user_fn && let Some(local) = self.lower_json_free_call(callee, args, span) {
            return Some(local);
        }
        if !user_fn && let Some(local) = self.lower_dyn_value_ctor(callee, args, span) {
            return Some(local);
        }
        // External Rust binding (`tuigoose::layout::rect`, etc.).
        // Resolves through `gossamer_resolve::external`, which the
        // signatures of the project's binding libraries populate.
        if !user_fn && let Some(local) = self.lower_external_binding_call(callee, args, span) {
            return Some(local);
        }
        // Same for the rest of the stdlib that maps cleanly to
        // a single runtime helper (errors, regex, fs, path,
        // bufio, http, gzip, slog, testing, …).
        if !user_fn && let Some(local) = self.lower_stdlib_free_call(callee, args, ty, span) {
            return Some(local);
        }
        // A call through a local that holds a closure calls the closure's
        // function directly, with the environment as the first argument. The
        // other arguments are passed as in any call.
        let closure_env: Option<(Local, String)> = match &callee.kind {
            HirExprKind::Path {
                segments,
                def: None,
                ..
            } if segments.len() == 1 => self.lookup_local(&segments[0].name).and_then(|local| {
                self.local_closure
                    .get(&local)
                    .cloned()
                    .map(|fn_name| (local, fn_name))
            }),
            _ => None,
        };
        // Pre-compute the joined path name for impl-method detection
        // and destination-type pinning (used twice below).
        let joined_path = match &callee.kind {
            HirExprKind::Path { segments, .. } => Some(
                segments
                    .iter()
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>()
                    .join("::"),
            ),
            _ => None,
        };
        // If the callee is an impl-method path, pin `ty` to the
        // method's declared return type (the resolver doesn't track
        // impl methods, so the call expression's HIR type is often
        // an unresolved variable for this case).
        let ty = if let Some(name) = joined_path.as_ref() {
            if let Some(Some(ret)) = self.impl_methods.get(name).copied() {
                use gossamer_types::TyKind;
                if matches!(self.tcx.kind_of(ty), TyKind::Error | TyKind::Var(_)) {
                    ret
                } else {
                    ty
                }
            } else {
                ty
            }
        } else {
            ty
        };
        let callee_operand = match &callee.kind {
            // `typeInfo::<T>()` on a type parameter: the concrete type's own
            // reflection, resolved in each specialised copy as `T::name(..)`
            // is.
            HirExprKind::Path {
                def: Some(_),
                segments,
            } if segments
                .last()
                .is_some_and(|s| s.name == gossamer_ast::common::TYPE_INFO_PARAM_FN) =>
            {
                let arg = self.substs_of(callee.ty).types().first().copied()?;
                let name = if matches!(self.tcx.kind_of(arg), gossamer_types::TyKind::Param { .. })
                {
                    crate::monomorph::param_assoc_callee(
                        self.tcx,
                        arg,
                        gossamer_ast::common::TYPE_INFO_PARAM_FN,
                    )?
                } else {
                    gossamer_types::printer::type_info_symbol(self.tcx, arg)?
                };
                Operand::Const(ConstValue::Str(name))
            }
            // `T::name(..)` names a trait function through a type parameter.
            // Which impl it reaches depends on the instantiation, so the
            // callee records the parameter's position and monomorphisation
            // resolves it in each specialised copy.
            HirExprKind::Path {
                def: Some(def),
                segments,
            } if segments.len() == 2 && self.tcx.type_param_of_def(*def).is_some() => {
                let name = self.tcx.type_param_of_def(*def).and_then(|param| {
                    crate::monomorph::param_assoc_callee(self.tcx, param, &segments[1].name)
                })?;
                Operand::Const(ConstValue::Str(name))
            }
            HirExprKind::Path { def: Some(def), .. }
                if joined_path
                    .as_ref()
                    .is_some_and(|n| self.impl_methods.contains_key(n)) =>
            {
                let _ = def;
                let name = joined_path
                    .clone()
                    .expect("joined_path guarded by `is_some_and` above");
                Operand::Const(ConstValue::Str(name))
            }
            HirExprKind::Path { def: Some(def), .. } => Operand::FnRef {
                def: *def,
                substs: self.substs_of(callee.ty),
            },
            HirExprKind::Path { def: None, .. } if closure_env.is_some() => {
                let (_, fn_name) = closure_env.clone().expect("guarded by `is_some` above");
                Operand::Const(ConstValue::Str(fn_name))
            }
            HirExprKind::Path {
                segments,
                def: None,
                ..
            } => {
                // Only treat a bare local as an indirect closure
                // callee when it came from a function parameter.
                // Other locals (e.g. bound to `Const(Str(name))`
                // by a `let f = bare_name`) still flow through the
                // by-name callee lookup so the direct dispatch path
                // resolves them to the named function body.
                if segments.len() == 1 {
                    if let Some(local) = self.lookup_local(&segments[0].name) {
                        use gossamer_types::TyKind;
                        // Prefer the recorded function-name binding
                        // when the local holds a `Const(Str(name))`
                        // (e.g. `let plus = __closure_0; plus(...)`).
                        // Falling back to the segment name alone
                        // loses the pointer to the synthesised body.
                        if let TyKind::FnDef { def, substs } =
                            self.tcx.kind_of(self.locals[local.0 as usize].ty).clone()
                            && !substs.is_empty()
                        {
                            // A generic function item bound to a name carries
                            // its instantiation in its type; the call names
                            // that instantiation, as a direct call to the item
                            // with the same arguments would.
                            Operand::FnRef { def, substs }
                        } else if let Some(name) = self
                            .local_fn_name
                            .get(&local)
                            .or_else(|| self.local_wrapped_fn.get(&local))
                            .cloned()
                        {
                            Operand::Const(ConstValue::Str(name))
                        } else if self.param_locals.contains(&local) {
                            Operand::Copy(Place::local(local))
                        } else if matches!(
                            self.tcx.kind_of(self.locals[local.0 as usize].ty),
                            TyKind::FnPtr(_)
                                | TyKind::FnDef { .. }
                                | TyKind::Closure { .. }
                                | TyKind::FnTrait(_)
                        ) {
                            // Local bound to a function-typed value
                            // (e.g. returned from `make_counter()`).
                            // Call it indirectly through the local.
                            Operand::Copy(Place::local(local))
                        } else {
                            Operand::Const(ConstValue::Str(segments[0].name.clone()))
                        }
                    } else {
                        Operand::Const(ConstValue::Str(segments[0].name.clone()))
                    }
                } else {
                    Operand::Const(ConstValue::Str(
                        segments
                            .iter()
                            .map(|s| s.name.as_str())
                            .collect::<Vec<_>>()
                            .join("::"),
                    ))
                }
            }
            _ => {
                let local = self.lower_expr(callee)?;
                Operand::Copy(Place::local(local))
            }
        };
        // Look up the callee's parameter types so we can apply
        // Fn-trait coercions per arg position. The call site of
        // `apply(f: Fn(i64) -> i64, ...)` with `f = bare_fn` needs
        // to wrap `bare_fn`'s code address into the env+code
        // shape; the call site of `apply(f, ...)` with `f` already
        // a closure (env-shaped) is a no-op.
        // Which parameters the callee only reads, and lets nothing outlive
        // the call through. A callee that is not a resolved name states
        // nothing, so none of its parameters is assumed read-only.
        // A generic callee's answer is read against this call's own type
        // arguments.
        // The parameters the callee only reads and never carries into its
        // answer: an argument there is the caller's for the whole call.
        let callee_param_reads_only: Option<Vec<bool>> = match &callee.kind {
            HirExprKind::Path { def: Some(def), .. } => {
                self.fn_param_shareable.get(def).map(|shares| {
                    let type_args =
                        crate::monomorph::subst_type_arguments(&self.substs_of(callee.ty));
                    shares
                        .iter()
                        .map(|share| share.holds(self.tcx, &type_args))
                        .collect()
                })
            }
            _ => None,
        };
        let callee_param_shareable: Option<Vec<bool>> = match &callee.kind {
            HirExprKind::Path { def: Some(def), .. } => {
                self.fn_param_shareable.get(def).map(|shares| {
                    let type_args =
                        crate::monomorph::subst_type_arguments(&self.substs_of(callee.ty));
                    // A parameter the callee carries into its answer takes the
                    // argument's storage where the analysis found nothing
                    // writes the argument or the answer.
                    shares
                        .iter()
                        .enumerate()
                        .map(|(idx, share)| {
                            share.holds(self.tcx, &type_args)
                                || (*share == crate::lower::helpers::escape::ParamShare::Carried
                                    && self.fn_param_shareable.shares_carried_arg(call, idx))
                        })
                        .collect()
                })
            }
            HirExprKind::Path {
                segments,
                def: None,
            } if matches!(
                segments.as_slice(),
                [only] if gossamer_hir::is_serde_writing_walk(&only.name)
            ) =>
            {
                Some(vec![true; args.len()])
            }
            _ => None,
        };
        let callee_effects = match &callee.kind {
            HirExprKind::Path { def: Some(def), .. } => self.region_effects.of_fn(*def),
            _ => None,
        };
        // A callee specialised per const value takes and answers concrete
        // `[T; N]` arrays, so none of the runtime-length carrier coercions
        // below apply to it.
        let callee_const_layout = match &callee.kind {
            HirExprKind::Path { def: Some(def), .. }
                if self
                    .tcx
                    .is_const_layout_callable(&crate::lower::const_layout_fn_key(*def)) =>
            {
                true
            }
            // A call inside a dependency module names the method with the
            // module prefix; the set is keyed the way the impl declares it.
            _ => joined_path.as_deref().is_some_and(|name| {
                let segments: Vec<&str> = name.split("::").collect();
                let declared = segments[segments.len().saturating_sub(2)..].join("::");
                self.tcx.is_const_layout_callable(name)
                    || self.tcx.is_const_layout_callable(&declared)
            }),
        };
        let callee_param_tys: Option<Vec<Ty>> = match &callee.kind {
            HirExprKind::Path { def: Some(def), .. } => self.fn_inputs.get(def).cloned(),
            _ => None,
        }
        // A method reached through its type (`Type::method(value, ..)`) states
        // its parameters, receiver first, under the name its body carries.
        // A call inside a dependency module joins the callee path with the
        // module prefix (`gui::widgets::Widget::decorate`), while this map is
        // keyed the way the impl declares it (`Widget::decorate`), so retry
        // with the last two segments before giving up: without the parameter
        // types a lifted bare-closure argument skips its Fn wrap and reaches
        // the callee as a raw name string.
        .or_else(|| {
            joined_path.as_ref().and_then(|name| {
                self.impl_method_inputs.get(name).cloned().or_else(|| {
                    let segments: Vec<&str> = name.split("::").collect();
                    if segments.len() > 2 {
                        let suffix = segments[segments.len() - 2..].join("::");
                        self.impl_method_inputs.get(&suffix).cloned()
                    } else {
                        None
                    }
                })
            })
        })
        // A callee that is not a resolved name - a closure, an `Fn`
        // parameter, a local holding a function value - states its
        // parameters in its own type. Without them every per-argument
        // coercion below is skipped, and a `&[T; N]` argument reaches a
        // `&[T]` parameter as a flat buffer the callee then reads as a
        // `GosVec` header.
        .or_else(|| match self.tcx.kind_of(callee.ty) {
            gossamer_types::TyKind::FnPtr(sig) | gossamer_types::TyKind::FnTrait(sig) => {
                Some(sig.inputs.clone())
            }
            gossamer_types::TyKind::Ref { inner, .. } => match self.tcx.kind_of(*inner) {
                gossamer_types::TyKind::FnPtr(sig) | gossamer_types::TyKind::FnTrait(sig) => {
                    Some(sig.inputs.clone())
                }
                _ => None,
            },
            _ => None,
        });
        // `__concat` / `__debug` carry every `println!` / `format!` argument,
        // and the bare print builtins take their values directly. A struct
        // argument with a derived `Type::fmt` is rendered to a String first so
        // the compiled tiers can format it (they cannot print an aggregate).
        // A program may declare its own `print` / `println`, which takes its
        // argument as written; only the prelude builtins (no user `def`
        // behind the name) render their arguments.
        // `__debug` is the `{:?}` channel and answers through `impl Debug`;
        // every other rendering callee is `{}` and answers through
        // `impl Display`.
        let renders_debug_channel_method = match &callee.kind {
            HirExprKind::Path { segments, .. }
                if segments.len() == 1 && segments[0].name.as_str() == "__debug" =>
            {
                "fmt"
            }
            _ => "to_string",
        };
        let callee_renders_aggregates = matches!(
            &callee.kind,
            HirExprKind::Path { segments, def, .. }
                if segments.len() == 1
                    && (matches!(segments[0].name.as_str(), "__concat" | "__debug")
                        || (def.is_none()
                            && matches!(
                                segments[0].name.as_str(),
                                "println" | "print" | "eprintln" | "eprint"
                            )))
        );
        let mut arg_operands = Vec::with_capacity(args.len());
        // `&mut <bare-local>` arguments of a writeback type (scalar / String)
        // lower to a by-slot-address `Rvalue::Ref`. After the call the callee
        // may have stored a new value through that address; reload the local
        // from `*ref` so the caller's binding sees it. This is mandatory on the
        // Cranelift tier - its locals are SSA Variables with no machine
        // address, so the Ref materialises a throwaway stack slot the callee
        // writes into; without the reload the round-trip is lost. On the LLVM
        // tier the local is alloca-backed and the reload re-reads the same
        // alloca (a harmless no-op). Recorded as (place_local, ref_local).
        let mut mut_ref_reloads: Vec<ArgWriteback> = Vec::new();
        for (idx, arg) in args.iter().enumerate() {
            // Detect an explicit `&mut <bare local>` of a writeback type;
            // the matching `Rvalue::Ref` emission lives in `lower_unary`.
            let reload_target = self.mut_ref_reload_target(arg);
            let read_window = self.lower_read_only_window_arg(
                args,
                idx,
                callee_param_shareable.as_deref(),
                callee_param_tys.as_deref(),
                span,
            );
            // A rendering callee formats a collection when it runs, after
            // every argument; a later argument that calls something may
            // change the collection first, so it is rendered where it is
            // read, through the same dispatch a lone `{}` uses.
            let eager_render = callee_renders_aggregates
                && read_window.is_none()
                && self.renders_by_handle(arg.ty)
                && args[idx + 1..].iter().any(contains_call);
            let rendered_arg;
            let arg = if eager_render {
                rendered_arg = rendered_now(arg, self.tcx.string_ty());
                &rendered_arg
            } else {
                arg
            };
            let local = match read_window {
                Some(window) => window,
                None => match self.lower_narrow_element_ref(arg, span) {
                    Some((reference, writeback)) => {
                        mut_ref_reloads.push(writeback);
                        reference
                    }
                    None => self.lower_expr(arg)?,
                },
            };
            if read_window.is_none()
                && matches!(&arg.kind, HirExprKind::MethodCall { name, args, .. }
                    if args.is_empty() && matches!(name.name.as_str(), "as_bytes" | "bytes"))
                && self.param_reads_only(
                    callee_param_tys.as_deref(),
                    callee_param_reads_only.as_deref(),
                    idx,
                )
            {
                self.view_string_bytes_result(local);
            }
            if let Some(place_local) = reload_target {
                mut_ref_reloads.push(ArgWriteback::Rebind {
                    local: place_local,
                    reference: local,
                });
            }
            // 0.7.0 flag::Cell auto-deref at the user-fn call
            // boundary - matches the VM tier's behaviour so
            // `f(flags.output)` passes the unwrapped value.
            let local = self.auto_deref_cell(local, span);
            // A rendering callee prints the value a reference names, as the
            // VM does, never the reference itself.
            let local = if callee_renders_aggregates {
                self.deref_for_rendering(local, span)
            } else {
                local
            };

            // Wrap when the source MIR local holds a raw code
            // address (named fn item, lifted closure name, or a
            // `let f = some_fn`). Capturing closures registered
            // in `local_closure` are env_ptr-shaped already and
            // skip this path.
            let in_closure_map = self.local_closure.contains_key(&local);
            let in_fn_name_map = self.local_fn_name.contains_key(&local);
            let local_kind_is_fn = matches!(
                self.tcx.kind_of(self.locals[local.0 as usize].ty),
                gossamer_types::TyKind::FnDef { .. } | gossamer_types::TyKind::FnPtr(_)
            );
            let arg_is_fn_item = !in_closure_map
                && (in_fn_name_map
                    || local_kind_is_fn
                    || matches!(&arg.kind, HirExprKind::Path { def: Some(_), .. }));
            let local = if arg_is_fn_item {
                if let Some(params) = callee_param_tys.as_ref() {
                    if let Some(expected) = params.get(idx).copied() {
                        // Instantiated, because the thunk that adapts a bare
                        // fn item to the env-taking callable shape is named
                        // for its signature's register classes. A generic
                        // `Fn(T) -> U` parameter names the all-integer thunk,
                        // which hands an `f64` argument over in the integer
                        // file and reads the result back out of it; the call
                        // through the environment uses the instantiated
                        // signature, so the thunk has to as well.
                        let expected = self.instantiate_param_ty(callee.ty, expected);
                        // A callee named without its instantiation (a method
                        // reached through its type) is instantiated by the
                        // argument itself.
                        let expected = self.instantiate_param_ty_from_arg(expected, arg.ty);
                        self.coerce_to_fn_trait_if_needed(local, expected, span)
                    } else {
                        local
                    }
                } else {
                    local
                }
            } else {
                local
            };
            // Coerce flat Array { T, N } to a proper GosVec when the
            // callee's parameter expects Vec<T> / Slice<T>.  Without this
            // a literal like `[1,2,3]` bound as `Array{i64,3}` passes a
            // flat-buffer pointer to a function that calls gos_rt_vec_get
            // on it, reading element[0]=1 as the GosVec length and then
            // going out of bounds or segfaulting.
            let local = {
                use gossamer_types::TyKind;
                let local_ty = self.locals[local.0 as usize].ty;
                let expected_opt = callee_param_tys.as_ref().and_then(|p| p.get(idx).copied());
                // See through a `&` borrow on both sides. In the GC aliasing
                // model `&[T]` and `[T]` share a representation, so a `&[T]` /
                // `&Vec<T>` parameter is `Ref { Slice/Vec }`; and an inline
                // `[T; N]` array borrowed as `&[T]` (e.g. `f(&xs)` where
                // `let xs = [1,2,3]`) reaches here as `Ref { Array }`. Both
                // must still trigger the array→GosVec coercion, or the callee
                // reads the inline flat buffer as a GosVec header (garbage /
                // segfault). Without unwrapping the ref, the coercion fired
                // only for by-value `[T]`/`Vec` params and silently skipped
                // every `&[T]` parameter.
                let deref = |b: &Self, t: Ty| match b.tcx.kind_of(t) {
                    TyKind::Ref { inner, .. } => *inner,
                    _ => t,
                };
                let local_inner = deref(self, local_ty);
                if let TyKind::Array { elem, len } = self.tcx.kind_of(local_inner).clone() {
                    if let Some(expected) = expected_opt {
                        let expected_inner = deref(self, expected);
                        // A const generic array parameter (`[T; N]`) is carried
                        // by the callee as a runtime-length sequence, so a
                        // concrete-length array argument is coerced to a GosVec
                        // just like a `Vec<T>` / `[T]` parameter.
                        let expected_is_const_array = matches!(
                            self.tcx.kind_of(expected_inner),
                            TyKind::Array {
                                len: gossamer_types::ArrayLen::Param(_),
                                ..
                            }
                        );
                        if matches!(
                            self.tcx.kind_of(expected_inner),
                            TyKind::Vec(_) | TyKind::Slice(_)
                        ) || (expected_is_const_array && !callee_const_layout)
                        {
                            // A `&[T]` parameter borrows: the caller's array
                            // outlives the call and reclaims its element
                            // children at its own drop. Build a non-owning
                            // view so the coerced slice never deep-frees
                            // those children. A by-value `Vec<T>` / `[T]`
                            // parameter takes ownership, so keep the owning
                            // copy.
                            let param_is_borrow =
                                matches!(self.tcx.kind_of(expected), TyKind::Ref { .. });
                            if param_is_borrow {
                                let frame = Self::frame_view_ok(callee_effects, idx);
                                let writes = matches!(
                                    self.tcx.kind_of(expected),
                                    TyKind::Ref {
                                        mutability: gossamer_types::Mutbl::Mut,
                                        ..
                                    }
                                );
                                self.coerce_borrow_array_to_vec(
                                    local, elem, len, frame, writes, span,
                                )
                            } else {
                                self.coerce_array_to_vec(local, elem, len, span)
                            }
                        } else {
                            local
                        }
                    } else {
                        local
                    }
                } else {
                    local
                }
            };
            // Gossamer has value semantics for owned arguments, so the callee
            // gets independent growable storage - including Vec fields nested
            // in a by-value struct or tuple - whenever it could write the
            // parameter or let it outlive the call. A callee that provably
            // does neither reads the caller's storage instead, and the
            // argument crosses as the handle. A reference parameter keeps the
            // original storage either way and preserves write-through
            // behavior.
            let local = {
                use gossamer_types::TyKind;
                // A handle read out of a container (`v[0]` of a `Vec<Map<..>>`)
                // is a bare word in MIR; the argument's own type says it is a
                // table the copy below has to clone.
                let source_ty = {
                    let word_ty = self.locals[local.0 as usize].ty;
                    if self.map_or_set_clone_symbol(word_ty).is_none()
                        && self.set_clone_symbol_for_local(local).is_none()
                        && self.map_or_set_clone_symbol(arg.ty).is_some()
                    {
                        arg.ty
                    } else {
                        word_ty
                    }
                };
                // A generic parameter takes the argument's own type.
                let expected_ty = callee_param_tys
                    .as_ref()
                    .and_then(|p| p.get(idx).copied())
                    .map(|expected| {
                        if matches!(self.tcx.kind_of(expected), TyKind::Param { .. }) {
                            source_ty
                        } else {
                            expected
                        }
                    });
                let callee_shares_storage = callee_param_shareable
                    .as_ref()
                    .is_some_and(|flags| flags.get(idx).copied().unwrap_or(false))
                    || self.fn_param_shareable.shares_with_value(call, idx);
                // A struct or tuple read out of a place (`*self`, `self.eng`,
                // `rows[i]`) for a parameter the callee only reads and does not
                // keep is lent to the call where it lies: the place holds its
                // children for the whole call, so the read takes no shares. A
                // callee that reaches shared storage (a static, a closure, a
                // goroutine) could change the place, and takes a copy.
                if callee_shares_storage
                    && Self::frame_view_ok(callee_effects, idx)
                    && Self::is_place_read(arg)
                    && self.is_inline_aggregate_ty(self.locals[local.0 as usize].ty)
                    && !self.named_locals.contains(&local)
                    && !Self::call_may_write_place(arg, None, args)
                {
                    self.lent_slots.push(local);
                }
                // A Gossamer callee's own frame swaps every value-container
                // field of a by-value aggregate parameter - a `Map`, `Set`,
                // `Deque`, or heap, none of which carries a reference count -
                // for a copy of its own on entry, which is the independent
                // storage a copy here would be for, so making one first copies
                // the same table twice per call. A `Vec` or slice field is the
                // exception the copy stays for: the callee's share of one is a
                // retain, so its `push` would reach the caller's vector.
                let callee_copies_its_aggregate = callee_param_shareable.is_some()
                    && expected_ty.is_some_and(|expected| {
                        let fields = crate::lower::aggregate_rc_field_paths(self.tcx, expected);
                        !fields.is_empty()
                            && fields
                                .iter()
                                .all(|(_, kind)| *kind != crate::lower::FieldRcKind::Vec)
                    });
                let owned_clone_parameter = !callee_shares_storage
                    && !callee_copies_its_aggregate
                    && expected_ty.is_some_and(|expected| {
                        (!self.is_enum_ty(expected) || self.tcx.is_flat_enum_ty(expected))
                            && matches!(
                                self.tcx.kind_of(expected),
                                TyKind::Vec(_)
                                    | TyKind::Adt { .. }
                                    | TyKind::Tuple(_)
                                    | TyKind::Array { .. }
                                    | TyKind::HashMap { .. }
                            )
                    });
                if owned_clone_parameter
                    && !is_fresh_value(arg)
                    && (matches!(
                        self.tcx.kind_of(source_ty),
                        TyKind::Vec(_)
                            | TyKind::Adt { .. }
                            | TyKind::Tuple(_)
                            | TyKind::Array { .. }
                            | TyKind::HashMap { .. }
                    ) || self.set_clone_symbol_for_local(local).is_some())
                {
                    let cloned = self.fresh(source_ty);
                    self.emit_owned_clone_of_argument(local, cloned, span);
                    cloned
                } else {
                    local
                }
            };
            // Render a struct / enum argument of a rendering callee through
            // the method its channel names (a String), so a `println!` of an
            // aggregate compiles on Cranelift / LLVM instead of bailing.
            let local = if callee_renders_aggregates {
                self.adt_fmt_rendered(local, renders_debug_channel_method, span)
            } else {
                local
            };
            let local = {
                let expected = callee_param_tys.as_ref().and_then(|p| p.get(idx).copied());
                self.match_reference_parameter(local, expected, span)
            };
            arg_operands.push(Operand::Copy(Place::local(local)));
        }
        // When an inline closure literal is the callee (e.g. `x |> |s| f(s)`),
        // `ty` may still be the FnPtr type of the closure rather than its
        // return type. Resolve the return type from the callee operand's sig.
        let ty = {
            use gossamer_types::TyKind;
            if matches!(
                self.tcx.kind_of(ty),
                TyKind::Var(_) | TyKind::Error | TyKind::FnPtr(_) | TyKind::FnTrait(_)
            ) {
                if let Operand::Copy(Place {
                    local: callee_local,
                    projection,
                }) = &callee_operand
                {
                    if projection.is_empty() {
                        let callee_local_ty = self.locals[callee_local.0 as usize].ty;
                        match self.tcx.kind_of(callee_local_ty) {
                            TyKind::FnPtr(sig) | TyKind::FnTrait(sig) => {
                                let out = sig.output;
                                if matches!(self.tcx.kind_of(out), TyKind::Var(_) | TyKind::Error) {
                                    ty
                                } else {
                                    out
                                }
                            }
                            _ => ty,
                        }
                    } else {
                        ty
                    }
                } else {
                    ty
                }
            } else {
                ty
            }
        };
        // A const generic function returns its `[T; N]` as the runtime-length
        // sequence its body holds. The call site knows `N`, so the fixed
        // array the caller's type names is rebuilt from that sequence.
        let carrier_array = match (&callee.kind, self.tcx.kind_of(ty)) {
            _ if callee_const_layout => None,
            (
                HirExprKind::Path { def: Some(def), .. },
                TyKind::Array {
                    elem,
                    len: gossamer_types::ArrayLen::Concrete(len),
                },
            ) if self.fn_returns.get(def).is_some_and(|ret| {
                matches!(self.tcx.kind_of(*ret), TyKind::Vec(_) | TyKind::Slice(_))
            }) =>
            {
                Some((*elem, *len))
            }
            // An impl's function named by path answers the same carrier.
            (HirExprKind::Path { .. }, _) => joined_path
                .as_deref()
                .and_then(|name| self.const_array_method_result(name, ty)),
            _ => None,
        };
        let dest = match carrier_array {
            Some((elem, _)) => {
                let carrier_ty = self.tcx.intern(TyKind::Slice(elem));
                self.fresh(carrier_ty)
            }
            None => self.fresh(ty),
        };
        // Pre-register the destination's struct name so subsequent
        // `dest.field` projections resolve to a concrete struct
        // even when the type checker leaves the call's HIR type
        // partially elaborated.
        if let Some(sname) = self.struct_name_of(ty) {
            self.local_struct.insert(dest, sname);
        }
        if let Some((env, _)) = closure_env {
            arg_operands.insert(0, Operand::Copy(Place::local(env)));
        }
        let next = self.new_block(span);
        self.terminate(Terminator::Call {
            callee: callee_operand,
            args: arg_operands,
            destination: Place::local(dest),
            target: Some(next),
        });
        self.set_current(next);
        self.emit_arg_writebacks(mut_ref_reloads, span);
        if let Some((elem, len)) = carrier_array {
            return self.array_from_const_generic_carrier(dest, elem, len, ty, callee);
        }
        Some(dest)
    }

    /// The fixed `[elem; len]` array a const generic call answers, read out
    /// of the runtime-length sequence the callee returned. Each element is
    /// read the way an indexed read of that sequence is, so an element that
    /// holds a reference count takes its share for the array.
    pub(crate) fn array_from_const_generic_carrier(
        &mut self,
        carrier: Local,
        elem: Ty,
        len: usize,
        ty: Ty,
        call: &HirExpr,
    ) -> Option<Local> {
        let name = format!("__gos_const_array_{}", carrier.0);
        self.bind_local(&name, carrier);
        let i64_ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
        let carrier_ty = self.locals[carrier.0 as usize].ty;
        let (id, span) = (call.id, call.span);
        let elements = (0..len)
            .map(|index| HirExpr {
                id,
                span,
                ty: elem,
                kind: HirExprKind::Index {
                    base: Box::new(HirExpr {
                        id,
                        span,
                        ty: carrier_ty,
                        kind: HirExprKind::Path {
                            segments: vec![Ident::new(name.clone())],
                            def: None,
                        },
                    }),
                    index: Box::new(HirExpr {
                        id,
                        span,
                        ty: i64_ty,
                        kind: HirExprKind::Literal(HirLiteral::Int(index.to_string())),
                    }),
                },
            })
            .collect();
        let array = HirExpr {
            id,
            span,
            ty,
            kind: HirExprKind::Array(gossamer_hir::HirArrayExpr::List(elements)),
        };
        self.lower_expr(&array)
    }

    /// For a `&mut <bare local>` argument of a writeback type (scalar /
    /// `String`), returns the borrowed local - the destination of the
    /// post-call `place = *ref` reload. Mirrors the `Rvalue::Ref` emission
    /// gate in `lower_unary`: only `&mut` over a place-expr of a scalar or
    /// `String` operand takes a slot address. A bare path that *forwards* an
    /// existing `&mut` parameter is already a pointer and needs no reload, so
    /// only the explicit `&mut <local>` form qualifies.
    /// Hands an argument over in the shape the callee's declared parameter
    /// reads. A reference to a scalar is the address of a slot, so a `&T`
    /// parameter needs one even when the argument is a bare value; a shared
    /// `&String` is the string pointer itself, so a `&mut String` argument -
    /// which is the address of the caller's slot - is loaded first. Every
    /// other pairing already shares its representation and passes unchanged.
    fn match_reference_parameter(
        &mut self,
        local: Local,
        expected: Option<Ty>,
        span: Span,
    ) -> Local {
        use gossamer_types::TyKind;
        let Some(expected) = expected else {
            return local;
        };
        let TyKind::Ref {
            inner: expected_inner,
            mutability: expected_mut,
        } = self.tcx.kind_of(expected)
        else {
            return local;
        };
        let (expected_inner, expected_mut) = (*expected_inner, *expected_mut);
        let actual = self.locals[local.0 as usize].ty;
        let actual_ref = match self.tcx.kind_of(actual) {
            TyKind::Ref {
                inner, mutability, ..
            } => Some((*inner, *mutability)),
            _ => None,
        };
        if self.slot_addressed_pointee(expected_inner) {
            // Already a reference: forwarding one parameter into the next
            // hands over the same address.
            if actual_ref.is_some() {
                return local;
            }
            let dest = self.fresh(expected);
            self.emit_assign(
                Place::local(dest),
                Rvalue::Ref {
                    mutable: expected_mut == gossamer_types::Mutbl::Mut,
                    place: Place::local(local),
                },
                span,
            );
            return dest;
        }
        let reborrowing_string = expected_mut == gossamer_types::Mutbl::Not
            && matches!(self.tcx.kind_of(expected_inner), TyKind::String)
            && matches!(actual_ref, Some((_, gossamer_types::Mutbl::Mut)));
        if reborrowing_string {
            return self.load_slot_value(local, expected_inner, span);
        }
        local
    }

    /// Lowers `Deque::new()` / `Queue::new()` / `Stack::new()` into a store
    /// typed for the element the call's own type names, plus the ownership
    /// tag that store needs. The element type is not recoverable from the
    /// handle the constructor answers, so both are settled here, where the
    /// call's type is still in hand.
    fn try_lower_slot_container_new(&mut self, joined: &str, ty: Ty, span: Span) -> Option<Local> {
        let (runtime_kind, ctor) = match joined {
            "Deque::new"
            | "VecDeque::new"
            | "collections::Deque::new"
            | "collections::VecDeque::new" => ("collections::VecDeque", "gos_rt_deque_new_typed"),
            "Queue::new"
            | "VecQueue::new"
            | "collections::Queue::new"
            | "collections::VecQueue::new" => ("collections::VecQueue", "gos_rt_deque_new_typed"),
            "Stack::new"
            | "VecStack::new"
            | "collections::Stack::new"
            | "collections::VecStack::new" => ("collections::VecStack", "gos_rt_deque_new_typed"),
            "MaxHeap::new"
            | "BinaryHeap::new"
            | "MaxBinaryHeap::new"
            | "collections::MaxHeap::new"
            | "collections::BinaryHeap::new"
            | "collections::MaxBinaryHeap::new" => {
                ("collections::MaxHeap", "gos_rt_bheap_new_typed")
            }
            "MinHeap::new"
            | "MinBinaryHeap::new"
            | "collections::MinHeap::new"
            | "collections::MinBinaryHeap::new" => {
                ("collections::MinHeap", "gos_rt_bheap_new_typed")
            }
            _ => return None,
        };
        // A heap of one-word scalars keeps the integer and float entry
        // points, whose store the untyped constructor already allocates.
        let heap = ctor == "gos_rt_bheap_new_typed";
        let elem = self.first_generic_of(ty)?;
        // A heap sifts through whole words - the scalar entry points read a
        // slot as an `i64` - so its store never takes a narrower stride.
        let slot_bytes = self.type_slot_bytes(elem).max(1);
        let elem_bytes = i128::from(if heap { slot_bytes.max(8) } else { slot_bytes });
        let kind = i128::from(self.vec_elem_kind_tag(elem));
        let i64_ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
        let const_arg = |builder: &mut Self, value: i128| {
            let local = builder.fresh(i64_ty);
            builder.emit_assign(
                Place::local(local),
                Rvalue::Use(Operand::Const(ConstValue::Int(value))),
                span,
            );
            Operand::Copy(Place::local(local))
        };
        let bytes_arg = const_arg(self, elem_bytes);
        let kind_arg = const_arg(self, kind);
        // The handle keeps the container's own type: it is one slot either
        // way, and the element type is what the format site reads to render
        // an element the integer shim cannot.
        let dest = self.fresh(ty);
        let next = self.new_block(span);
        self.terminate(Terminator::Call {
            callee: Operand::Const(ConstValue::Str(ctor.to_string())),
            args: vec![bytes_arg, kind_arg],
            destination: Place::local(dest),
            target: Some(next),
        });
        self.set_current(next);
        self.local_runtime_kind.insert(dest, runtime_kind);
        if let Some(ownership) = crate::lower::helpers::elem_ownership(self.tcx, elem)
            && std::env::var_os("GOS_NO_ELEM_META").is_none()
        {
            // A heap's handle is its element store; a deque's addresses it.
            let store = if heap {
                dest
            } else {
                let store = self.fresh(i64_ty);
                let after_store = self.new_block(span);
                self.terminate(Terminator::Call {
                    callee: Operand::Const(ConstValue::Str("gos_rt_deque_vec".to_string())),
                    args: vec![Operand::Copy(Place::local(dest))],
                    destination: Place::local(store),
                    target: Some(after_store),
                });
                self.set_current(after_store);
                store
            };
            let mut args = vec![Operand::Copy(Place::local(store))];
            if let Some(meta) = ownership.meta() {
                args.push(Operand::Const(ConstValue::Str(meta.to_string())));
            }
            let unit_ty = self.tcx.unit();
            let sink = self.fresh(unit_ty);
            self.emit_assign(
                Place::local(sink),
                Rvalue::CallIntrinsic {
                    name: ownership.symbol(),
                    args,
                },
                span,
            );
        }
        Some(dest)
    }

    /// The `Vec` element-kind tag an element store of `elem` elements carries,
    /// naming what one slot owns.
    pub(crate) fn vec_elem_kind_tag(&self, elem: Ty) -> u8 {
        self.tcx.vec_elem_kind(elem)
    }

    /// Lowers `&mut xs[i]` over a sequence that stores its elements narrower
    /// than a word to the address of a word holding a copy of the element,
    /// answering the reference and the writeback that stores the word into
    /// the element after the call. A callee writes a whole word through a
    /// `&mut` parameter, which at the element's own address would overwrite
    /// its neighbours.
    pub(crate) fn lower_narrow_element_ref(
        &mut self,
        arg: &HirExpr,
        span: Span,
    ) -> Option<(Local, ArgWriteback)> {
        use gossamer_types::TyKind;
        let HirExprKind::Unary {
            op: HirUnaryOp::RefMut,
            operand,
        } = &arg.kind
        else {
            return None;
        };
        let HirExprKind::Index { base, index } = &operand.kind else {
            return None;
        };
        // `&mut xs[lo..hi]` is a window of the sequence, not an element.
        if !matches!(self.tcx.kind_of(index.ty), TyKind::Int(_)) {
            return None;
        }
        let (TyKind::Vec(elem) | TyKind::Slice(elem)) =
            *self.tcx.kind_of(self.peel_ref_ty(base.ty))
        else {
            return None;
        };
        if !self
            .tcx
            .vec_scalar_elem_bytes(elem)
            .is_some_and(|bytes| bytes < 8)
        {
            return None;
        }
        let base = self.lower_expr(base)?;
        let index = self.lower_expr(index)?;
        let word = self.emit_rt_call("gos_rt_vec_get_i64", vec![base, index], elem, span);
        let reference = self.fresh(arg.ty);
        self.emit_assign(
            Place::local(reference),
            Rvalue::Ref {
                mutable: true,
                place: Place::local(word),
            },
            span,
        );
        Some((
            reference,
            ArgWriteback::Element {
                base,
                index,
                reference,
            },
        ))
    }

    /// Stores what each `&mut` argument's callee left behind the reference
    /// back into the place the argument named.
    pub(crate) fn emit_arg_writebacks(&mut self, writebacks: Vec<ArgWriteback>, span: Span) {
        let deref = |reference: Local| {
            Rvalue::Use(Operand::Copy(Place {
                local: reference,
                projection: vec![crate::ir::Projection::Deref],
            }))
        };
        for writeback in writebacks {
            match writeback {
                ArgWriteback::Rebind { local, reference } => {
                    self.emit_assign(Place::local(local), deref(reference), span);
                }
                ArgWriteback::Element {
                    base,
                    index,
                    reference,
                } => {
                    let elem = self.peel_ref_ty(self.locals[reference.0 as usize].ty);
                    let word = self.fresh(elem);
                    self.emit_assign(Place::local(word), deref(reference), span);
                    let unit = self.tcx.unit();
                    let _ = self.emit_rt_call(
                        "gos_rt_vec_set_i64",
                        vec![base, index, word],
                        unit,
                        span,
                    );
                }
            }
        }
    }

    pub(crate) fn mut_ref_reload_target(&self, arg: &HirExpr) -> Option<Local> {
        let HirExprKind::Unary {
            op: HirUnaryOp::RefMut,
            operand,
        } = &arg.kind
        else {
            return None;
        };
        let HirExprKind::Path { segments, .. } = &operand.kind else {
            return None;
        };
        let [seg] = segments.as_slice() else {
            return None;
        };
        let local = self.lookup_local(&seg.name)?;
        let writeback =
            self.mut_ref_takes_slot_address(operand.ty, self.locals[local.0 as usize].ty);
        writeback.then_some(local)
    }
}

/// `__concat(expr)`: `expr` rendered to a `String` where it is evaluated.
fn rendered_now(expr: &HirExpr, string_ty: Ty) -> HirExpr {
    let callee = HirExpr {
        kind: HirExprKind::Path {
            segments: vec![gossamer_ast::Ident {
                name: "__concat".to_string(),
            }],
            def: None,
        },
        ..expr.clone()
    };
    HirExpr {
        kind: HirExprKind::Call {
            callee: Box::new(callee),
            args: vec![expr.clone()],
        },
        ty: string_ty,
        ..expr.clone()
    }
}

/// Whether `expr` calls a function or method anywhere inside it.
fn contains_call(expr: &HirExpr) -> bool {
    let mut found = false;
    crate::lower::walk_exprs(expr, &mut |e| {
        found |= matches!(
            e.kind,
            HirExprKind::Call { .. } | HirExprKind::MethodCall { .. }
        );
    });
    found
}

impl Builder<'_> {
    /// Whether a rendering callee reads a value of `ty` through its handle
    /// when it runs, rather than receiving the value itself: a sequence or
    /// map, which a call could change in place.
    fn renders_by_handle(&self, ty: Ty) -> bool {
        use gossamer_types::TyKind;
        matches!(
            self.tcx.kind_of(self.peel_ref_ty(ty)),
            TyKind::Vec(_) | TyKind::Slice(_) | TyKind::HashMap { .. }
        )
    }
}

/// What a call stores back after the callee returns, for a `&mut` argument
/// that named a copy rather than the caller's place itself.
pub(crate) enum ArgWriteback {
    /// `local = *reference`: a rebindable local whose slot the callee wrote.
    Rebind { local: Local, reference: Local },
    /// `base[index] = *reference`: a narrow sequence element.
    Element {
        base: Local,
        index: Local,
        reference: Local,
    },
}

impl Builder<'_> {
    /// The value `local` refers to, read into a local of its own, when
    /// `local` holds a `&mut` reference; `local` itself otherwise. A shared
    /// reference is represented by the value it names, so it renders as is.
    fn deref_for_rendering(&mut self, local: Local, span: Span) -> Local {
        let gossamer_types::TyKind::Ref {
            inner,
            mutability: gossamer_types::Mutbl::Mut,
        } = self.tcx.kind_of(self.locals[local.0 as usize].ty)
        else {
            return local;
        };
        let inner = *inner;
        let value = self.fresh(inner);
        self.emit_assign(
            Place::local(value),
            Rvalue::Use(Operand::Copy(Place {
                local,
                projection: vec![crate::ir::Projection::Deref],
            })),
            span,
        );
        value
    }

    /// Whether the callee's parameter `idx` only reads its argument and lets
    /// nothing keep it past the call: a shared `[T]` view by its type, a
    /// by-value sequence by the callee's own analysis.
    fn param_reads_only(
        &self,
        param_tys: Option<&[Ty]>,
        reads_only: Option<&[bool]>,
        idx: usize,
    ) -> bool {
        let Some(ty) = param_tys.and_then(|tys| tys.get(idx)) else {
            return false;
        };
        match self.tcx.kind_of(*ty) {
            TyKind::Ref {
                mutability: gossamer_types::Mutbl::Not,
                inner,
            } => matches!(self.tcx.kind_of(*inner), TyKind::Slice(_) | TyKind::Vec(_)),
            TyKind::Slice(_) | TyKind::Vec(_) => {
                reads_only.and_then(|flags| flags.get(idx).copied()) == Some(true)
            }
            _ => false,
        }
    }

    /// Makes `local`, when a call just answered it as a copy of a string's
    /// bytes, a view of those bytes instead. The caller holds it only as an
    /// argument to a parameter the callee reads and does not keep, and a
    /// string never changes, so the view and the copy read the same bytes.
    fn view_string_bytes_result(&mut self, local: Local) {
        for block in self.blocks.iter_mut().rev() {
            if let Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                destination,
                ..
            } = &mut block.terminator
                && destination.local == local
                && destination.projection.is_empty()
            {
                if name == "gos_rt_str_as_bytes" {
                    *name = "gos_rt_str_as_bytes_view".to_string();
                }
                return;
            }
        }
    }

    /// A by-value `seq[lo..hi]` argument the callee only reads, lowered as a
    /// window over `seq` instead of a copy of the range. The callee neither
    /// writes the parameter nor lets it outlive the call, and no other
    /// argument carries a callable that could reach `seq` while it runs, so
    /// the window and the copy read the same elements.
    fn lower_read_only_window_arg(
        &mut self,
        args: &[HirExpr],
        idx: usize,
        shareable: Option<&[bool]>,
        param_tys: Option<&[Ty]>,
        span: Span,
    ) -> Option<Local> {
        use gossamer_types::TyKind;
        let arg = &args[idx];
        let HirExprKind::Index { base, index } = &arg.kind else {
            return None;
        };
        if !matches!(index.kind, HirExprKind::Range { .. }) {
            return None;
        }
        // A shared `[T]` view parameter is read-only and cannot outlive the
        // call; a by-value sequence parameter qualifies when the callee only
        // reads it.
        let reads_only = match self.tcx.kind_of(*param_tys?.get(idx)?) {
            TyKind::Ref {
                mutability: gossamer_types::Mutbl::Not,
                inner,
            } => matches!(self.tcx.kind_of(*inner), TyKind::Slice(_) | TyKind::Vec(_)),
            TyKind::Slice(_) | TyKind::Vec(_) => {
                shareable.and_then(|flags| flags.get(idx).copied()) == Some(true)
            }
            _ => false,
        };
        if !reads_only {
            return None;
        }
        let other_reaches_code = args
            .iter()
            .enumerate()
            .any(|(other, a)| other != idx && ty_carries_callable(self.tcx, a.ty, 0));
        if other_reaches_code {
            return None;
        }
        self.lower_mutable_window(base, index, span)
    }
}

/// Whether a value of `ty` can hold a callable, whose body could reach the
/// caller's sequences while a call runs.
fn ty_carries_callable(tcx: &gossamer_types::TyCtxt, ty: Ty, depth: u8) -> bool {
    use gossamer_types::TyKind;
    if depth > 8 {
        return true;
    }
    match tcx.kind_of(ty) {
        TyKind::FnPtr(_)
        | TyKind::FnTrait(_)
        | TyKind::FnDef { .. }
        | TyKind::Closure { .. }
        | TyKind::Param { .. }
        | TyKind::Var(_)
        | TyKind::Dyn(_) => true,
        TyKind::Ref { inner, .. }
        | TyKind::Vec(inner)
        | TyKind::Slice(inner)
        | TyKind::Array { elem: inner, .. }
        | TyKind::Iterator(inner) => ty_carries_callable(tcx, *inner, depth + 1),
        TyKind::Tuple(parts) => parts
            .iter()
            .any(|p| ty_carries_callable(tcx, *p, depth + 1)),
        TyKind::HashMap { key, value, .. } => {
            ty_carries_callable(tcx, *key, depth + 1) || ty_carries_callable(tcx, *value, depth + 1)
        }
        TyKind::Adt { .. } | TyKind::Alias { .. } | TyKind::Nominal { .. } => true,
        _ => false,
    }
}

/// Whether `expr` makes a value nothing else holds: a literal, a tuple or
/// array built here, a call's answer, a closure, or arithmetic. Any other
/// expression - a place, a block, an `if` or `match` arm, a method that
/// answers a stored value (`m.get(k).unwrap()`) - may answer the caller's own
/// storage, which a parameter the callee writes must not reach.
fn is_fresh_value(expr: &HirExpr) -> bool {
    match &expr.kind {
        HirExprKind::Literal(_)
        | HirExprKind::Tuple(_)
        | HirExprKind::Array(_)
        | HirExprKind::Call { .. }
        | HirExprKind::Closure { .. }
        | HirExprKind::LiftedClosure { .. }
        | HirExprKind::Binary { .. }
        | HirExprKind::Range { .. } => true,
        HirExprKind::Cast { value, .. } => is_fresh_value(value),
        _ => false,
    }
}
