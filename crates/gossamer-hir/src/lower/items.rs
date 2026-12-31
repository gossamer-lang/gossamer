//! Lowering items: functions, structs, enums, impls, and traits.

use gossamer_ast::{
    EnumDecl, Expr as AstExpr, FnDecl as AstFnDecl, FnParam as AstFnParam, Ident, ImplDecl,
    ImplItem, Item as AstItem, ItemKind as AstItemKind, Mutability, Pattern as AstPat, StructDecl,
    TraitDecl, TraitItem,
};
use gossamer_lex::Span;
use gossamer_resolve::Resolution;
use gossamer_types::InlineRequest;

use crate::tree::{
    FnOrigin, HirAdt, HirAdtKind, HirBlock, HirBody, HirConst, HirExpr, HirExprKind, HirFn,
    HirImpl, HirItem, HirItemKind, HirLiteral, HirParam, HirPat, HirPatKind, HirStatic, HirStmt,
    HirStmtKind, HirTrait,
};

use super::{Lowerer, qualified_item_name};

impl Lowerer<'_> {
    /// The name a standard handle type at `node` (`fs::File`) is registered
    /// under, when the type written there is one.
    fn std_handle_owner(&self, node: gossamer_ast::NodeId) -> Option<Ident> {
        let gossamer_types::TyKind::Adt { def, .. } = self.tcx.kind(self.table.get(node)?)? else {
            return None;
        };
        if def.local < u32::MAX - gossamer_types::HANDLE_SENTINEL_SPAN {
            return None;
        }
        self.tcx.def_name(*def).map(Ident::new)
    }

    pub(super) fn lower_item(&mut self, item: &AstItem, module_path: &[String]) -> Option<HirItem> {
        self.current_module = module_path.to_vec();
        let def = self.resolutions.definition_of(item.id);
        let kind = match &item.kind {
            AstItemKind::Fn(decl) => HirItemKind::Fn(self.lower_fn(decl, item.span)),
            AstItemKind::Const(decl) => HirItemKind::Const(HirConst {
                name: decl.name.clone(),
                ty: self.ty_of(decl.value.id),
                value: self.lower_expr(&decl.value),
            }),
            AstItemKind::Static(decl) => HirItemKind::Static(HirStatic {
                name: decl.name.clone(),
                // The declared type is what the cell holds; an initializer
                // that names no element type (`Map::new()`, `#[]`) would
                // otherwise leave the static's own type an inference var.
                ty: self.declared_or_init_ty(decl.ty.id, decl.value.id),
                mutable: matches!(decl.mutability, Mutability::Mutable),
                value: self.lower_expr(&decl.value),
                foreign: item
                    .attrs
                    .has_word(gossamer_ast::FOREIGN_STATIC_ATTR)
                    .then(|| {
                        (
                            item.attrs
                                .link_name()
                                .unwrap_or_else(|| decl.name.name.clone()),
                            item.attrs.link_libraries().unwrap_or_default(),
                        )
                    }),
            }),
            // An ADT declared inside a module carries its qualified name as
            // its identity, matching what the type checker registers. Every
            // name-keyed table below here - the MIR struct/variant tables,
            // `{:?}` dispatch, the native constructor registry - reads that
            // name, so two modules may declare the same one.
            AstItemKind::Struct(decl) => {
                let mut adt = self.lower_struct(decl, &item.attrs);
                adt.name = Ident::new(qualified_item_name(module_path, &adt.name.name));
                HirItemKind::Adt(adt)
            }
            AstItemKind::Enum(decl) => {
                let mut adt = self.lower_enum(decl, &item.attrs);
                adt.name = Ident::new(qualified_item_name(module_path, &adt.name.name));
                HirItemKind::Adt(adt)
            }
            AstItemKind::Impl(decl) => HirItemKind::Impl(self.lower_impl(decl, item.span)),
            AstItemKind::Trait(decl) => HirItemKind::Trait(self.lower_trait(decl, item.span)),
            AstItemKind::TypeAlias(_) | AstItemKind::Mod(_) | AstItemKind::AttrItem(_) => {
                return None;
            }
        };
        Some(HirItem {
            id: self.fresh(),
            span: item.span,
            def,
            module_path: module_path.to_vec(),
            kind,
        })
    }

    fn lower_fn(&mut self, decl: &AstFnDecl, span: Span) -> HirFn {
        self.lower_fn_with_self(decl, span, None, None)
    }

    /// Records `name` when it is a function that calls a hand-written `cmp` or
    /// `eq`.
    fn note_written_order(&mut self, name: &str) {
        if name.starts_with(gossamer_ast::USER_COMPARATOR_PREFIX)
            || name.starts_with(gossamer_ast::USER_EQUALITY_PREFIX)
        {
            self.tcx.register_written_order(name);
        }
    }

    /// Lowers an impl-method body with the impl's `Self` type
    /// applied to the `self` receiver. Lets MIR field-access
    /// lowering find the struct name on `self.field` reads
    /// without falling through to the unsupported placeholder.
    fn lower_fn_with_self(
        &mut self,
        decl: &AstFnDecl,
        span: Span,
        self_ty: Option<gossamer_types::Ty>,
        impl_generics: Option<&gossamer_ast::Generics>,
    ) -> HirFn {
        self.note_written_order(&decl.name.name);
        let mut params = Vec::new();
        let mut has_self = false;
        // Destructuring `let`s injected at body entry for non-trivial param
        // patterns (`(a, b)`, `Pt(a, b)`, `P { x, y }`): MIR binds only one
        // name per parameter, so the param takes a fresh binding and the
        // pattern is bound by a `let` reusing the let-destructuring path.
        let mut param_destructures: Vec<HirStmt> = Vec::new();
        for param in &decl.params {
            match param {
                AstFnParam::Receiver(kind) => {
                    has_self = true;
                    let id = self.fresh();
                    let base = self_ty.unwrap_or_else(|| self.error_ty());
                    // For `&self` / `&mut self`, type `self` as a
                    // Ref so the codegen lowers field access
                    // (`self.x`) and field assignment (`self.x =
                    // y`) through the pointer - matching how
                    // free-function `&mut Type` parameters already
                    // work. Owned `self` keeps the value type.
                    let ty = match kind {
                        gossamer_ast::Receiver::Owned => base,
                        gossamer_ast::Receiver::RefShared => {
                            self.tcx.intern(gossamer_types::TyKind::Ref {
                                mutability: gossamer_types::Mutbl::Not,
                                inner: base,
                            })
                        }
                        gossamer_ast::Receiver::RefMut => {
                            self.tcx.intern(gossamer_types::TyKind::Ref {
                                mutability: gossamer_types::Mutbl::Mut,
                                inner: base,
                            })
                        }
                    };
                    params.push(HirParam {
                        pattern: HirPat {
                            id,
                            span,
                            ty,
                            kind: HirPatKind::Binding {
                                name: Ident::new("self"),
                                mutable: matches!(kind, gossamer_ast::Receiver::RefMut),
                            },
                        },
                        ty,
                        is_comptime: false,
                    });
                }
                AstFnParam::Typed {
                    pattern,
                    ty: ast_ty,
                    is_comptime,
                    ..
                } => {
                    let ty = self.ty_of(ast_ty.id);
                    let p = self.lower_typed_param(
                        pattern,
                        ty,
                        *is_comptime,
                        params.len(),
                        span,
                        &mut param_destructures,
                    );
                    params.push(p);
                }
            }
        }
        params.extend(self.const_generic_params(impl_generics, decl, span));
        let generic_names = generic_param_names(impl_generics, &decl.generics);
        let saved_generic_names = std::mem::replace(&mut self.current_generic_names, generic_names);
        let ret = decl.ret.as_ref().map(|ty| self.ty_of(ty.id));
        let saved_ret = self
            .current_fn_ret_ty
            .replace(ret.unwrap_or_else(|| self.tcx.unit()));
        let body = decl.body.as_ref().map(|body| {
            let mut block = self.lower_expr_as_block(body);
            if !param_destructures.is_empty() {
                let mut stmts = std::mem::take(&mut param_destructures);
                stmts.append(&mut block.stmts);
                block.stmts = stmts;
            }
            let reads = self.const_params_read_from_self(self_ty, decl, span);
            if !reads.is_empty() {
                block.stmts.splice(0..0, reads);
            }
            self.discard_undeclared_tail(&decl.name.name, ret, &mut block);
            HirBody { block }
        });
        self.current_fn_ret_ty = saved_ret;
        self.current_generic_names = saved_generic_names;
        if let Some(request) = inline_request(&decl.attrs) {
            self.tcx.register_inline_request(decl.span, request);
        }
        HirFn {
            name: decl.name.clone(),
            params,
            ret,
            body,
            is_unsafe: decl.is_unsafe,
            is_comptime: decl.is_comptime,
            has_self,
            origin: FnOrigin::of(decl),
            foreign_link: decl.attrs.link_libraries(),
            foreign_symbol: decl.attrs.link_name(),
            export_symbol: decl.attrs.export_symbol(&decl.name.name),
            span: decl.span,
        }
    }

    /// The trailing parameters a function's const generic parameters arrive
    /// as. A const generic parameter is a value the body reads, so each is a
    /// parameter of its own name, in declaration order (the impl's first),
    /// which is the order a call hands the values over in. The checker decides
    /// which of an `impl` block's parameters a method takes this way
    /// ([`gossamer_types::MethodConstParam`]).
    fn const_generic_params(
        &mut self,
        impl_generics: Option<&gossamer_ast::Generics>,
        decl: &gossamer_ast::FnDecl,
        span: Span,
    ) -> Vec<HirParam> {
        let taken = |name: &str| {
            decl.body.as_deref().is_some_and(|body| {
                self.table
                    .method_const_params(body.id)
                    .iter()
                    .any(|param| param.name == name && param.length_of.is_none())
            })
        };
        let declared: Vec<(Ident, gossamer_ast::NodeId)> = impl_generics
            .into_iter()
            .flat_map(|generics| generics.params.iter())
            .filter(|param| {
                matches!(param, gossamer_ast::GenericParam::Const { name, .. }
                    if taken(&name.name))
            })
            .chain(
                decl.generics
                    .params
                    .iter()
                    .filter(|_| !self.compares_two_values_alone(decl)),
            )
            .filter_map(|param| match param {
                gossamer_ast::GenericParam::Const { name, ty, .. } => Some((name.clone(), ty.id)),
                _ => None,
            })
            .collect();
        declared
            .into_iter()
            .map(|(name, ty)| {
                let ty = self.ty_of(ty);
                HirParam {
                    pattern: self.binding_pattern(name, ty, span),
                    ty,
                    is_comptime: false,
                }
            })
            .collect()
    }

    /// Whether `decl` is a generated comparison whose method takes no const
    /// parameter, so the runtime can call it with the two values alone.
    fn compares_two_values_alone(&self, decl: &gossamer_ast::FnDecl) -> bool {
        struct Passes<'a>(&'a gossamer_types::TypeTable, bool);
        impl gossamer_ast::visitor::Visitor for Passes<'_> {
            fn visit_expr(&mut self, expr: &AstExpr) {
                self.1 |= self.0.const_generic_args(expr.id).is_some();
                gossamer_ast::visitor::walk_expr(self, expr);
            }
        }
        let name = decl.name.name.as_str();
        let compares = [
            gossamer_ast::USER_COMPARATOR_PREFIX,
            gossamer_ast::STRUCTURAL_COMPARATOR_PREFIX,
            gossamer_ast::USER_EQUALITY_PREFIX,
        ];
        if !compares.iter().any(|prefix| name.starts_with(prefix)) {
            return false;
        }
        let mut passes = Passes(self.table, false);
        if let Some(body) = decl.body.as_deref() {
            gossamer_ast::visitor::Visitor::visit_expr(&mut passes, body);
        }
        !passes.1
    }

    fn binding_pattern(&mut self, name: Ident, ty: gossamer_types::Ty, span: Span) -> HirPat {
        HirPat {
            id: self.fresh(),
            span,
            ty,
            kind: HirPatKind::Binding {
                name,
                mutable: false,
            },
        }
    }

    /// The bindings that read, as a method starts, each const parameter of its
    /// `impl` block that is the length of an array `self` holds.
    fn const_params_read_from_self(
        &mut self,
        self_ty: Option<gossamer_types::Ty>,
        decl: &gossamer_ast::FnDecl,
        span: Span,
    ) -> Vec<HirStmt> {
        let (Some(self_ty), Some(body)) = (self_ty, decl.body.as_deref()) else {
            return Vec::new();
        };
        let params = self.table.method_const_params(body.id).to_vec();
        let mut out = Vec::new();
        for param in params {
            let Some(array) = param.length_of else {
                continue;
            };
            let node = |lowerer: &mut Self, ty, kind| HirExpr {
                id: lowerer.fresh(),
                span,
                ty,
                kind,
            };
            let receiver = HirExprKind::Path {
                segments: vec![Ident::new("self")],
                def: None,
            };
            let receiver = node(self, self_ty, receiver);
            let field = HirExprKind::Field {
                receiver: Box::new(receiver),
                name: Ident::new(&array.field),
            };
            let mut value = node(self, array.ty, field);
            let i64_ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
            for _ in 0..array.depth {
                let gossamer_types::TyKind::Array { elem, .. } = self.tcx.kind_of(value.ty) else {
                    break;
                };
                let elem = *elem;
                let zero = HirExprKind::Literal(HirLiteral::Int("0".to_string()));
                let zero = node(self, i64_ty, zero);
                let row = HirExprKind::Index {
                    base: Box::new(value),
                    index: Box::new(zero),
                };
                value = node(self, elem, row);
            }
            let length = HirExprKind::MethodCall {
                receiver: Box::new(value),
                name: Ident::new("len"),
                args: Vec::new(),
                owner: None,
                bound_trait: None,
            };
            let length = node(self, i64_ty, length);
            let length = HirExprKind::Cast {
                value: Box::new(length),
                ty: param.ty,
            };
            let length = node(self, param.ty, length);
            let pattern = self.binding_pattern(Ident::new(&param.name), param.ty, span);
            out.push(HirStmt {
                id: self.fresh(),
                span,
                kind: HirStmtKind::Let {
                    pattern,
                    ty: param.ty,
                    init: Some(length),
                },
            });
        }
        out
    }

    /// Demotes a value-producing tail to a statement when the signature
    /// answers a unit - written `-> ()` or left off. The value is computed
    /// for its effects and dropped, so every tier agrees with the signature
    /// the caller reads; the checker reports the undeclared spelling as a
    /// lint.
    ///
    /// A wrapper the REPL synthesized around an expression (`__irepl_*`: the
    /// per-input entry point, the binding-type probe) answers that expression
    /// by construction, and its caller reads the value back rather than the
    /// signature. Every other function, the standard library's synthesized
    /// ones included, drops the value its signature does not answer. A tail
    /// that already answers a unit has no value to discard and keeps its
    /// place.
    fn discard_undeclared_tail(
        &mut self,
        name: &str,
        ret: Option<gossamer_types::Ty>,
        block: &mut HirBlock,
    ) {
        if name.starts_with("__irepl_") {
            return;
        }
        let answers_unit =
            ret.is_none_or(|ty| matches!(self.tcx.kind(ty), Some(gossamer_types::TyKind::Unit)));
        let tail_holds_value = block.tail.as_ref().is_some_and(|tail| {
            !matches!(self.tcx.kind(tail.ty), Some(gossamer_types::TyKind::Unit))
        });
        if !answers_unit || !tail_holds_value {
            return;
        }
        let Some(tail) = block.tail.take() else {
            return;
        };
        block.ty = self.unit();
        block.stmts.push(HirStmt {
            id: self.fresh(),
            span: tail.span,
            kind: HirStmtKind::Expr {
                expr: *tail,
                has_semi: true,
            },
        });
    }

    /// Lowers one typed parameter. A non-trivial pattern (`(a, b)`,
    /// `Pt(a, b)`, `P { x, y }`) is bound to a fresh `__paramN` local and
    /// destructured by a `let` appended to `destructures` for injection at
    /// body entry, since MIR binds only a single name per parameter.
    fn lower_typed_param(
        &mut self,
        pattern: &AstPat,
        ty: gossamer_types::Ty,
        is_comptime: bool,
        index: usize,
        span: Span,
        destructures: &mut Vec<HirStmt>,
    ) -> HirParam {
        let lowered = self.lower_pat_with_ty(pattern, ty);
        let pattern = if matches!(
            lowered.kind,
            HirPatKind::Binding { .. } | HirPatKind::Wildcard
        ) {
            lowered
        } else {
            let name = format!("__param{index}");
            destructures.push(HirStmt {
                id: self.fresh(),
                span,
                kind: HirStmtKind::Let {
                    pattern: lowered,
                    ty,
                    init: Some(HirExpr {
                        id: self.fresh(),
                        span,
                        ty,
                        kind: HirExprKind::Path {
                            segments: vec![Ident::new(name.clone())],
                            def: None,
                        },
                    }),
                },
            });
            HirPat {
                id: self.fresh(),
                span,
                ty,
                kind: HirPatKind::Binding {
                    name: Ident::new(name),
                    mutable: false,
                },
            }
        };
        HirParam {
            pattern,
            ty,
            is_comptime,
        }
    }

    fn lower_struct(&mut self, decl: &StructDecl, attrs: &gossamer_ast::Attrs) -> HirAdt {
        let ty = self.error_ty();
        let fields = match &decl.body {
            gossamer_ast::StructBody::Named(named) => {
                named.iter().map(|f| f.name.clone()).collect()
            }
            // Tuple-struct fields are modelled as positional names "0".."N-1"
            // so construction and `.N` access reuse the named-field path.
            gossamer_ast::StructBody::Tuple(tup) => (0..tup.len())
                .map(|i| gossamer_ast::Ident::new(i.to_string()))
                .collect(),
            gossamer_ast::StructBody::Unit => Vec::new(),
        };
        let container = gossamer_ast::serde_attrs::SerdeContainer::of(attrs);
        let serde = crate::serde::HirSerde {
            fields: match &decl.body {
                gossamer_ast::StructBody::Named(named) => named
                    .iter()
                    .map(|f| {
                        crate::serde::HirSerdeField::of(
                            &f.attrs,
                            &f.name.name,
                            container.rename_all,
                            f.default.as_ref().map(|_| {
                                gossamer_ast::field_default_fn_name(
                                    &decl.name.name,
                                    None,
                                    &f.name.name,
                                )
                            }),
                        )
                    })
                    .collect(),
                _ => Vec::new(),
            },
            variants: Vec::new(),
            tag: None,
        };
        HirAdt {
            name: decl.name.clone(),
            kind: HirAdtKind::Struct(fields),
            self_ty: ty,
            repr: gossamer_ast::EnumRepr::default(),
            serde,
        }
    }

    fn lower_enum(&mut self, decl: &EnumDecl, attrs: &gossamer_ast::Attrs) -> HirAdt {
        let container = gossamer_ast::serde_attrs::SerdeContainer::of(attrs);
        let serde = crate::serde::HirSerde {
            fields: Vec::new(),
            variants: decl
                .variants
                .iter()
                .map(|variant| crate::serde::HirSerdeVariant {
                    key: gossamer_ast::serde_attrs::variant_key(
                        &variant.attrs,
                        &variant.name.name,
                        container.rename_all,
                    ),
                    fields: match &variant.body {
                        gossamer_ast::StructBody::Named(fields) => fields
                            .iter()
                            .map(|f| {
                                crate::serde::HirSerdeField::of(
                                    &f.attrs,
                                    &f.name.name,
                                    None,
                                    f.default.as_ref().map(|_| {
                                        gossamer_ast::field_default_fn_name(
                                            &decl.name.name,
                                            Some(&variant.name.name),
                                            &f.name.name,
                                        )
                                    }),
                                )
                            })
                            .collect(),
                        _ => Vec::new(),
                    },
                })
                .collect(),
            tag: container.tag,
        };
        let variants = decl
            .variants
            .iter()
            .map(|variant| {
                let (struct_fields, struct_field_tys) = match &variant.body {
                    gossamer_ast::StructBody::Named(fields) => {
                        let names: Vec<_> = fields.iter().map(|f| f.name.clone()).collect();
                        let tys: Vec<_> = fields.iter().map(|f| self.ty_of(f.ty.id)).collect();
                        (Some(names), Some(tys))
                    }
                    gossamer_ast::StructBody::Tuple(fields) => {
                        // Store positional field types so MIR lowering can assign
                        // the correct type (e.g. f64) to tuple-variant bindings
                        // instead of always using i64.
                        let tys: Vec<_> = fields.iter().map(|f| self.ty_of(f.ty.id)).collect();
                        (None, Some(tys))
                    }
                    gossamer_ast::StructBody::Unit => (None, None),
                };
                crate::tree::HirEnumVariant {
                    name: variant.name.clone(),
                    struct_fields,
                    struct_field_tys,
                }
            })
            .collect();
        let ty = self.error_ty();
        HirAdt {
            name: decl.name.clone(),
            kind: HirAdtKind::Enum(variants),
            self_ty: ty,
            repr: decl.repr,
            serde,
        }
    }

    fn lower_impl(&mut self, decl: &ImplDecl, span: Span) -> HirImpl {
        let self_ty = self.ty_of(decl.self_ty.id);
        // An impl block's self type identifies the type it extends, so it
        // carries the same qualified identity the declaration registered -
        // otherwise two modules' `impl Point` would emit one symbol each
        // under the same name.
        // Read before lowering normalizes it: a `newtype` over a built-in is a
        // type of its own, not its representation.
        let builtin_owner = self
            .table
            .get(decl.self_ty.id)
            .and_then(|written| gossamer_types::printer::builtin_impl_owner(self.tcx, written))
            .map(Ident::new);
        let self_name = match &decl.self_ty.kind {
            // A built-in type registers under its one spelling, whatever path
            // the header wrote it with, so every call on it finds the block.
            gossamer_ast::TypeKind::Path(_) if builtin_owner.is_some() => builtin_owner,
            gossamer_ast::TypeKind::Path(path) => self
                .resolutions
                .get(decl.self_ty.id)
                .and_then(|resolution| match resolution {
                    Resolution::Def { def, .. } => Some(def),
                    Resolution::Import { .. } => self.resolutions.import_def(decl.self_ty.id),
                    _ => None,
                })
                // An alias names the type it stands for, whose identity the
                // methods register under.
                .and_then(|def| {
                    self.alias_targets
                        .get(&def)
                        .map(|target| {
                            target
                                .spelling
                                .iter()
                                .map(|segment| segment.name.as_str())
                                .collect::<Vec<_>>()
                                .join("::")
                        })
                        .or_else(|| self.module_type_names.get(&def).cloned())
                })
                .map(Ident::new)
                // A standard handle registers under its own name, whatever
                // spelling of its module the header wrote (`files::File`).
                .or_else(|| self.std_handle_owner(decl.self_ty.id))
                .or_else(|| {
                    // The written path is already the qualified spelling for
                    // an `impl a::Point`; keep every segment so the methods
                    // register under the type's identity.
                    let segments: Vec<&str> = path
                        .segments
                        .iter()
                        .map(|seg| seg.name.name.as_str())
                        .filter(|seg| !matches!(*seg, "crate" | "self" | "super" | "root"))
                        .collect();
                    (!segments.is_empty()).then(|| Ident::new(segments.join("::")))
                }),
            // A tuple has no path to name it by, so it registers under the
            // spelling every layer shares for one.
            _ => gossamer_types::printer::structural_impl_owner(self.tcx, self_ty).map(Ident::new),
        };
        let trait_name = decl
            .trait_ref
            .as_ref()
            .and_then(|bound| bound.path.segments.last())
            .map(|seg| seg.name.clone());
        let methods = decl
            .items
            .iter()
            .filter_map(|item| match item {
                ImplItem::Fn(fn_decl) => Some(self.lower_fn_with_self(
                    fn_decl,
                    span,
                    Some(self_ty),
                    Some(&decl.generics),
                )),
                // Associated types are already resolved to concrete types
                // in the type table, and every associated constant is a
                // top-level constant by the time lowering runs, so neither
                // needs a body-level HIR node.
                ImplItem::Const { .. } | ImplItem::Type { .. } => None,
            })
            .collect();
        HirImpl {
            self_ty,
            self_name,
            trait_name,
            methods,
        }
    }

    fn lower_trait(&mut self, decl: &TraitDecl, span: Span) -> HirTrait {
        let methods = decl
            .items
            .iter()
            .filter_map(|item| match item {
                TraitItem::Fn(fn_decl) => Some(self.lower_fn(fn_decl, span)),
                // Associated declarations carry no executable code: a
                // projection resolves during type checking and a constant
                // is hoisted to a top-level `const` before lowering.
                TraitItem::Type { .. } | TraitItem::Const { .. } => None,
            })
            .collect();
        HirTrait {
            name: decl.name.clone(),
            methods,
        }
    }
}

/// The names a function's and its `impl` block's generic parameters bring
/// into scope.
fn generic_param_names<C: FromIterator<String>>(
    impl_generics: Option<&gossamer_ast::Generics>,
    own: &gossamer_ast::Generics,
) -> C {
    impl_generics
        .into_iter()
        .chain([own])
        .flat_map(|generics| &generics.params)
        .filter_map(|param| match param {
            gossamer_ast::GenericParam::Type { name, .. }
            | gossamer_ast::GenericParam::Const { name, .. } => Some(name.name.clone()),
            gossamer_ast::GenericParam::Lifetime { .. } => None,
        })
        .collect()
}

/// The request an `#[inline]` attribute among `attrs` makes.
fn inline_request(attrs: &gossamer_ast::Attrs) -> Option<InlineRequest> {
    if attrs.lists_argument("inline", "never") {
        Some(InlineRequest::Never)
    } else if attrs.lists_argument("inline", "always") {
        Some(InlineRequest::Always)
    } else {
        attrs
            .outer
            .iter()
            .any(|attr| attr.is_named("inline"))
            .then_some(InlineRequest::Hint)
    }
}
