//! `websocket::upgrade(request, handler)` with a handler value whose
//! `handle(&self, ws)` method serves the connection, rewritten so that every
//! tier receives a closure. The connection outlives the request that
//! upgraded it, so the handler is held by the closure's environment, which
//! is shared like any captured value, rather than by the request's frame.

use gossamer_ast::Ident;
use gossamer_types::{FnSig, TyKind};

use crate::tree::{HirExpr, HirExprKind, HirParam, HirPat, HirPatKind};

use super::Lowerer;

impl Lowerer<'_> {
    /// The rewrite of a lowered call to `websocket::upgrade` whose handler is
    /// a struct or other value with a `handle` method, or `None` for any other
    /// call. A callable handler already is the closure the tiers take.
    pub(super) fn desugar_websocket_upgrade(
        &mut self,
        callee: &HirExpr,
        args: &mut Vec<HirExpr>,
        result_ty: gossamer_types::Ty,
    ) -> Option<HirExprKind> {
        let HirExprKind::Path {
            segments,
            def: None,
        } = &callee.kind
        else {
            return None;
        };
        let names: Vec<&str> = segments.iter().map(|s| s.name.as_str()).collect();
        if !matches!(
            names.as_slice(),
            ["websocket", "upgrade"]
                | ["http", "websocket", "upgrade"]
                | ["std", "http", "websocket", "upgrade"]
        ) || args.len() != 2
        {
            return None;
        }
        if matches!(
            self.tcx.kind(args[1].ty),
            Some(
                TyKind::FnTrait(_)
                    | TyKind::FnPtr(_)
                    | TyKind::FnDef { .. }
                    | TyKind::Closure { .. }
            )
        ) {
            return None;
        }
        let handler = args.remove(1);
        let request = args.remove(0);
        let span = callee.span;
        let (handler_ty, request_ty) = (handler.ty, request.ty);
        let unit = self.tcx.unit();
        // The connection crosses as the handle word every tier passes a
        // `websocket::Conn` in; the closure lifter settles an untyped
        // parameter to that word.
        let conn_ty = self.tcx.error_ty();
        let serve = HirExpr {
            id: self.fresh(),
            span,
            ty: unit,
            kind: HirExprKind::MethodCall {
                receiver: Box::new(self.entry_path(span, "__gos_ws_handler", handler_ty)),
                name: Ident::new("handle"),
                args: vec![self.entry_path(span, "__gos_ws_conn", conn_ty)],
                owner: None,
                bound_trait: None,
            },
        };
        let conn_param = HirParam {
            pattern: HirPat {
                id: self.fresh(),
                span,
                ty: conn_ty,
                kind: HirPatKind::Binding {
                    name: Ident::new("__gos_ws_conn"),
                    mutable: false,
                },
            },
            ty: conn_ty,
            is_comptime: false,
        };
        let closure_ty = self.tcx.intern(TyKind::FnTrait(FnSig {
            inputs: vec![conn_ty],
            output: unit,
        }));
        let closure = HirExpr {
            id: self.fresh(),
            span,
            ty: closure_ty,
            kind: HirExprKind::Closure {
                params: vec![conn_param],
                ret: Some(unit),
                body: Box::new(serve),
            },
        };
        let call = HirExpr {
            id: self.fresh(),
            span,
            ty: result_ty,
            kind: HirExprKind::Call {
                callee: Box::new(callee.clone()),
                args: vec![
                    self.entry_path(span, "__gos_ws_request", request_ty),
                    closure,
                ],
            },
        };
        let inner = self.bind_once(handler, "__gos_ws_handler", call);
        Some(self.bind_once(request, "__gos_ws_request", inner).kind)
    }
}
