//! Values rendered as text whose type decides whether they have one: an
//! `Option` or a `Result` under `{}`, `println(x)`, and `to_string()`, and a
//! generic type with no `fmt` rendered through a type parameter.

use gossamer_ast::{Expr, FnDecl, FnParam, GenericParam, ImplDecl, NodeId};
use gossamer_lex::Span;
use gossamer_resolve::DefId;

use super::{OPTION_DEF_LOCAL, RESULT_DEF_LOCAL, TypeChecker};
use crate::{NotDisplayableClass, Ty, TyKind, TypeError};

/// A generic function, or a method of a generic `impl`, by the type it is
/// declared on and its name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum DisplayOwner {
    Fn(DefId),
    Method(DefId, String),
}

/// Where a call of a method of a generic `impl` reads each of the method's
/// type parameters, in the scope's numbering: the impl's own come from the
/// receiver's type arguments, and the method's own from the argument
/// declared with exactly that parameter as its type.
#[derive(Debug, Clone)]
pub(super) struct MethodParamSources {
    receiver_args: Vec<Option<usize>>,
    call_args: Vec<Option<usize>>,
}

/// How a value is rendered: `{}` or `{:?}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Channel {
    Display,
    Debug,
}

/// A type parameter a generic function renders, by its index, with where and
/// how it is rendered.
pub(super) type RenderedParam = (u32, Span, Channel);

/// A value `{}` or `{:?}` renders, waiting for inference to settle its type.
pub(super) struct Displayed {
    channel: Channel,
    value: NodeId,
    span: Span,
    fix_at: Option<(u32, String)>,
    function: Option<DisplayOwner>,
}

/// One call of a generic function.
pub(super) struct GenericInstance {
    /// The function or method called.
    pub(super) callee: DisplayOwner,
    /// The inference variables its type parameters take at this call.
    pub(super) vars: Vec<Ty>,
    /// The call's span.
    pub(super) span: Span,
    /// The function whose body makes the call.
    pub(super) caller: Option<DisplayOwner>,
}

impl TypeChecker<'_> {
    /// Notes a value `{}` or `{:?}` renders, by its expression.
    /// Compiler-synthesized bodies render what they choose and have no call
    /// site to fix.
    pub(super) fn note_displayed_node(&mut self, value: NodeId, span: Span, channel: Channel) {
        if self.in_synthesized_body() {
            return;
        }
        let fix_at = self.display_placeholders.get(&value).cloned();
        self.deferred_displayed.push(Displayed {
            channel,
            value,
            span,
            fix_at,
            function: self.current_fn_def.clone(),
        });
    }

    fn in_synthesized_body(&self) -> bool {
        self.synthesized_depth > 0
            || self
                .current_fn_name
                .as_deref()
                .is_some_and(|name| name.starts_with("__"))
    }

    /// Reports each `Option` or `Result` `{}` renders: directly, or through a
    /// generic function that renders its type parameter, at the call that
    /// makes the parameter one.
    pub(super) fn check_deferred_displayed(&mut self) {
        let mut reported = std::collections::HashSet::new();
        for displayed in std::mem::take(&mut self.deferred_displayed) {
            let Some(ty) = self.table.get(displayed.value) else {
                continue;
            };
            let resolved = self.infer.resolve(self.tcx, ty);
            match self.tcx.kind(resolved).cloned() {
                Some(TyKind::Param { idx, .. }) => {
                    if let Some(function) = displayed.function.clone() {
                        let params = self.displayed_params.entry(function).or_default();
                        let rendered = (idx.0, displayed.span, displayed.channel);
                        if !params.contains(&rendered) {
                            params.push(rendered);
                        }
                    }
                }
                _ => {
                    if displayed.channel == Channel::Display
                        && self.is_carrier(resolved)
                        && reported.insert((displayed.span.start, displayed.span.end))
                    {
                        let fix_at = displayed
                            .fix_at
                            .filter(|_| !self.payload_overrides_display(resolved, 0));
                        let ty = self.render_public_ty(resolved);
                        self.emit(
                            TypeError::CarrierDisplayed {
                                ty,
                                callee: None,
                                rendered_at: None,
                                fix_at,
                            },
                            displayed.span,
                        );
                    }
                }
            }
        }
        self.check_displayed_instances();
    }

    /// The calls that make a generic function's rendered type parameter an
    /// `Option` or a `Result`, or a generic type with no `fmt`. A call forwarding the parameter of a generic
    /// caller makes that caller render its own parameter, so the walk runs
    /// until no caller gains one.
    fn check_displayed_instances(&mut self) {
        let instances = std::mem::take(&mut self.generic_instances);
        let mut reported = std::collections::HashSet::new();
        loop {
            let mut grew = false;
            for instance in &instances {
                let Some(params) = self.displayed_params.get(&instance.callee).cloned() else {
                    continue;
                };
                for (idx, rendered_at, channel) in params {
                    let Some(var) = instance.vars.get(idx as usize) else {
                        continue;
                    };
                    let resolved = self.infer.resolve(self.tcx, *var);
                    match self.tcx.kind(resolved).cloned() {
                        Some(TyKind::Param { idx: forwarded, .. }) => {
                            if let Some(caller) = instance.caller.clone() {
                                let params = self.displayed_params.entry(caller).or_default();
                                let rendered = (forwarded.0, rendered_at, channel);
                                if !params.contains(&rendered) {
                                    params.push(rendered);
                                    grew = true;
                                }
                            }
                        }
                        _ if channel == Channel::Display
                            && self.is_carrier(resolved)
                            && reported.insert((instance.span.start, instance.span.end)) =>
                        {
                            let ty = self.render_public_ty(resolved);
                            let callee = self.generic_fn_display_name(&instance.callee);
                            self.emit(
                                TypeError::CarrierDisplayed {
                                    ty,
                                    callee: Some(callee),
                                    rendered_at: Some(rendered_at),
                                    fix_at: None,
                                },
                                instance.span,
                            );
                        }
                        _ => {
                            if let Some(ty) = self.generic_without_fmt(resolved, channel)
                                && reported.insert((instance.span.start, instance.span.end))
                            {
                                self.emit(
                                    TypeError::ValueNotDisplayable {
                                        ty,
                                        class: NotDisplayableClass::GenericWithoutDebug,
                                    },
                                    instance.span,
                                );
                            }
                        }
                    }
                }
            }
            if !grew {
                break;
            }
        }
    }

    fn generic_fn_display_name(&self, owner: &DisplayOwner) -> String {
        match owner {
            DisplayOwner::Fn(def) => self
                .fn_def_names
                .get(def)
                .cloned()
                .unwrap_or_else(|| "a generic function".to_string()),
            DisplayOwner::Method(def, method) => match self.tcx.def_name(*def) {
                Some(ty) => format!("{ty}::{method}"),
                None => method.clone(),
            },
        }
    }

    /// Records where a call of `method` in the `impl` `decl` reads each type
    /// parameter, and answers the method as the body's display owner. `None`
    /// for an `impl` on a type the program does not declare.
    pub(super) fn note_method_param_sources(
        &mut self,
        decl: &ImplDecl,
        method: &FnDecl,
    ) -> Option<DisplayOwner> {
        let Some(gossamer_resolve::Resolution::Def { def, .. }) =
            self.resolutions.get(decl.self_ty.id)
        else {
            return None;
        };
        let self_args: Vec<Option<String>> = match &decl.self_ty.kind {
            gossamer_ast::TypeKind::Path(path) => path
                .segments
                .last()
                .map(|segment| {
                    segment
                        .generics
                        .iter()
                        .map(|arg| match arg {
                            gossamer_ast::GenericArg::Type(ty) => single_name(ty),
                            gossamer_ast::GenericArg::Const(_) => None,
                        })
                        .collect()
                })
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        let receiver_args = decl
            .generics
            .params
            .iter()
            .map(|param| match param {
                GenericParam::Type { name, .. } => self_args
                    .iter()
                    .position(|arg| arg.as_deref() == Some(name.name.as_str())),
                _ => None,
            })
            .collect();
        let typed: Vec<Option<String>> = method
            .params
            .iter()
            .filter_map(|param| match param {
                FnParam::Typed { ty, .. } => Some(single_name(ty)),
                FnParam::Receiver(_) => None,
            })
            .collect();
        let call_args = method
            .generics
            .params
            .iter()
            .map(|param| match param {
                GenericParam::Type { name, .. } => typed
                    .iter()
                    .position(|ty| ty.as_deref() == Some(name.name.as_str())),
                _ => None,
            })
            .collect();
        let key = (def, method.name.name.clone());
        self.method_param_sources.insert(
            key.clone(),
            MethodParamSources {
                receiver_args,
                call_args,
            },
        );
        Some(DisplayOwner::Method(key.0, key.1))
    }

    /// Records a call of the generic function `def`, with the variables its
    /// type parameters take at this call.
    pub(super) fn note_fn_instance(&mut self, def: DefId, vars: &[Ty], span: Span) {
        self.generic_instances.push(GenericInstance {
            callee: DisplayOwner::Fn(def),
            vars: vars.to_vec(),
            span,
            caller: self.current_fn_def.clone(),
        });
    }

    /// Records a call of a method of a generic `impl`, with the types its
    /// type parameters take at this call.
    pub(super) fn note_method_instance(
        &mut self,
        receiver: &Expr,
        method: &str,
        args: &[Expr],
        span: Span,
    ) {
        let Some(receiver_ty) = self.table.get(receiver.id) else {
            return;
        };
        let resolved = self.peel_refs(self.infer.resolve(self.tcx, receiver_ty));
        let Some(TyKind::Adt { def, substs }) = self.tcx.kind(resolved).cloned() else {
            return;
        };
        let Some(sources) = self
            .method_param_sources
            .get(&(def, method.to_string()))
            .cloned()
        else {
            return;
        };
        let type_args: Vec<Option<Ty>> = substs
            .as_slice()
            .iter()
            .map(|arg| match arg {
                crate::GenericArg::Type(ty) => Some(*ty),
                _ => None,
            })
            .collect();
        let mut vars = Vec::new();
        for source in &sources.receiver_args {
            let ty = source.and_then(|at| type_args.get(at).copied().flatten());
            vars.push(ty.unwrap_or_else(|| self.tcx.error_ty()));
        }
        for source in &sources.call_args {
            let ty = source
                .and_then(|at| args.get(at))
                .and_then(|arg| self.table.get(arg.id));
            vars.push(ty.unwrap_or_else(|| self.tcx.error_ty()));
        }
        self.generic_instances.push(GenericInstance {
            callee: DisplayOwner::Method(def, method.to_string()),
            vars,
            span,
            caller: self.current_fn_def.clone(),
        });
    }

    fn is_carrier(&self, ty: Ty) -> bool {
        matches!(
            self.tcx.kind(ty),
            Some(TyKind::Adt { def, .. })
                if def.local == OPTION_DEF_LOCAL || def.local == RESULT_DEF_LOCAL
        )
    }

    /// Whether a type inside `ty` renders through an `impl Display` of its
    /// own, which `{:?}` would show as its structure instead.
    fn payload_overrides_display(&self, ty: Ty, depth: u32) -> bool {
        if depth > 16 {
            return false;
        }
        let resolved = self.infer.resolve(self.tcx, ty);
        match self.tcx.kind(resolved).cloned() {
            Some(TyKind::Adt { def, substs }) => {
                self.display_impl_defs.contains(&def)
                    || substs
                        .types()
                        .iter()
                        .any(|inner| self.payload_overrides_display(*inner, depth + 1))
                    || self.tcx.struct_field_tys(def).is_some_and(|fields| {
                        fields
                            .to_vec()
                            .iter()
                            .any(|field| self.payload_overrides_display(*field, depth + 1))
                    })
            }
            Some(TyKind::Vec(inner) | TyKind::Slice(inner) | TyKind::Array { elem: inner, .. }) => {
                self.payload_overrides_display(inner, depth + 1)
            }
            Some(TyKind::Tuple(items)) => items
                .iter()
                .any(|item| self.payload_overrides_display(*item, depth + 1)),
            Some(TyKind::HashMap { key, value, .. }) => {
                self.payload_overrides_display(key, depth + 1)
                    || self.payload_overrides_display(value, depth + 1)
            }
            _ => false,
        }
    }
}

/// The name a type written as one bare segment with no arguments names.
fn single_name(ty: &gossamer_ast::Type) -> Option<String> {
    match &ty.kind {
        gossamer_ast::TypeKind::Path(path) => match path.segments.as_slice() {
            [segment] if segment.generics.is_empty() => Some(segment.name.name.clone()),
            _ => None,
        },
        _ => None,
    }
}
