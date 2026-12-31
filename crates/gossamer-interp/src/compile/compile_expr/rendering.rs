//! Compiling calls that render values: `join`, and types with a user `Display` or `Debug`.

use super::*;

impl<'tcx> FnBuilder<'tcx> {
    /// The single `Type::method` key matching bare `method`, when exactly
    /// one `impl` in the program declares it. Two or more is genuinely
    /// ambiguous without the receiver's type, so the caller keeps the
    /// by-name dispatch.
    /// `xs.join(sep)` where an element, or a value inside one, supplies its own
    /// rendering: the elements travel to the runtime marked with the functions
    /// that render them.
    pub(super) fn try_compile_rendered_join(
        &mut self,
        receiver: &HirExpr,
        separator: &HirExpr,
    ) -> RuntimeResult<Option<Reg>> {
        let seq_ty = self.unwrap_ref(self.static_ty(receiver));
        let Some(TyKind::Vec(elem) | TyKind::Slice(elem) | TyKind::Array { elem, .. }) =
            self.tcx.kind(seq_ty)
        else {
            return Ok(None);
        };
        if !self.ty_contains_user_rendering(*elem, "to_string") {
            return Ok(None);
        }
        let receiver_reg = self.compile_rendered_copy(receiver, "to_string")?;
        let sep_reg = self.compile_expr(separator)?;
        self.emit_global_call("__join_rendered", &[receiver_reg, sep_reg])
            .map(Some)
    }

    /// The fully qualified `Type::method` a user `impl` supplies to render
    /// values of `ty` on `method`'s channel, or `None` when nothing overrides
    /// the synthesized form. `method` is `to_string` for `Display` (`{}`) and
    /// `fmt` for `Debug` (`{:?}`); the two channels never borrow each other's
    /// method, exactly as `Display` and `Debug` stay distinct traits.
    fn user_rendering_qualified_name(&self, ty: Ty, method: &str) -> Option<String> {
        let mut resolved = ty;
        while let Some(TyKind::Ref { inner, .. }) = self.tcx.kind(resolved) {
            resolved = *inner;
        }
        let type_name = match self.tcx.kind(resolved) {
            Some(TyKind::Adt { def, .. }) => self.tcx.def_name(*def)?.to_string(),
            // A sequence and a map are their own type kinds rather than named
            // Adts, so their source name is the one an `impl` for them
            // registers under - without this an `impl Display for Vec` was
            // compiled and never called.
            Some(TyKind::Vec(_) | TyKind::Slice(_)) => "Vec".to_string(),
            Some(TyKind::HashMap { ordered, .. }) => {
                if *ordered { "BTreeMap" } else { "Map" }.to_string()
            }
            _ => return None,
        };
        let qualified = format!("{type_name}::{method}");
        self.fn_param_tys
            .contains_key(&qualified)
            .then_some(qualified)
    }

    /// Whether a user `impl` supplies `method` for `ty`, so a value of it
    /// renders through that body rather than the synthesized form.
    pub(crate) fn has_user_rendering(&self, ty: Ty, method: &str) -> bool {
        self.user_rendering_qualified_name(ty, method).is_some()
    }

    /// Renders `arg` through its type's own method for this channel when one
    /// exists, so `{}` shows what `impl Display` says and `{:?}` what
    /// `impl Debug` says, rather than the synthesized shape. `Ok(None)` when
    /// nothing overrides.
    pub(super) fn compile_user_rendering(
        &mut self,
        arg: &HirExpr,
        method: &str,
    ) -> RuntimeResult<Option<Reg>> {
        // A type with a rendering method is called directly, except where the
        // method is compiled per instantiation: the marker names that one.
        let static_ty = self.static_ty(arg);
        if self.has_user_rendering(static_ty, method)
            && self.instance_renderer(static_ty, method).is_none()
        {
            let name = Ident {
                name: method.to_string(),
            };
            return self
                .compile_method_call(arg, &name, &[], None, None)
                .map(Some);
        }
        if !self.ty_contains_user_rendering(static_ty, method) {
            return Ok(None);
        }
        let value = self.compile_rendered_copy(arg, method)?;
        self.emit_global_call("__render_display", &[value])
            .map(Some)
    }

    /// The copy of `arg` a renderer reads: every part whose type has a
    /// `method` is marked with the function to call, and the rest is described
    /// by its static type.
    fn compile_rendered_copy(&mut self, arg: &HirExpr, method: &str) -> RuntimeResult<Reg> {
        let ty = self.static_ty(arg);
        let desc = crate::value::method_render_descriptor(self.tcx, ty, &|part| {
            self.instance_renderer(part, method)
                .map(str::to_string)
                .or_else(|| self.user_rendering_qualified_name(part, method))
        });
        let src = self.compile_expr(arg)?;
        let Some(desc) = desc else {
            return Ok(src);
        };
        let dst = self.alloc_reg();
        let desc_idx = self.const_idx(
            ConstKey::String(desc.clone()),
            Value::String(desc.as_str().into()),
        );
        self.emit(Op::UintLeaves { dst, src, desc_idx });
        Ok(dst)
    }

    /// The chunk that renders `ty` through `method`, when that method is
    /// compiled per instantiation.
    fn instance_renderer(&self, ty: Ty, method: &str) -> Option<&'tcx str> {
        self.dispatch?.renderer(self.unwrap_ref(ty), method)
    }

    /// Whether `ty`, or a type nested inside it, supplies its own rendering
    /// for this channel.
    /// The walk follows type arguments, never a struct's fields, so it ends
    /// where the written type does.
    fn ty_contains_user_rendering(&self, ty: Ty, method: &str) -> bool {
        self.has_user_rendering(ty, method)
            || crate::compile::type_parts(self.tcx, self.unwrap_ref(ty))
                .into_iter()
                .any(|part| self.ty_contains_user_rendering(part, method))
    }

    /// The single `Type::method` key matching bare `method`, when exactly
    /// one `impl` in the program declares it. Two or more is genuinely
    /// ambiguous without the receiver's type, so the caller keeps the
    /// by-name dispatch.
    pub(super) fn sole_impl_method(&self, method: &str) -> Option<String> {
        let suffix = format!("::{method}");
        let mut found: Option<&String> = None;
        for key in self.fn_param_tys.keys() {
            if !key.ends_with(&suffix) {
                continue;
            }
            // Only a method answers a method call. A module's free function
            // is filed under `module::name` too, and binding one here would
            // hand `value.name(..)` to a function that never took a receiver.
            if !self.impl_methods.contains(key.as_str()) {
                continue;
            }
            // `mod::Type::method` and `Type::method` name one method.
            if found.is_some_and(|prev| !prev.ends_with(key.as_str()) && !key.ends_with(prev)) {
                return None;
            }
            if found.is_none_or(|prev| key.len() < prev.len()) {
                found = Some(key);
            }
        }
        found.cloned()
    }

    pub(super) fn callee_param_tys(&self, callee: &HirExpr) -> Option<Vec<Ty>> {
        let HirExprKind::Path { segments, .. } = &callee.kind else {
            return None;
        };
        // A call through a function-typed local is indirect: the value the
        // binding holds decides the parameters, and a global that happens to
        // share the binding's name says nothing about them. Reading that
        // global's types here lowers the argument for a parameter the callee
        // does not have - a `&mut` one wraps it in a cell, and the callback
        // then receives a reference where it declared a value.
        if segments.len() == 1 && self.lookup_local(&segments[0].name).is_some() {
            return None;
        }
        let key = segments
            .iter()
            .map(|seg| seg.name.as_str())
            .collect::<Vec<_>>()
            .join("::");
        self.fn_param_tys.get(&key).cloned()
    }
}
