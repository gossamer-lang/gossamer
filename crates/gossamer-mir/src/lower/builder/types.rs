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
    pub(crate) fn new(
        name: String,
        span: Span,
        tcx: &'a mut TyCtxt,
        structs: &'a HashMap<String, Vec<String>>,
        struct_defs: &'a HashMap<gossamer_resolve::DefId, String>,
        enums: &'a EnumIndex,
        impl_methods: &'a HashMap<String, Option<Ty>>,
        impl_method_receivers: &'a HashMap<String, Ty>,
        impl_method_inputs: &'a HashMap<String, Vec<Ty>>,
        fn_ret_names: &'a HashMap<String, Ty>,
        fn_returns: &'a HashMap<gossamer_resolve::DefId, Ty>,
        fn_inputs: &'a HashMap<gossamer_resolve::DefId, Vec<Ty>>,
        fn_param_shareable: &'a crate::lower::helpers::escape::ShareSummaries,
        consts: &'a HashMap<gossamer_resolve::DefId, ConstValue>,
        mut_statics: &'a HashMap<gossamer_resolve::DefId, crate::ir::StaticRef>,
        const_inits: &'a HashMap<gossamer_resolve::DefId, HirExpr>,
        region_effects: &'a crate::lower::helpers::effects::ProgramEffects,
        effect_free_pair_keys: &'a HashMap<String, bool>,
    ) -> Self {
        let capture_kinds = tcx.lifted_capture_kinds(&name);
        Self {
            tcx,
            locals: Vec::new(),
            blocks: Vec::new(),
            current: None,
            scopes: vec![HashMap::new()],
            named_locals: std::collections::HashSet::new(),
            statement_locals_start: 0,
            given_back_temps: std::collections::HashSet::new(),
            temp_scrutinees: HashMap::new(),
            reference_aliases: vec![HashMap::new()],
            fn_span: span,
            expr_span: span,
            structs,
            struct_defs,
            enums,
            impl_methods,
            impl_method_receivers,
            impl_method_inputs,
            fn_ret_names,
            fn_returns,
            fn_inputs,
            fn_param_shareable,
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            consts,
            mut_statics,
            const_inits,
            region_effects,
            effect_free_pair_keys,
            local_struct: HashMap::new(),
            mut_receiver_reloads: HashMap::new(),
            lent_statics: Vec::new(),
            array_write_backs: HashMap::new(),
            local_elem_struct: HashMap::new(),
            local_closure: HashMap::new(),
            local_fn_name: HashMap::new(),
            local_wrapped_fn: HashMap::new(),
            local_runtime_kind: HashMap::new(),
            capture_kinds,
            local_binary_heap_min_i64: std::collections::HashSet::new(),
            local_aggr_iter: std::collections::HashSet::new(),
            fresh_results: std::collections::HashSet::new(),
            carrier_reads: super::stmt::CarrierReads::default(),
            local_define_layout: HashMap::new(),
            param_locals: std::collections::HashSet::new(),
            immutable_let_locals: std::collections::HashSet::new(),
            mutable_let_locals: std::collections::HashSet::new(),
            body_writes: None,
            lent_copies: Vec::new(),
            lent_copy_sources: Vec::new(),
            loop_stack: Vec::new(),
            pending_loop_label: None,
            payload_defer_block: None,
            region_depth: 0,
            deferred_auto_region_collections: Vec::new(),
            defer_stack: Vec::new(),
            next_defer_id: 0,
            unwind: None,
            declared_orders: std::cell::RefCell::default(),
            key_enclosing: std::cell::RefCell::default(),
            key_flat_enclosing: std::cell::RefCell::default(),
            running_defers: Vec::new(),
            in_unwind_pad: 0,
        }
    }

    /// Replaces unresolved (`Var` / `Error`) fields of a tuple type
    /// with `i64` so the codegen reads each slot as an integer
    /// instead of defaulting to a pointer. A multi-slot tuple element
    /// read out of a `Vec` (`v[i].0`) inherits its field types from
    /// the element type the binding was pinned to; when that element
    /// came from an unannotated `let mut xs = []` the int-literal
    /// fields can still be `Var`, and a `Var` field lowers to a `ptr`
    /// load - so `v[i].0` is reinterpreted as a string pointer. This
    /// mirrors the i64 fallback the for-loop tuple-destructuring path
    /// already applies. Non-tuple types and tuples with all-concrete
    /// fields pass through unchanged.
    /// Ensures `ty` renders as the 2-word by-value `i128` Result/Option
    /// representation. A `gos_rt_result_new` result is ALWAYS an i128
    /// Result/Option, but type inference sometimes leaves the binding's type
    /// an unresolved `Var` (e.g. a combinator-chain intermediate), which would
    /// render as `ptr` and TRUNCATE the i128 on store. Returns `ty` unchanged
    /// when it is already a Result/Option Adt, else a canonical `Option<i64>`
    /// (same i128 representation).
    pub(crate) fn result_repr_ty(&mut self, ty: Ty) -> Ty {
        use gossamer_types::TyKind;
        if matches!(
            self.tcx.kind_of(ty),
            TyKind::Adt { def, .. } if def.local == u32::MAX || def.local == u32::MAX - 1
        ) {
            return ty;
        }
        let i64_ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
        let substs = gossamer_types::Substs::from_types([i64_ty]);
        self.tcx.intern(TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX - 1),
            substs,
        })
    }

    pub(crate) fn resolve_var_tuple_fields(&mut self, ty: Ty) -> Ty {
        use gossamer_types::TyKind;
        match self.tcx.kind_of(ty).clone() {
            TyKind::Tuple(fields) => {
                let needs_fix = fields
                    .iter()
                    .any(|f| matches!(self.tcx.kind_of(*f), TyKind::Var(_) | TyKind::Error));
                if !needs_fix {
                    return ty;
                }
                let i64_ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
                let resolved: Vec<Ty> = fields
                    .iter()
                    .map(|f| {
                        if matches!(self.tcx.kind_of(*f), TyKind::Var(_) | TyKind::Error) {
                            i64_ty
                        } else {
                            *f
                        }
                    })
                    .collect();
                self.tcx.intern(TyKind::Tuple(resolved))
            }
            // A `[T; N]` element whose `T` is still an inference
            // variable lowers its `Index` reads as `ptr` loads, the
            // same failure mode as a `Var` tuple field. Pin it to i64.
            TyKind::Array { elem, len }
                if matches!(self.tcx.kind_of(elem), TyKind::Var(_) | TyKind::Error) =>
            {
                let i64_ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
                self.tcx.intern(TyKind::Array { elem: i64_ty, len })
            }
            _ => ty,
        }
    }

    /// Name an `impl Trait for <primitive>` block registers its methods
    /// under, for a receiver whose type is one of those primitives.
    ///
    /// A primitive is not a struct, so it has no entry in `struct_defs`, but a
    /// user impl on it keys its methods by the spelling the impl was written
    /// with. The receiver of a `&self` method has to be borrowed at the call
    /// site the same way a struct receiver is; without a name to look up, the
    /// declaration is never consulted and the value travels where the body
    /// expects its address.
    pub(crate) fn primitive_impl_name(&self, ty: Ty) -> Option<String> {
        use gossamer_types::TyKind;
        let mut cur = ty;
        while let TyKind::Ref { inner, .. } = self.tcx.kind_of(cur) {
            cur = *inner;
        }
        matches!(
            self.tcx.kind_of(cur),
            TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char
        )
        .then(|| gossamer_types::printer::render_ty(self.tcx, cur))
    }

    /// Name an `impl` block registers its methods under, for a receiver whose
    /// type is a core one rather than a declared struct or enum.
    ///
    /// The spelling matches the checker's, which is what keeps one call
    /// reaching one body: the checker records the owner an `impl` block was
    /// written for, the bytecode VM registers the block under that name, and
    /// this is where the compiled tiers look it up.
    pub(crate) fn builtin_impl_owner_name(&self, ty: Ty) -> Option<String> {
        use gossamer_types::TyKind;
        if let Some(name) = self.primitive_impl_name(ty) {
            return Some(name);
        }
        let mut cur = ty;
        while let TyKind::Ref { inner, .. } = self.tcx.kind_of(cur) {
            cur = *inner;
        }
        match self.tcx.kind_of(cur) {
            TyKind::String => Some("String".to_string()),
            TyKind::Vec(_) => Some("Vec".to_string()),
            TyKind::HashMap { ordered, .. } => {
                Some(if *ordered { "BTreeMap" } else { "Map" }.to_string())
            }
            TyKind::Tuple(parts) => Some(format!("tuple_{}", parts.len())),
            TyKind::Adt { def, .. } if self.tcx.is_container_handle(cur) => {
                self.tcx.def_name(*def).map(str::to_string)
            }
            _ => None,
        }
    }

    /// The runtime-handle kind of the standard type `struct_name` names, or
    /// `None` when `ty` is a type the program declares, whatever it is
    /// called: a program's own `Client` or `Error` is never the standard one.
    pub(crate) fn std_type_runtime_kind(&self, ty: Ty, struct_name: &str) -> Option<&'static str> {
        let inner = match self.tcx.kind_of(ty) {
            gossamer_types::TyKind::Ref { inner, .. } => *inner,
            _ => ty,
        };
        match self.tcx.kind_of(inner) {
            gossamer_types::TyKind::Adt { def, .. } if def.local < u32::MAX - 64 => return None,
            gossamer_types::TyKind::Adt { .. } => {}
            // A type left unresolved (a method's `self`) names no standard
            // type when the program declares a struct of that name.
            _ if self
                .struct_defs
                .iter()
                .any(|(def, name)| name == struct_name && def.local < u32::MAX - 64) =>
            {
                return None;
            }
            _ => {}
        }
        match struct_name {
            "Error" => Some("errors::Error"),
            "Response" => Some("http::Response"),
            "Request" => Some("http::Request"),
            "Client" => Some("http::Client"),
            "Scanner" => Some("bufio::Scanner"),
            "Pattern" => Some("regex::Pattern"),
            _ => None,
        }
    }

    pub(crate) fn struct_name_of(&self, ty: Ty) -> Option<String> {
        use gossamer_types::TyKind;
        let mut cur = ty;
        loop {
            match self.tcx.kind_of(cur) {
                TyKind::Adt { def, .. } => {
                    if let Some(name) = self.struct_defs.get(def).cloned() {
                        return Some(name);
                    }
                    // Fallback: stdlib structs aren't user-
                    // declared so they don't appear in
                    // `struct_defs`, but their field layout
                    // lives in `stdlib_struct_shapes`. Match on
                    // the rendered type name (last `::`-segment).
                    let rendered = gossamer_types::printer::render_ty(self.tcx, cur);
                    let bare = gossamer_types::printer::declared_name(&rendered);
                    if self.structs.contains_key(bare) {
                        return Some(bare.to_string());
                    }
                    return None;
                }
                TyKind::Ref { inner, .. } => cur = *inner,
                // The typechecker resolves stdlib types whose path
                // isn't declared in the resolver to `JsonValue` as a
                // default. The
                // path information is lost in the typed `Ty`, but
                // the rendered form still reports the original
                // segment when the path matched a stdlib module
                // directly. Probe `stdlib_struct_shapes` against
                // the bare last segment to recover the layout.
                TyKind::JsonValue => {
                    let rendered = gossamer_types::printer::render_ty(self.tcx, cur);
                    let bare = gossamer_types::printer::declared_name(&rendered);
                    if self.structs.contains_key(bare) {
                        return Some(bare.to_string());
                    }
                    return None;
                }
                _ => return None,
            }
        }
    }

    /// Bare type name of an Adt for method dispatch (`Type::method`), seeing
    /// through `&`. Unlike `struct_name_of` this also names user enums (which
    /// aren't in `struct_defs`); the caller gates on the mangled method
    /// actually existing in `impl_methods`, so naming a stdlib Adt is harmless.
    /// The `Ok` payload type `B` of a `Result<B, E>` (the result type of
    /// `x.try_into()`), so the call can route to `B::try_from(x)`.
    pub(crate) fn result_ok_ty(&self, ty: Ty) -> Option<Ty> {
        use gossamer_types::TyKind;
        if let TyKind::Adt { substs, .. } = self.tcx.kind_of(ty) {
            return substs.types().first().copied();
        }
        None
    }

    /// The enum a scrutinee's type names, as the key the enum index is
    /// registered under. A variant name may be declared by several enums, so
    /// match dispatch resolves through the value's own type rather than
    /// through the program-wide variant map.
    pub(crate) fn enum_index_name_of(&self, ty: Ty) -> Option<String> {
        use gossamer_types::TyKind;
        let mut cur = ty;
        while let TyKind::Ref { inner, .. } = self.tcx.kind_of(cur) {
            cur = *inner;
        }
        if !matches!(self.tcx.kind_of(cur), TyKind::Adt { .. }) {
            return None;
        }
        let rendered = gossamer_types::printer::render_ty(self.tcx, cur);
        let rendered = rendered.split('<').next().unwrap_or(&rendered).to_string();
        let bare = rendered
            .rsplit("::")
            .next()
            .unwrap_or(&rendered)
            .to_string();
        [rendered, bare]
            .into_iter()
            .find(|key| self.enums.by_enum.contains_key(key))
    }

    pub(crate) fn adt_dispatch_name(&self, ty: Ty) -> Option<String> {
        use gossamer_types::TyKind;
        if let Some(name) = self.struct_name_of(ty) {
            return Some(name);
        }
        let mut cur = ty;
        loop {
            match self.tcx.kind_of(cur) {
                TyKind::Adt { def, .. } => {
                    // A user type's registered name is its identity, which
                    // carries the modules containing it; impl methods hang
                    // off that same name.
                    if let Some(registered) = self.tcx.def_name(*def)
                        && !registered.starts_with("adt#")
                    {
                        return Some(registered.to_string());
                    }
                    let rendered = gossamer_types::printer::render_ty(self.tcx, cur);
                    // Impl methods register under the type's source name, so
                    // a generic instantiation drops its argument suffix
                    // (`Wrap<f64>` -> `Wrap`).
                    let bare = gossamer_types::printer::declared_name(&rendered);
                    // `adt#N` is the debug placeholder for an Adt whose name the
                    // tcx never registered (user enums). Reject it so the caller
                    // falls back to the `local_struct` tag, which has the name.
                    if bare.starts_with("adt#") {
                        return None;
                    }
                    return Some(bare.to_string());
                }
                TyKind::Ref { inner, .. } => cur = *inner,
                // A sequence and a map are their own type kinds rather than
                // named Adts, so their source name is the one an `impl` for
                // them registers under.
                TyKind::Vec(_) | TyKind::Slice(_) => return Some("Vec".to_string()),
                TyKind::HashMap { ordered, .. } => {
                    return Some(if *ordered { "BTreeMap" } else { "Map" }.to_string());
                }
                _ => return None,
            }
        }
    }

    /// The name an `impl` for the container this local holds registers under.
    ///
    /// A `Set`, a `Deque`, a `Queue`, a `Stack`, and a heap reach codegen as
    /// bare `i64` handles, so their type says nothing about what they are and
    /// the construction tag is the only record.
    pub(crate) fn runtime_kind_dispatch_name(&self, local: Local) -> Option<String> {
        let name = match *self.local_runtime_kind.get(&local)? {
            "collections::HashSet" => "Set",
            "collections::BTreeSet" => "BTreeSet",
            "collections::VecDeque" => "Deque",
            "collections::VecQueue" => "Queue",
            "collections::VecStack" => "Stack",
            "collections::MaxHeap" => "MaxHeap",
            "collections::MinHeap" => "MinHeap",
            _ => return None,
        };
        Some(name.to_string())
    }

    /// Handler dispatch symbol for `fn_name`: the synthesized
    /// `::__ok_wrap` thunk when the callable declares a bare
    /// `http::Response` return (the HTTP runtime's C-ABI reads every
    /// handler return as a packed Result i128), else `fn_name` itself.
    /// The code address of a handler that arrives as a callable value (an
    /// `Fn` parameter, field, or element): word 0 of its environment, which
    /// the runtime calls with the environment first, as it does a closure
    /// built in place. `None` for a handler that is not a callable value.
    pub(crate) fn callable_handler_code(
        &mut self,
        handler_local: Local,
        span: Span,
    ) -> Option<Local> {
        use gossamer_types::TyKind;
        let handler_ty = self.locals[handler_local.0 as usize].ty;
        if !matches!(
            self.tcx.kind_of(handler_ty),
            TyKind::FnTrait(_) | TyKind::FnPtr(_) | TyKind::Closure { .. }
        ) {
            return None;
        }
        let i64_ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
        let fn_addr_local = self.fresh(i64_ty);
        self.emit_assign(
            Place::local(fn_addr_local),
            Rvalue::CallIntrinsic {
                name: "gos_load",
                args: vec![
                    Operand::Copy(Place::local(handler_local)),
                    Operand::Const(ConstValue::Int(0)),
                ],
            },
            span,
        );
        Some(fn_addr_local)
    }

    /// The `serve` a struct handler of type `ty` is dispatched through.
    pub(crate) fn handler_serve_symbol(&self, ty: Ty) -> Option<String> {
        self.handler_method_symbol(ty, "serve")
    }

    /// The method `method` a struct handler of type `ty` is dispatched
    /// through. A generic handler's is the copy made for its type arguments,
    /// which monomorphisation emits on seeing its address taken.
    pub(crate) fn handler_method_symbol(&self, ty: Ty, method: &str) -> Option<String> {
        use gossamer_types::TyKind;
        let base = format!("{}::{method}", self.struct_name_of(ty)?);
        let mut cur = ty;
        while let TyKind::Ref { inner, .. } = self.tcx.kind_of(cur) {
            cur = *inner;
        }
        let symbol = match self.tcx.kind_of(cur) {
            TyKind::Adt { substs, .. } if !substs.is_empty() => {
                let wraps = matches!(self.fn_ret_names.get(&base),
                    Some(ret) if crate::lower::helpers::is_bare_response_ty(self.tcx, *ret));
                let copy = crate::monomorph::method_mangled_name(&base, substs);
                if wraps {
                    crate::lower::helpers::handler_ok_wrap_name(&copy)
                } else {
                    copy
                }
            }
            _ => self.handler_dispatch_symbol(base),
        };
        Some(symbol)
    }

    pub(crate) fn handler_dispatch_symbol(&self, fn_name: String) -> String {
        use crate::lower::helpers::{handler_ok_wrap_name, is_bare_response_ty};
        match self.fn_ret_names.get(&fn_name) {
            Some(ret) if is_bare_response_ty(self.tcx, *ret) => handler_ok_wrap_name(&fn_name),
            _ => fn_name,
        }
    }

    pub(crate) fn router_bare_variant(symbol: &str) -> Option<&'static str> {
        match symbol {
            "gos_rt_router_get" => Some("gos_rt_router_get_fn"),
            "gos_rt_router_post" => Some("gos_rt_router_post_fn"),
            "gos_rt_router_put" => Some("gos_rt_router_put_fn"),
            "gos_rt_router_delete" => Some("gos_rt_router_delete_fn"),
            "gos_rt_router_patch" => Some("gos_rt_router_patch_fn"),
            "gos_rt_router_head" => Some("gos_rt_router_head_fn"),
            "gos_rt_router_options" => Some("gos_rt_router_options_fn"),
            "gos_rt_router_add" => Some("gos_rt_router_add_fn"),
            _ => None,
        }
    }

    pub(crate) fn emit_router_handler_abi(
        &mut self,
        handler_local: Local,
        span: Span,
    ) -> RouterHandlerAbi {
        let i64_ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
        if let Some(fn_name) = self.local_fn_name.get(&handler_local).cloned() {
            let fn_name = self.handler_dispatch_symbol(fn_name);
            let fn_addr_local = self.fresh(i64_ty);
            self.emit_assign(
                Place::local(fn_addr_local),
                Rvalue::CallIntrinsic {
                    name: "gos_fn_addr",
                    args: vec![Operand::Const(ConstValue::Str(fn_name))],
                },
                span,
            );
            return RouterHandlerAbi::Bare(Operand::Copy(Place::local(fn_addr_local)));
        }
        // A closure handler carries its lifted body as the dispatch symbol
        // and its captured environment as the first argument, the same
        // shape a `serve` method has.
        if let Some(closure_name) = self.local_closure.get(&handler_local).cloned() {
            let fn_name = self.handler_dispatch_symbol(closure_name);
            let fn_addr_local = self.fresh(i64_ty);
            self.emit_assign(
                Place::local(fn_addr_local),
                Rvalue::CallIntrinsic {
                    name: "gos_fn_addr",
                    args: vec![Operand::Const(ConstValue::Str(fn_name))],
                },
                span,
            );
            return RouterHandlerAbi::WithEnv {
                env: Operand::Copy(Place::local(handler_local)),
                fn_addr: Operand::Copy(Place::local(fn_addr_local)),
            };
        }
        if let Some(fn_addr_local) = self.callable_handler_code(handler_local, span) {
            return RouterHandlerAbi::WithEnv {
                env: Operand::Copy(Place::local(handler_local)),
                fn_addr: Operand::Copy(Place::local(fn_addr_local)),
            };
        }
        let handler_ty = self.locals[handler_local.0 as usize].ty;
        let serve_fn_name = self
            .handler_serve_symbol(handler_ty)
            .unwrap_or_else(|| self.handler_dispatch_symbol("Handler::serve".to_string()));
        let fn_addr_local = self.fresh(i64_ty);
        self.emit_assign(
            Place::local(fn_addr_local),
            Rvalue::CallIntrinsic {
                name: "gos_fn_addr",
                args: vec![Operand::Const(ConstValue::Str(serve_fn_name))],
            },
            span,
        );
        RouterHandlerAbi::WithEnv {
            env: Operand::Copy(Place::local(handler_local)),
            fn_addr: Operand::Copy(Place::local(fn_addr_local)),
        }
    }

    pub(crate) fn lookup_define_field(
        &mut self,
        receiver_local: Local,
        long_name: &str,
        span: Span,
    ) -> Option<Local> {
        let layout = self.local_define_layout.get(&receiver_local)?.clone();
        let (idx, &(_, cell_kind)) = layout
            .iter()
            .enumerate()
            .find(|(_, (n, _))| n == long_name)?;
        let i64_ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
        let dest = self.fresh(i64_ty);
        self.emit_assign(
            Place::local(dest),
            Rvalue::Use(Operand::Copy(Place {
                local: receiver_local,
                projection: vec![crate::Projection::Field(idx as u32)],
            })),
            span,
        );
        self.local_runtime_kind.insert(dest, cell_kind);
        Some(dest)
    }

    pub(crate) fn is_json_value_ty(&self, ty: Ty) -> bool {
        use gossamer_types::TyKind;
        let mut cur = ty;
        loop {
            match self.tcx.kind_of(cur) {
                TyKind::JsonValue => return true,
                TyKind::Ref { inner, .. } => cur = *inner,
                _ => return false,
            }
        }
    }

    /// The declared value type of a map, seeing through a leading `&`.
    pub(crate) fn hash_map_value_ty(&self, ty: Ty) -> Option<Ty> {
        use gossamer_types::TyKind;
        let mut cur = ty;
        loop {
            match self.tcx.kind_of(cur) {
                TyKind::Ref { inner, .. } => cur = *inner,
                TyKind::HashMap { value, .. } => return Some(*value),
                _ => return None,
            }
        }
    }

    pub(crate) fn hash_map_value_kind(&self, ty: Ty) -> Option<MapValueKind> {
        use gossamer_types::TyKind;
        let mut cur = ty;
        loop {
            match self.tcx.kind_of(cur) {
                TyKind::Ref { inner, .. } => cur = *inner,
                TyKind::HashMap { value, .. } => {
                    return Some(map_value_kind_from(self.tcx, *value));
                }
                _ => return None,
            }
        }
    }

    /// The bounds of a map's integer counter values, for the counter shims
    /// that add within them, or `None` for any other value type or one
    /// whose bounds pass `i64`'s.
    pub(crate) fn counter_bounds(&self, map_ty: Ty) -> Option<(i64, i64)> {
        use gossamer_types::{IntTy, TyKind};
        let (_, value) = self.hash_map_kv_tys(map_ty)?;
        let TyKind::Int(int) = self.tcx.kind_of(value) else {
            return None;
        };
        Some(match int {
            IntTy::I8 => (i8::MIN.into(), i8::MAX.into()),
            IntTy::I16 => (i16::MIN.into(), i16::MAX.into()),
            IntTy::I32 => (i32::MIN.into(), i32::MAX.into()),
            IntTy::I64 | IntTy::Isize => (i64::MIN, i64::MAX),
            IntTy::U8 => (0, u8::MAX.into()),
            IntTy::U16 => (0, u16::MAX.into()),
            IntTy::U32 => (0, u32::MAX.into()),
            _ => return None,
        })
    }

    /// Whether a map's value is an `Option` / `Result`, which the map keeps
    /// boxed rather than in its value word.
    pub(crate) fn map_value_is_carrier(&self, map_ty: Ty) -> bool {
        use gossamer_types::TyKind;
        self.hash_map_kv_tys(map_ty).is_some_and(|(_, value)| {
            matches!(
                self.tcx.kind_of(value),
                TyKind::Adt { def, .. } if def.local == u32::MAX || def.local == u32::MAX - 1
            )
        })
    }

    /// The typed `gos_rt_map_insert_*_opt` entry point for a map of type
    /// `map_ty`, whose key is one of the scalar / `String` fast paths.
    ///
    /// The value picks the storage width - an aggregate value crosses as an
    /// 8-byte handle word, so it shares the `i64` entry points - and the key
    /// then picks between the integer and string spelling, because a `String`
    /// key must reach the string path whatever the value does.
    pub(crate) fn map_insert_helper(&self, map_ty: Ty) -> &'static str {
        let string_key = matches!(self.hash_map_key_kind(map_ty), Some(MapKeyKind::String));
        match self.hash_map_value_kind(map_ty) {
            Some(MapValueKind::String) if string_key => "gos_rt_map_insert_str_str_opt",
            Some(MapValueKind::String) => "gos_rt_map_insert_i64_str_opt",
            _ if string_key => "gos_rt_map_insert_typed_str_i64_opt",
            _ => "gos_rt_map_insert_i64_i64_opt",
        }
    }

    /// `(K, V)` of a `HashMap<K, V>` (seeing through a leading `&`).
    pub(crate) fn hash_map_kv_tys(&self, ty: Ty) -> Option<(Ty, Ty)> {
        use gossamer_types::TyKind;
        let mut cur = ty;
        loop {
            match self.tcx.kind_of(cur) {
                TyKind::Ref { inner, .. } => cur = *inner,
                TyKind::HashMap { key, value, .. } => return Some((*key, *value)),
                _ => return None,
            }
        }
    }

    /// True when `ty` (through a leading `&`) is a struct or tuple - the only
    /// shapes that route through the content-hashing map key path. Bare
    /// scalars / `String` / enums keep their own paths.
    pub(crate) fn is_aggregate_key(&self, ty: Ty) -> bool {
        use gossamer_types::TyKind;
        let mut cur = ty;
        loop {
            match self.tcx.kind_of(cur) {
                TyKind::Ref { inner, .. } => cur = *inner,
                TyKind::Tuple(_) | TyKind::Array { .. } => return true,
                // A 128-bit integer keys by its two words.
                TyKind::Int(int) if int.is_wide() => return true,
                TyKind::Vec(_) | TyKind::Slice(_) => return self.key_descriptor(cur).is_some(),
                // An `Option<T>` or a `Result<T, E>` is keyed by its two
                // words.
                TyKind::Adt { def, .. } if def.local >= u32::MAX - 1 => {
                    return self.key_descriptor(cur).is_some();
                }
                TyKind::Adt { .. } if self.tcx.is_flat_enum_ty(cur) => {
                    return self.key_descriptor(cur).is_some();
                }
                TyKind::Adt { def, .. } if self.tcx.is_drop_type(*def) => {
                    return self.key_descriptor(cur).is_some();
                }
                // An enum the shorter enum descriptor cannot describe or order
                // keys by its variants' layouts.
                TyKind::Adt { def, .. }
                    if self.tcx.is_rc_managed(cur) && self.tcx.is_payload_enum(cur) =>
                {
                    return (self.enum_eq_blob(*def, cur).is_none()
                        || self.tcx.enum_payload_words_need_types(cur))
                        && self.key_descriptor(cur).is_some();
                }
                TyKind::Adt { .. } => return self.struct_name_of(cur).is_some(),
                _ => return false,
            }
        }
    }

    /// The structural description of the enum `ty`, declared as `def`, when
    /// every payload has a kind it covers.
    fn enum_eq_blob(&self, def: gossamer_resolve::DefId, ty: Ty) -> Option<Vec<i64>> {
        let gossamer_types::TyKind::Adt { substs, .. } = self.tcx.kind_of(ty) else {
            return None;
        };
        let variants = self.tcx.enum_variant_tys_of(def, substs)?;
        let mut blob: Vec<i64> = vec![variants.len() as i64];
        for fields in variants {
            blob.push(fields.len() as i64);
            for &field in fields {
                blob.push(self.enum_eq_field_kind(field, def)?);
            }
        }
        Some(blob)
    }

    /// Per-slot layout descriptor for a struct / tuple used as a map key, or
    /// `None` if the type can't be content-keyed. Each character describes one
    /// 8-byte slot of the aggregate's flat buffer: `'s'` = scalar (read
    /// inline; `'u'` for a `u64` / `usize`, `'f'` for a float), `'S'` =
    /// `String` pointer (dereferenced and folded by content).
    /// Nested all-scalar / String structs inline their slots, so the
    /// descriptor flattens them. `Vec` / nested-enum fields aren't keyable.
    pub(crate) fn key_descriptor(&self, ty: Ty) -> Option<String> {
        let mut out = String::new();
        let mut boxed = Vec::new();
        self.append_key_descriptor(ty, &mut out, &mut boxed)
            .then(|| Self::with_boxed_layouts(out, boxed))
    }

    /// The layouts of the variants of the enum `def` with the arguments
    /// `substs`, one parenthesised descriptor each, as a `T` slot carries them.
    fn enum_key_variants(
        &self,
        def: gossamer_resolve::DefId,
        substs: &gossamer_types::Substs,
    ) -> Option<String> {
        let actual = self.tcx.enum_variant_tys_of(def, substs)?;
        let declared = self.tcx.enum_variant_tys(def)?;
        let variants = actual
            .iter()
            .zip(declared)
            .map(|(fields, declared)| {
                let (mut out, mut boxed) = (String::new(), Vec::new());
                for (&field, &declared) in fields.iter().zip(declared) {
                    if self.parameter_payload_is_boxed(declared, field) {
                        out.push('B');
                        boxed.push(self.key_descriptor(field)?);
                    } else if !self.append_key_descriptor(field, &mut out, &mut boxed) {
                        return None;
                    }
                }
                Some(Self::with_boxed_layouts(out, boxed))
            })
            .collect::<Option<Vec<String>>>()?;
        Some(Self::with_boxed_layouts(String::new(), variants))
    }

    /// The slots `out` followed by the layouts their boxed values have, one
    /// parenthesised descriptor each, in slot order.
    fn with_boxed_layouts(mut out: String, boxed: Vec<String>) -> String {
        if !boxed.is_empty() {
            out.push('|');
            for inner in boxed {
                out.push('(');
                out.push_str(&inner);
                out.push(')');
            }
        }
        out
    }

    /// Describes a packed value of scalars as a key: one `P` slot, then a `p`
    /// per further word it spans; its leaves follow the `|` as
    /// `<kind><width>@<offset>;`. Only the leaves count, in field order, and
    /// no byte between or after them.
    fn append_packed_key_descriptor(
        &self,
        ty: Ty,
        out: &mut String,
        boxed: &mut Vec<String>,
    ) -> bool {
        use gossamer_types::TyKind;
        let (Some(layout), Some(leaves)) = (self.tcx.packed_layout(ty), self.tcx.packed_leaves(ty))
        else {
            return false;
        };
        out.push('P');
        for _ in 1..layout.size / 8 {
            out.push('p');
        }
        let mut inner = String::new();
        for (offset, leaf) in leaves {
            let width = self.tcx.packed_scalar_bytes(leaf).unwrap_or(8);
            let kind = match self.tcx.narrow_int_storage(leaf) {
                Some((_, true)) => 'i',
                Some((_, false)) => 'u',
                None if matches!(self.tcx.kind_of(leaf), TyKind::Int(_)) => {
                    if matches!(
                        self.tcx.kind_of(leaf),
                        TyKind::Int(gossamer_types::IntTy::U64 | gossamer_types::IntTy::Usize)
                    ) {
                        'u'
                    } else {
                        'i'
                    }
                }
                None if matches!(self.tcx.kind_of(leaf), TyKind::Float(_)) => 'f',
                None => 'u',
            };
            inner.push_str(&format!("{kind}{width}@{offset};"));
        }
        boxed.push(inner);
        true
    }

    /// Describes the payload word of an `Option` or a `Result` holding a
    /// `payload`: the value when it fits the word, and otherwise a `B` slot
    /// for the block the word points at.
    fn append_carrier_payload(
        &self,
        payload: Ty,
        out: &mut String,
        boxed: &mut Vec<String>,
    ) -> bool {
        use gossamer_types::TyKind;
        let unit = match self.tcx.kind_of(payload) {
            TyKind::Unit => true,
            TyKind::Tuple(elems) => elems.is_empty(),
            _ => false,
        };
        if unit {
            out.push('s');
            return true;
        }
        if self.is_inline_aggregate_ty(payload)
            || self.tcx.is_wide_int(payload)
            || self.is_result_or_option_adt(payload)
            || self.tcx.is_inline_enum_ty(payload)
            || self.tcx.is_flat_enum_ty(payload)
        {
            let Some(inner) = self.key_descriptor(payload) else {
                return false;
            };
            out.push('B');
            boxed.push(inner);
            true
        } else {
            self.append_key_descriptor(payload, out, boxed)
        }
    }

    fn append_key_descriptor(&self, ty: Ty, out: &mut String, boxed: &mut Vec<String>) -> bool {
        use gossamer_types::TyKind;
        match self.tcx.kind_of(ty) {
            TyKind::Ref { inner, .. } => self.append_key_descriptor(*inner, out, boxed),
            // A 128-bit integer's low word, then its high word, signed or not.
            TyKind::Int(gossamer_types::IntTy::I128) => {
                out.push_str("wi");
                true
            }
            TyKind::Int(gossamer_types::IntTy::U128) => {
                out.push_str("wn");
                true
            }
            TyKind::Int(gossamer_types::IntTy::U64 | gossamer_types::IntTy::Usize) => {
                out.push('u');
                true
            }
            TyKind::Float(_) => {
                out.push('f');
                true
            }
            TyKind::Int(_) | TyKind::Bool | TyKind::Char => {
                out.push('s');
                true
            }
            TyKind::String => {
                out.push('S');
                true
            }
            // A sequence of one-word scalars folds by content as raw bytes:
            // `V` for signed elements, `U` for unsigned ones, and `F` for
            // floats, which is how they order. A sequence of strings, sequences, or inline aggregates
            // folds each element under the element's own descriptor (`E`).
            TyKind::Vec(elem) | TyKind::Slice(elem) => {
                let elem = *elem;
                // A fieldless enum is its discriminant, held in the vector's
                // element bytes as a narrow integer is.
                let scalar = matches!(
                    self.tcx.kind_of(elem),
                    TyKind::Int(_) | TyKind::Bool | TyKind::Char | TyKind::Float(_)
                ) || self.tcx.fieldless_enum_bytes(elem).is_some();
                if scalar {
                    use gossamer_types::IntTy;
                    out.push(match self.tcx.kind_of(elem) {
                        TyKind::Int(IntTy::U64 | IntTy::Usize) => 'U',
                        TyKind::Float(_) => 'F',
                        _ => 'V',
                    });
                    return true;
                }
                let described = matches!(
                    self.tcx.kind_of(elem),
                    TyKind::String | TyKind::Vec(_) | TyKind::Slice(_)
                ) || self.is_inline_slot_block(elem)
                    || self.tcx.is_rc_managed(elem) && self.tcx.is_payload_enum(elem);
                let Some(inner) = described.then(|| self.key_descriptor(elem)).flatten() else {
                    return false;
                };
                out.push('E');
                boxed.push(inner);
                true
            }
            TyKind::Tuple(_) if self.tcx.packed_layout(ty).is_some() => {
                self.append_packed_key_descriptor(ty, out, boxed)
            }
            TyKind::Tuple(elems) => {
                let elems = elems.clone();
                !elems.is_empty()
                    && elems
                        .iter()
                        .all(|e| self.append_key_descriptor(*e, out, boxed))
            }
            // A fixed array is N inline copies of its element, so its slots
            // are the element's descriptor repeated. A const-generic length
            // is concrete by the time codegen runs.
            TyKind::Array { elem, len } => {
                let elem = *elem;
                let gossamer_types::ArrayLen::Concrete(len) = *len else {
                    return false;
                };
                len > 0 && (0..len).all(|_| self.append_key_descriptor(elem, out, boxed))
            }
            // An `Option<T>` key is its two-word carrier: the discriminant,
            // then the payload the `Some` arm holds. A one-word payload is the
            // key's own content, spelled as a tuple's would be; an aggregate
            // payload lives in a blob the payload word points at, which keys
            // by its own content.
            TyKind::Adt { def, substs } if def.local == u32::MAX - 1 => {
                let substs = substs.clone();
                out.push('s');
                let Some(payload) = substs.types().first().copied() else {
                    return false;
                };
                self.append_carrier_payload(payload, out, boxed)
            }
            // A `Result<T, E>` key is its two-word carrier too. The payload
            // word is a `T` or an `E` by the discriminant, so the two layouts
            // follow as an enum's variants do.
            TyKind::Adt { def, substs } if def.local == u32::MAX => {
                let substs = substs.clone();
                let mut layouts = Vec::new();
                for &payload in substs.types().iter().take(2) {
                    let (mut slot, mut inner) = (String::new(), Vec::new());
                    if !self.append_carrier_payload(payload, &mut slot, &mut inner)
                        || slot.len() != 1
                    {
                        return false;
                    }
                    layouts.push(Self::with_boxed_layouts(slot, inner));
                }
                if layouts.len() != 2 {
                    return false;
                }
                out.push_str("Xx");
                boxed.push(Self::with_boxed_layouts(String::new(), layouts));
                true
            }
            // A fieldless enum is its discriminant word.
            TyKind::Adt { .. } if self.tcx.fieldless_enum_bytes(ty).is_some() => {
                out.push('s');
                true
            }
            // An enum stored by value is its tag, then its regions. A
            // variant leaves the regions it does not use zeroed, so equal
            // values have equal words.
            TyKind::Adt { .. } if self.tcx.is_flat_enum_ty(ty) => {
                // An enum stored by value that holds itself in a sequence
                // would spell its own layout inside itself without end. It
                // has no descriptor, and is compared element by element.
                if self.key_flat_enclosing.borrow().contains(&ty) {
                    return false;
                }
                let regions = self
                    .tcx
                    .flat_enum_layout(ty)
                    .map(|layout| layout.regions.clone())
                    .unwrap_or_default();
                out.push('s');
                self.key_flat_enclosing.borrow_mut().push(ty);
                let described = regions
                    .iter()
                    .all(|region| self.append_key_descriptor(*region, out, boxed));
                self.key_flat_enclosing.borrow_mut().pop();
                described
            }
            // An enum held as a counted node is one `T` slot. The layouts of
            // its variants follow as a `B` slot's payload does, one each.
            TyKind::Adt { def, substs }
                if self.tcx.is_rc_managed(ty) && self.tcx.is_payload_enum(ty) =>
            {
                let (def, substs) = (*def, substs.clone());
                if let Some(level) = self
                    .key_enclosing
                    .borrow()
                    .iter()
                    .rev()
                    .position(|&e| e == ty)
                {
                    let Some(level) = u32::try_from(level)
                        .ok()
                        .and_then(|n| char::from_digit(n, 10))
                    else {
                        return false;
                    };
                    out.push(level);
                    return true;
                }
                self.key_enclosing.borrow_mut().push(ty);
                let variants = self.enum_key_variants(def, &substs);
                self.key_enclosing.borrow_mut().pop();
                let Some(variants) = variants else {
                    return false;
                };
                out.push('T');
                boxed.push(variants);
                true
            }
            // A two-word enum whose payloads are scalars is its discriminant
            // and its payload word.
            TyKind::Adt { def, .. } if self.tcx.is_inline_enum_ty(ty) => {
                // The word orders by one letter, so every payload has to
                // order alike.
                let mut letter = None;
                for field in self
                    .tcx
                    .enum_variant_tys(*def)
                    .into_iter()
                    .flatten()
                    .flatten()
                {
                    let order = match self.tcx.kind_of(self.tcx.peel_nominal(*field)) {
                        TyKind::Int(gossamer_types::IntTy::U64 | gossamer_types::IntTy::Usize) => {
                            'u'
                        }
                        TyKind::Int(_) | TyKind::Bool | TyKind::Char => 's',
                        TyKind::Float(_) => 'f',
                        _ => return false,
                    };
                    if *letter.get_or_insert(order) != order {
                        return false;
                    }
                }
                out.push('s');
                out.push(letter.unwrap_or('s'));
                true
            }
            // A type with `impl Drop` is the node holding its record. It keys by
            // the record's fields, and a container holding it keeps a reference
            // to the node.
            TyKind::Adt { def, substs } if self.tcx.is_drop_type(*def) => {
                let Some(record) = self
                    .tcx
                    .adt_field_tys(*def, substs)
                    .and_then(|fields| fields.first().copied())
                    .and_then(|boxed| match self.tcx.kind_of(boxed) {
                        TyKind::Adt { substs, .. } => substs.types().first().copied(),
                        _ => None,
                    })
                else {
                    return false;
                };
                let Some(inner) = self.key_descriptor(record) else {
                    return false;
                };
                out.push('R');
                boxed.push(inner);
                true
            }
            TyKind::Adt { def, substs } => {
                if self.struct_name_of(ty).is_none() {
                    return false;
                }
                if self.tcx.packed_layout(ty).is_some() && self.tcx.packed_leaves(ty).is_some() {
                    return self.append_packed_key_descriptor(ty, out, boxed);
                }
                // A packed struct's scalar words are their content:
                // construction zeroes the padding between its narrow fields, so
                // equal values have equal words. Every other field keeps its
                // own words at a word boundary and its own descriptor.
                if let Some(layout) = self.tcx.packed_layout(ty) {
                    let fields = self.tcx.adt_field_tys(*def, substs).map(<[Ty]>::to_vec);
                    let mut next_word = 0u32;
                    for (index, (field, offset)) in fields
                        .iter()
                        .flatten()
                        .zip(&layout.field_offsets)
                        .enumerate()
                    {
                        if self.tcx.packed_scalar_bytes(*field).is_some() {
                            continue;
                        }
                        for _ in next_word..offset / 8 {
                            out.push('s');
                        }
                        // An `Option` held in one word is its payload's blob,
                        // or null for `None`.
                        if self.tcx.is_niche_field(ty, index) {
                            let payload = self.tcx.adt_field_tys(*def, substs).and_then(|f| {
                                let TyKind::Adt { substs, .. } = self.tcx.kind_of(f[index]) else {
                                    return None;
                                };
                                substs.types().first().copied()
                            });
                            let Some(inner) = payload.and_then(|p| self.key_descriptor(p)) else {
                                return false;
                            };
                            out.push('N');
                            boxed.push(inner);
                            next_word = offset / 8 + 1;
                            continue;
                        }
                        if !self.append_key_descriptor(*field, out, boxed) {
                            return false;
                        }
                        next_word = offset / 8 + self.tcx.slot_bytes(*field).max(8) / 8;
                    }
                    for _ in next_word..layout.size / 8 {
                        out.push('s');
                    }
                    return true;
                }
                let fields = self.tcx.adt_field_tys(*def, substs).map(<[Ty]>::to_vec);
                // A field-less struct contributes no slots: every value of it
                // holds the same (empty) content, so they all key one entry.
                match fields {
                    Some(fields) => fields
                        .iter()
                        .all(|f| self.append_key_descriptor(*f, out, boxed)),
                    None => false,
                }
            }
            _ => false,
        }
    }

    pub(crate) fn hash_map_key_kind(&self, ty: Ty) -> Option<MapKeyKind> {
        use gossamer_types::TyKind;
        let mut cur = ty;
        loop {
            match self.tcx.kind_of(cur) {
                TyKind::Ref { inner, .. } => cur = *inner,
                TyKind::HashMap { key, .. } => {
                    return Some(map_key_kind_from(self.tcx, *key));
                }
                _ => return None,
            }
        }
    }

    /// Element kind (`I64`-like vs `String`) of a `HashSet<T>` receiver.
    /// The set's MIR handle type is erased to a pointer-sized `i64`, so the
    /// element type is recovered from the HIR receiver-expression type
    /// (which still carries the generic), defaulting to `String` when it
    /// cannot be resolved.
    pub(crate) fn set_elem_kind_of(&self, receiver: &HirExpr) -> MapKeyKind {
        match self.first_generic_of(receiver.ty) {
            Some(t) => map_key_kind_from(self.tcx, self.peel_ref_ty(t)),
            None => MapKeyKind::String,
        }
    }

    /// Strips any leading `&T` / `&mut T` layers from `ty`, returning the
    /// referent. Used where dispatch keys off a value's element kind and a
    /// borrowed argument (`set.contains(&k)`) must classify like the owned
    /// value.
    pub(crate) fn peel_ref_ty(&self, ty: Ty) -> Ty {
        use gossamer_types::TyKind;
        let mut cur = ty;
        while let TyKind::Ref { inner, .. } = self.tcx.kind_of(cur) {
            cur = *inner;
        }
        cur
    }

    /// `true` when a reference to `ty` is the address of a slot rather than
    /// the value itself. A scalar has no runtime handle of its own, so both
    /// `&T` and `&mut T` over one carry the place's address and a read
    /// through the reference loads from it.
    pub(crate) fn slot_addressed_pointee(&self, ty: Ty) -> bool {
        use gossamer_types::TyKind;
        matches!(
            self.tcx.kind_of(ty),
            TyKind::Int(_)
                | TyKind::Float(_)
                | TyKind::Bool
                | TyKind::Char
                | TyKind::Duration
                | TyKind::Instant
        )
    }

    /// Lowers `expr` as the value it names. A `&mut` binding whose reference
    /// is the address of the caller's slot (a scalar, a `String`, a
    /// `json::Value`, a carrier) is read through, as `*expr` is, for a
    /// callee that takes the value rather than the reference.
    pub(crate) fn lower_value_through_mut_slot(&mut self, expr: &HirExpr) -> Option<Local> {
        use gossamer_types::TyKind;
        if let HirExprKind::Path { segments, .. } = &expr.kind
            && let [seg] = segments.as_slice()
            && let Some(local) = self.lookup_local(&seg.name)
            && let TyKind::Ref {
                inner,
                mutability: gossamer_types::Mutbl::Mut,
            } = self.tcx.kind_of(self.locals[local.0 as usize].ty)
            && self.mut_ref_takes_slot_address(*inner, *inner)
        {
            let deref = HirExpr {
                id: expr.id,
                span: expr.span,
                ty: *inner,
                kind: HirExprKind::Unary {
                    op: HirUnaryOp::Deref,
                    operand: Box::new(expr.clone()),
                },
            };
            return self.lower_expr(&deref);
        }
        self.lower_expr(expr)
    }

    /// Reads the value a slot-addressed reference points at.
    pub(crate) fn load_slot_value(&mut self, local: Local, pointee: Ty, span: Span) -> Local {
        let dest = self.fresh(pointee);
        self.emit_assign(
            Place::local(dest),
            Rvalue::CallIntrinsic {
                name: "gos_load",
                args: vec![
                    Operand::Copy(Place::local(local)),
                    Operand::Const(ConstValue::Int(0)),
                ],
            },
            span,
        );
        dest
    }

    /// Returns `true` when `&mut <place>` over an operand of type
    /// `operand_ty`, materialised in a local of type `local_ty`, must take
    /// the place's slot address rather than pass its value. Scalars,
    /// `String`, and the `Option` / `Result` carriers are the shapes a
    /// callee rebinds wholesale through the reference, so the caller hands
    /// over the slot and reloads from it after the call.
    ///
    /// The local's type answers only for an operand the checker left
    /// unresolved: a handle-backed container (`Set`, `Deque`, `Stack`, an
    /// opaque runtime handle) lives in an `i64`-shaped local, and reading
    /// that local as the operand's type would take the address of a handle
    /// slot and hand the callee a pointer where it expects the handle.
    /// True for a value whose storage is the slots themselves - a user
    /// struct, a tuple, a fixed array - so a place of this type is read by
    /// copying it and a reference to it must be the place's address.
    pub(crate) fn inline_aggregate_ty(&self, ty: Ty) -> bool {
        use gossamer_types::TyKind;
        match self.tcx.kind_of(ty) {
            TyKind::Tuple(_) | TyKind::Array { .. } => true,
            TyKind::Adt { .. } => {
                self.tcx.is_flat_enum_ty(ty)
                    || (!self.tcx.is_rc_managed(ty)
                        && !self.tcx.is_inline_enum_ty(ty)
                        && self.struct_name_of(ty).is_some())
            }
            _ => false,
        }
    }

    pub(crate) fn mut_ref_takes_slot_address(&self, operand_ty: Ty, local_ty: Ty) -> bool {
        use gossamer_types::TyKind;
        let rebindable = |ty: Ty| {
            match self.tcx.kind_of(ty) {
                TyKind::Int(_)
                | TyKind::Float(_)
                | TyKind::Bool
                | TyKind::Char
                | TyKind::String
                | TyKind::Duration
                | TyKind::Instant => true,
                // A JSON value is replaced whole (`*doc = json::set(..)`), as
                // a `String` is, so the reference names the caller's slot.
                TyKind::JsonValue => true,
                // An `Option` / `Result` is a carrier the callee replaces
                // whole (`*o = Some(v)`), so the reference has to name the
                // caller's slot rather than a copy of the carrier. A payload
                // enum is the same shape: `*e = Variant(..)` names a new node,
                // and the caller's binding has to end up holding that node. A
                // fieldless enum is a discriminant word, rebound as an
                // integer is.
                _ if self.tcx.mut_ref_names_variable(ty) => true,
                TyKind::Adt { def, .. } => {
                    def.local == u32::MAX
                        || def.local == u32::MAX - 1
                        || self
                            .tcx
                            .enum_variant_tys(*def)
                            .is_some_and(|variants| variants.iter().all(Vec::is_empty))
                }
                _ => false,
            }
        };
        // A function bound to a variable is held as a callable value, which the
        // variable's own type says.
        if matches!(
            self.tcx.kind_of(operand_ty),
            TyKind::Var(_) | TyKind::FnPtr(_) | TyKind::FnDef { .. }
        ) {
            rebindable(local_ty)
        } else {
            rebindable(operand_ty)
        }
    }

    /// Element type of a `Vec<T>` / `[T]` / `[T; N]` receiver, peeling any
    /// leading references. `None` when `ty` is not a sequence.
    pub(crate) fn seq_elem_of(&self, ty: Ty) -> Option<Ty> {
        use gossamer_types::TyKind;
        let mut cur = ty;
        while let TyKind::Ref { inner, .. } = self.tcx.kind_of(cur) {
            cur = *inner;
        }
        match self.tcx.kind_of(cur) {
            TyKind::Vec(e) | TyKind::Slice(e) => Some(*e),
            TyKind::Array { elem, .. } => Some(*elem),
            // Iterator state yields the sequence's element, so a consumer
            // recovering an element type from its receiver reaches the same
            // answer whether it holds the sequence or a walk over it.
            TyKind::Iterator(e) | TyKind::Range(e) => Some(*e),
            _ => None,
        }
    }

    pub(crate) fn first_generic_of(&self, ty: Ty) -> Option<Ty> {
        use gossamer_types::{GenericArg, TyKind};
        let mut cur = ty;
        loop {
            match self.tcx.kind_of(cur) {
                TyKind::Ref { inner, .. } => cur = *inner,
                TyKind::Adt { substs, .. } => {
                    for arg in substs.as_slice() {
                        if let GenericArg::Type(t) = arg {
                            return Some(*t);
                        }
                    }
                    return None;
                }
                _ => return None,
            }
        }
    }

    pub(crate) fn second_generic_of(&self, ty: Ty) -> Option<Ty> {
        use gossamer_types::{GenericArg, TyKind};
        let mut cur = ty;
        loop {
            match self.tcx.kind_of(cur) {
                TyKind::Ref { inner, .. } => cur = *inner,
                TyKind::Adt { substs, .. } => {
                    let types: Vec<Ty> = substs
                        .as_slice()
                        .iter()
                        .filter_map(|arg| match arg {
                            GenericArg::Type(t) => Some(*t),
                            GenericArg::Const(_) | GenericArg::ConstParam(_) => None,
                        })
                        .collect();
                    return types.get(1).copied();
                }
                _ => return None,
            }
        }
    }

    pub(crate) fn option_adt_ty(&mut self) -> Ty {
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX - 1),
            substs: gossamer_types::Substs::new(),
        })
    }

    pub(crate) fn option_tuple3_i64_i64_str_ty(&mut self) -> Ty {
        let i = self.tcx.int_ty(gossamer_types::IntTy::I64);
        let s = self.tcx.string_ty();
        let tup = self
            .tcx
            .intern(gossamer_types::TyKind::Tuple(vec![i, i, s]));
        let substs = gossamer_types::Substs::from_types([tup]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX - 1),
            substs,
        })
    }

    pub(crate) fn option_string_ty(&mut self) -> Ty {
        let s = self.tcx.string_ty();
        let substs = gossamer_types::Substs::from_types([s]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX - 1),
            substs,
        })
    }

    pub(crate) fn option_vec_option_string_ty(&mut self) -> Ty {
        let opt_s = self.option_string_ty();
        let v = self.tcx.intern(gossamer_types::TyKind::Vec(opt_s));
        let substs = gossamer_types::Substs::from_types([v]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX - 1),
            substs,
        })
    }

    pub(crate) fn option_vec_u8_ty(&mut self) -> Ty {
        let u8_ty = self.tcx.int_ty(gossamer_types::IntTy::U8);
        let v = self.tcx.intern(gossamer_types::TyKind::Vec(u8_ty));
        let substs = gossamer_types::Substs::from_types([v]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX - 1),
            substs,
        })
    }

    /// Static MIR type of a field on an opaque runtime-kind struct
    /// (`http::Request` / `http::Response` / `errors::Error`). The
    /// checker leaves these fields as inference Vars (the structs are
    /// checker-opaque; `Request` cannot be name-pinned because the
    /// legacy client builder struct shares the name), so method
    /// dispatch on a field expression must consult the same table the
    /// `lower_field_access` accessors use or `.len()` on `r.query`
    /// lands on the len-prefixed reader and dereferences a c-string.
    pub(crate) fn runtime_field_static_ty(&mut self, kind: &str, field: &str) -> Option<Ty> {
        let str_pair_vec = |b: &mut Self| {
            let s = b.tcx.string_ty();
            let tup = b.tcx.intern(gossamer_types::TyKind::Tuple(vec![s, s]));
            b.tcx.intern(gossamer_types::TyKind::Vec(tup))
        };
        let u8_vec = |b: &mut Self| {
            let u8_ty = b.tcx.int_ty(gossamer_types::IntTy::U8);
            b.tcx.intern(gossamer_types::TyKind::Vec(u8_ty))
        };
        match (kind, field) {
            ("http::Request", "method" | "path" | "query" | "body")
            | ("http::Response", "body" | "content_type" | "location")
            | ("errors::Error", "message") => Some(self.tcx.string_ty()),
            ("http::Request" | "http::Response", "headers") => Some(str_pair_vec(self)),
            ("http::Request", "raw_body") | ("http::Response", "raw_bytes") => Some(u8_vec(self)),
            ("http::Response", "status") => Some(self.tcx.int_ty(gossamer_types::IntTy::I64)),
            _ => None,
        }
    }

    /// `Vec<(String, String)>` - ordered string key/value pairs, the
    /// shape of `http::Request`/`Response` headers and the
    /// `http::cookie::parse_cookie_header` result.
    pub(crate) fn string_pair_vec_ty(&mut self) -> Ty {
        let s = self.tcx.string_ty();
        let tup = self.tcx.intern(gossamer_types::TyKind::Tuple(vec![s, s]));
        self.tcx.intern(gossamer_types::TyKind::Vec(tup))
    }

    pub(crate) fn option_vec_string_ty(&mut self) -> Ty {
        let s = self.tcx.string_ty();
        let v = self.tcx.intern(gossamer_types::TyKind::Vec(s));
        let substs = gossamer_types::Substs::from_types([v]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX - 1),
            substs,
        })
    }

    /// `Option<errors::Error>`, what `Error::cause` answers.
    pub(crate) fn option_error_adt_ty(&mut self) -> Ty {
        let error = self.tcx.dyn_error_ty();
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX - 1),
            substs: gossamer_types::Substs::from_types([error]),
        })
    }

    pub(crate) fn option_string_adt_ty(&mut self) -> Ty {
        let s = self.tcx.string_ty();
        let substs = gossamer_types::Substs::from_types([s]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX - 1),
            substs,
        })
    }

    /// `Option<(String, String)>` sentinel Adt - the packed shape the
    /// `gos_rt_http_request_basic_auth` / `decode_basic_auth` /
    /// `gos_rt_str_split_once` family return.
    pub(crate) fn option_pair_string_adt_ty(&mut self) -> Ty {
        let s = self.tcx.string_ty();
        let tup = self.tcx.intern(gossamer_types::TyKind::Tuple(vec![s, s]));
        let substs = gossamer_types::Substs::from_types([tup]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX - 1),
            substs,
        })
    }

    pub(crate) fn option_i64_adt_ty(&mut self) -> Ty {
        let i = self.tcx.int_ty(gossamer_types::IntTy::I64);
        let substs = gossamer_types::Substs::from_types([i]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX - 1),
            substs,
        })
    }

    pub(crate) fn option_f64_adt_ty(&mut self) -> Ty {
        let f = self.tcx.float_ty(gossamer_types::FloatTy::F64);
        let substs = gossamer_types::Substs::from_types([f]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX - 1),
            substs,
        })
    }

    /// `Option<payload>`.
    pub(crate) fn option_adt_of(&mut self, payload: Ty) -> Ty {
        let substs = gossamer_types::Substs::from_types([payload]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX - 1),
            substs,
        })
    }

    pub(crate) fn option_bool_adt_ty(&mut self) -> Ty {
        let b = self.tcx.bool_ty();
        let substs = gossamer_types::Substs::from_types([b]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX - 1),
            substs,
        })
    }

    /// `Result<http::Response, errors::Error>` with the Ok payload
    /// pinned to the sentinel Response Adt (`u32::MAX - 5`) so field
    /// projections resolve via `stdlib_struct_shapes`. Same shape as
    /// the `http::get` / `http::request` free-call destinations.
    /// The sentinel `http::Response` type, a counted runtime handle.
    pub(crate) fn response_adt_ty(&mut self) -> Ty {
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX - 5),
            substs: gossamer_types::Substs::new(),
        })
    }

    /// The sentinel `http::Request` type, a counted runtime handle.
    pub(crate) fn request_adt_ty(&mut self) -> Ty {
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX - 24),
            substs: gossamer_types::Substs::new(),
        })
    }

    pub(crate) fn result_response_error_adt_ty(&mut self) -> Ty {
        let resp = self.response_adt_ty();
        let e = self.tcx.dyn_error_ty();
        let substs = gossamer_types::Substs::from_types([resp, e]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX),
            substs,
        })
    }

    pub(crate) fn result_string_error_adt_ty(&mut self) -> Ty {
        let s = self.tcx.string_ty();
        let e = self.tcx.dyn_error_ty();
        let substs = gossamer_types::Substs::from_types([s, e]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX),
            substs,
        })
    }

    pub(crate) fn result_vec_u8_error_ty(&mut self) -> Ty {
        let u8_ty = self.tcx.int_ty(gossamer_types::IntTy::U8);
        let vec = self.tcx.intern(gossamer_types::TyKind::Vec(u8_ty));
        let e = self.tcx.dyn_error_ty();
        let substs = gossamer_types::Substs::from_types([vec, e]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX),
            substs,
        })
    }

    /// `Result<inner, errors::Error>` for an arbitrary Ok type.
    pub(crate) fn result_of(&mut self, inner: Ty) -> Ty {
        let e = self.tcx.dyn_error_ty();
        let substs = gossamer_types::Substs::from_types([inner, e]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX),
            substs,
        })
    }

    /// `Result<ok, err>` for an arbitrary error type - the shape
    /// `binary_search` answers, whose `Err` carries an insertion index
    /// rather than a diagnostic.
    pub(crate) fn result_adt_of(&mut self, ok: Ty, err: Ty) -> Ty {
        let substs = gossamer_types::Substs::from_types([ok, err]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX),
            substs,
        })
    }

    /// The x509 `CertInfo` leaf tuple: `(String, String, [u8], i64,
    /// i64, [String], [u8])`.
    pub(crate) fn tuple_cert_info_ty(&mut self) -> Ty {
        let s = self.tcx.string_ty();
        let i = self.tcx.int_ty(gossamer_types::IntTy::I64);
        let u8_ty = self.tcx.int_ty(gossamer_types::IntTy::U8);
        let vec_u8 = self.tcx.intern(gossamer_types::TyKind::Vec(u8_ty));
        let vec_str = self.tcx.intern(gossamer_types::TyKind::Vec(s));
        self.tcx.intern(gossamer_types::TyKind::Tuple(vec![
            s, s, vec_u8, i, i, vec_str, vec_u8,
        ]))
    }

    /// The `fs::metadata` leaf tuple `(size: i64, is_file: bool,
    /// is_dir: bool, is_symlink: bool, readonly: bool,
    /// modified_unix_ms: i64)`. Field order matches the VM's
    /// `fs::Metadata` struct.
    pub(crate) fn tuple_fs_metadata_ty(&mut self) -> Ty {
        let i = self.tcx.int_ty(gossamer_types::IntTy::I64);
        let b = self.tcx.bool_ty();
        self.tcx
            .intern(gossamer_types::TyKind::Tuple(vec![i, b, b, b, b, i]))
    }

    /// The `fs::read_dir` leaf tuple `(name, path, is_file, is_dir,
    /// is_symlink, size, modified_ms)`.
    pub(crate) fn tuple_dir_entry_ty(&mut self) -> Ty {
        let s = self.tcx.string_ty();
        let i = self.tcx.int_ty(gossamer_types::IntTy::I64);
        let b = self.tcx.bool_ty();
        self.tcx
            .intern(gossamer_types::TyKind::Tuple(vec![s, s, b, b, b, i, i]))
    }

    /// The `process::run` leaf tuple `(stdout, stderr, code)`.
    pub(crate) fn tuple_process_output_ty(&mut self) -> Ty {
        let s = self.tcx.string_ty();
        let i = self.tcx.int_ty(gossamer_types::IntTy::I64);
        self.tcx
            .intern(gossamer_types::TyKind::Tuple(vec![s, s, i]))
    }

    /// The archive entry leaf tuple `(String, [u8], bool)`.
    pub(crate) fn tuple_entry_ty(&mut self) -> Ty {
        let s = self.tcx.string_ty();
        let u8_ty = self.tcx.int_ty(gossamer_types::IntTy::U8);
        let vec_u8 = self.tcx.intern(gossamer_types::TyKind::Vec(u8_ty));
        let b = self.tcx.bool_ty();
        self.tcx
            .intern(gossamer_types::TyKind::Tuple(vec![s, vec_u8, b]))
    }

    /// The tuple type `(String, [u8])`.
    pub(crate) fn tuple_str_bytes_ty(&mut self) -> Ty {
        let s = self.tcx.string_ty();
        let u8_ty = self.tcx.int_ty(gossamer_types::IntTy::U8);
        let vec_u8 = self.tcx.intern(gossamer_types::TyKind::Vec(u8_ty));
        self.tcx
            .intern(gossamer_types::TyKind::Tuple(vec![s, vec_u8]))
    }

    pub(crate) fn result_pair_i64_error_ty(&mut self) -> Ty {
        let i = self.tcx.int_ty(gossamer_types::IntTy::I64);
        let tup = self.tcx.intern(gossamer_types::TyKind::Tuple(vec![i, i]));
        let e = self.tcx.dyn_error_ty();
        let substs = gossamer_types::Substs::from_types([tup, e]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX),
            substs,
        })
    }

    pub(crate) fn result_vec_vec_string_error_ty(&mut self) -> Ty {
        let s = self.tcx.string_ty();
        let inner = self.tcx.intern(gossamer_types::TyKind::Vec(s));
        let outer = self.tcx.intern(gossamer_types::TyKind::Vec(inner));
        let e = self.tcx.dyn_error_ty();
        let substs = gossamer_types::Substs::from_types([outer, e]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX),
            substs,
        })
    }

    pub(crate) fn result_vec_string_error_ty(&mut self) -> Ty {
        let s = self.tcx.string_ty();
        let vec = self.tcx.intern(gossamer_types::TyKind::Vec(s));
        let e = self.tcx.dyn_error_ty();
        let substs = gossamer_types::Substs::from_types([vec, e]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX),
            substs,
        })
    }

    pub(crate) fn flag_set_ty(&mut self) -> Ty {
        let def = gossamer_resolve::DefId::local(u32::MAX - 21);
        self.tcx.register_def_name(def, "flag::Set");
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def,
            substs: gossamer_types::Substs::new(),
        })
    }

    /// Element type of a `Vec<T>` / `[T]` receiver (peeling a leading
    /// `&` borrow), falling back to `i64` when the receiver is not a
    /// vec/slice. Lets the safe Vec helpers (`slice` / `insert` /
    /// `remove`) carry the receiver's real element type into their
    /// `Result` so a `Vec<String>` result indexes as strings rather than
    /// reading the heap pointer back as an i64.
    pub(crate) fn vec_receiver_elem_ty(&mut self, recv: Ty) -> Ty {
        use gossamer_types::TyKind;
        let mut t = recv;
        if let TyKind::Ref { inner, .. } = self.tcx.kind_of(t) {
            t = *inner;
        }
        match self.tcx.kind_of(t) {
            TyKind::Vec(e) | TyKind::Slice(e) => *e,
            _ => self.tcx.int_ty(gossamer_types::IntTy::I64),
        }
    }

    /// True when a value of `ty` is a block of flat slots addressed in
    /// place - a struct, tuple, or fixed array - rather than a single word.
    ///
    /// A scalar, a `String`, an `Option` / `Result` carrier, an inline enum,
    /// and every opaque runtime handle (`Map`, `Set`, `fs::File`, a socket)
    /// are one word each, `http::Response` included, whose fields are read
    /// through runtime calls.
    pub(crate) fn is_inline_slot_block(&self, ty: Ty) -> bool {
        use gossamer_types::TyKind;
        let mut t = ty;
        while let TyKind::Ref { inner, .. } = self.tcx.kind_of(t) {
            t = *inner;
        }
        match self.tcx.kind_of(t) {
            TyKind::Tuple(_) | TyKind::Array { .. } => true,
            TyKind::Adt { def, .. } => {
                def.local != u32::MAX
                    && def.local != u32::MAX - 1
                    && !self.tcx.is_inline_enum_ty(t)
                    && !self.tcx.is_managed_handle(t)
                    && self.tcx.struct_field_tys(*def).is_some()
            }
            _ => false,
        }
    }

    /// `Result<Vec<json::Value>, errors::Error>` - the shape
    /// `gos_rt_yaml_parse_all` returns (one `json::Value` handle per
    /// document in a multi-document YAML stream).
    pub(crate) fn result_vec_json_value_error_ty(&mut self) -> Ty {
        let jv = self.tcx.json_value_ty();
        let vec = self.tcx.intern(gossamer_types::TyKind::Vec(jv));
        let e = self.tcx.dyn_error_ty();
        let substs = gossamer_types::Substs::from_types([vec, e]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX),
            substs,
        })
    }

    pub(crate) fn result_unit_error_adt_ty(&mut self) -> Ty {
        let u = self.tcx.unit();
        let e = self.tcx.dyn_error_ty();
        let substs = gossamer_types::Substs::from_types([u, e]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX),
            substs,
        })
    }

    /// `Result<ok, String>` - the shape `gos_rt_join` produces (Ok
    /// value, or Err panic message as a String).
    pub(crate) fn result_payload_string_error_ty(&mut self, ok: Ty) -> Ty {
        let s = self.tcx.string_ty();
        let substs = gossamer_types::Substs::from_types([ok, s]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX),
            substs,
        })
    }

    /// `Result<ok, errors::Error>`.
    /// `regex::Pattern`, the counted handle a compiled pattern travels as.
    pub(crate) fn regex_pattern_ty(&mut self) -> Ty {
        let def = gossamer_resolve::DefId::local(u32::MAX - 26);
        self.tcx.register_def_name(def, "regex::Pattern");
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def,
            substs: gossamer_types::Substs::new(),
        })
    }

    pub(crate) fn result_payload_error_ty(&mut self, ok: Ty) -> Ty {
        let e = self.tcx.dyn_error_ty();
        let substs = gossamer_types::Substs::from_types([ok, e]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX),
            substs,
        })
    }

    pub(crate) fn result_i64_error_adt_ty(&mut self) -> Ty {
        let i = self.tcx.int_ty(gossamer_types::IntTy::I64);
        let e = self.tcx.dyn_error_ty();
        let substs = gossamer_types::Substs::from_types([i, e]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX),
            substs,
        })
    }

    /// `Result<u64, errors::Error>`, the answer of an unsigned parse.
    pub(crate) fn result_u64_error_adt_ty(&mut self) -> Ty {
        let u = self.tcx.int_ty(gossamer_types::IntTy::U64);
        let e = self.tcx.dyn_error_ty();
        let substs = gossamer_types::Substs::from_types([u, e]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX),
            substs,
        })
    }

    pub(crate) fn result_f64_error_adt_ty(&mut self) -> Ty {
        let f = self.tcx.float_ty(gossamer_types::FloatTy::F64);
        let e = self.tcx.dyn_error_ty();
        let substs = gossamer_types::Substs::from_types([f, e]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX),
            substs,
        })
    }

    pub(crate) fn result_bool_error_adt_ty(&mut self) -> Ty {
        let b = self.tcx.bool_ty();
        let e = self.tcx.dyn_error_ty();
        let substs = gossamer_types::Substs::from_types([b, e]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX),
            substs,
        })
    }

    pub(crate) fn result_json_value_error_adt_ty(&mut self) -> Ty {
        let j = self.tcx.json_value_ty();
        let e = self.tcx.dyn_error_ty();
        let substs = gossamer_types::Substs::from_types([j, e]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX),
            substs,
        })
    }

    pub(crate) fn option_json_value_adt_ty(&mut self) -> Ty {
        let j = self.tcx.json_value_ty();
        let substs = gossamer_types::Substs::from_types([j]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX - 1),
            substs,
        })
    }

    pub(crate) fn option_json_array_adt_ty(&mut self) -> Ty {
        let j = self.tcx.json_value_ty();
        let vec_ty = self.tcx.intern(gossamer_types::TyKind::Vec(j));
        let substs = gossamer_types::Substs::from_types([vec_ty]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX - 1),
            substs,
        })
    }

    pub(crate) fn option_string_vec_adt_ty(&mut self) -> Ty {
        let s = self.tcx.string_ty();
        let vec_ty = self.tcx.intern(gossamer_types::TyKind::Vec(s));
        let substs = gossamer_types::Substs::from_types([vec_ty]);
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX - 1),
            substs,
        })
    }

    /// True when an `iter()` receiver is a `HashMap` / `BTreeMap` (both
    /// `TyKind::HashMap`) or a `HashSet`. Such receivers must NOT be peeled
    /// to drive the for-loop: their handle is not a `GosVec`, and a map's
    /// `.iter()` yields `(K, V)` PAIRS, not the receiver's element type -
    /// so iteration must run over the runtime snapshot Vec the method
    /// produces (with the element type from the `.iter()` result), not the
    /// receiver. (`HashMap` is not a named Adt, so `runtime_kind_from_ty`
    /// returns `None` for it - this checks the kind directly.)
    /// Whether `receiver.iter()` walks the receiver's own elements, so a loop
    /// over it can walk the receiver directly: a sequence, or a receiver whose
    /// type lowering left unresolved. Any other type's `iter()` (an `Option`'s,
    /// a user type's) answers a sequence of its own, which the loop walks.
    pub(crate) fn iter_walks_its_receiver(&self, receiver: &gossamer_hir::HirExpr) -> bool {
        use gossamer_types::TyKind;
        let mut cur = self
            .receiver_local_from_path(receiver)
            .map_or(receiver.ty, |local| self.locals[local.0 as usize].ty);
        while let TyKind::Ref { inner, .. } = self.tcx.kind_of(cur) {
            cur = *inner;
        }
        matches!(
            self.tcx.kind_of(cur),
            TyKind::Vec(_)
                | TyKind::Slice(_)
                | TyKind::Array { .. }
                | TyKind::Var(_)
                | TyKind::Error
                | TyKind::Param { .. }
                | TyKind::Projection { .. }
        )
    }

    pub(crate) fn receiver_is_map_or_set(&self, receiver: &gossamer_hir::HirExpr) -> bool {
        use gossamer_types::TyKind;
        let mut cur = receiver.ty;
        while let TyKind::Ref { inner, .. } = self.tcx.kind_of(cur) {
            cur = *inner;
        }
        matches!(self.tcx.kind_of(cur), TyKind::HashMap { .. })
            || matches!(
                self.runtime_kind_from_ty(receiver.ty),
                Some("collections::HashSet" | "collections::BTreeSet")
            )
    }

    /// Recovers the runtime-kind tag of an opaque-handle stdlib type from
    /// the receiver's *type* when the construction-site tag was lost - e.g.
    /// a `HashSet<String>` flowing in as a function parameter or out as a
    /// return value carries no `local_runtime_kind` entry, so method
    /// dispatch on it would miss without this fallback.
    /// The `context::Context` handle type, as the checker's sentinel Adt,
    /// so a `request.context` read carries the identity its methods
    /// dispatch on.
    pub(crate) fn context_handle_ty(&mut self) -> Ty {
        let def = gossamer_resolve::DefId::local(u32::MAX - 11);
        self.tcx.register_def_name(def, "context::Context");
        self.tcx.intern(gossamer_types::TyKind::Adt {
            def,
            substs: gossamer_types::Substs::new(),
        })
    }

    pub(crate) fn runtime_kind_from_ty(&self, ty: Ty) -> Option<&'static str> {
        use gossamer_types::TyKind;
        let mut cur = ty;
        while let TyKind::Ref { inner, .. } = self.tcx.kind_of(cur) {
            cur = *inner;
        }
        // `DynError` is the type of an `errors::Error`, so it answers that
        // kind directly rather than through the rendered name below: the
        // rendered tail is `Error`, which a user type may also be called.
        if matches!(self.tcx.kind_of(cur), TyKind::DynError) {
            return Some("errors::Error");
        }
        // A `std::sync` or `trace` span handle is named by its sentinel type
        // rather than by the rendered tail, which a user type may share.
        if let TyKind::Adt { def, .. } = self.tcx.kind_of(cur)
            && def.local >= u32::MAX - 64
            && let Some(kind) = self.tcx.def_name(*def).and_then(sentinel_runtime_kind)
        {
            return Some(kind);
        }
        // A type the program declares is never a runtime handle, whatever it
        // is called: its methods are its own.
        if matches!(self.tcx.kind_of(cur), TyKind::Adt { def, .. } if def.local < u32::MAX - 64) {
            return None;
        }
        let rendered = gossamer_types::printer::render_ty(self.tcx, cur);
        match gossamer_types::printer::declared_name(&rendered) {
            "Set" => Some("collections::HashSet"),
            "BTreeSet" => Some("collections::BTreeSet"),
            "Map" => Some("collections::HashMap"),
            "BTreeMap" => Some("collections::HashMap"),
            "Deque" => Some("collections::VecDeque"),
            "Queue" => Some("collections::VecQueue"),
            "Stack" => Some("collections::VecStack"),
            // A `sync::AtomicBool` reaching a method call by parameter
            // (no local construction to tag) still routes `load`/`store`
            // to the bool-typed shims.
            "AtomicBool" => Some("sync::AtomicBool"),
            "AtomicI32" => Some("sync::AtomicI32"),
            // A `context::Context` passed as a parameter (the canonical
            // request-propagation shape) carries no construction tag, so
            // its `is_cancelled` / `cancel` / `done` / `done_chan` calls
            // route through the type here.
            "Context" => Some("context::Context"),
            // `sync::Once` / `sync::RwLock` / `sync::MutexCell` reaching a
            // method call recover their handle kind from the named type;
            // their closure-taking methods route to the free lowering,
            // which is the only path that can build the env thunk.
            "Once" => Some("sync::Once"),
            "RwLock" => Some("sync::RwLock"),
            "MutexCell" => Some("sync::MutexCell"),
            // `net::TcpStream` / `TcpListener` / `UdpSocket` / `UnixStream`
            // / `UnixListener` flowing through a struct field or parameter
            // (no local construction tag) recover their handle kind from
            // the named sentinel Adt the checker now resolves the
            // annotation to, so `conn.sock.read(..)` dispatches to the
            // runtime helper instead of an undefined name-global symbol.
            // A `http::Server` passed to a goroutine as a parameter - the
            // shape `go run_server(s)` takes - carries no construction tag,
            // so its methods recover the handle kind from the named type.
            // A `Router` reaching a handler slot as a parameter - the shape
            // `go run(server, app)` takes - carries no construction tag, so
            // it recovers its handle kind from the named type and dispatches
            // through the router's own serve rather than a struct method
            // nothing declares.
            "Router" => Some("http::Router"),
            // A client read back out of a field, a cell, or a parameter carries
            // no construction tag either.
            "Client" => Some("http::Client"),
            "ClientBuilder" => Some("http::ClientBuilder"),
            "ResponseStream" => Some("http::ResponseStream"),
            "Server" => Some("http::Server"),
            "TcpStream" => Some("net::TcpStream"),
            "TcpListener" => Some("net::TcpListener"),
            "UdpSocket" => Some("net::UdpSocket"),
            "UnixStream" => Some("net::UnixStream"),
            "UnixListener" => Some("net::UnixListener"),
            "File" => Some("fs::File"),
            "OpenOptions" => Some("fs::OpenOptions"),
            "Stream" => Some("io::Stream"),
            "Notifier" => Some("signal::Notifier"),
            _ => None,
        }
    }

    pub(crate) fn expr_runtime_kind(&self, expr: &HirExpr) -> Option<&'static str> {
        let HirExprKind::MethodCall { receiver, name, .. } = &expr.kind else {
            return None;
        };
        let receiver_kind = self
            .receiver_local_from_path(receiver)
            .and_then(|l| self.local_runtime_kind.get(&l).copied())
            .or_else(|| self.expr_runtime_kind(receiver))?;
        match (receiver_kind, name.name.as_str()) {
            ("http::Client", "get" | "post" | "put" | "options" | "delete" | "head") => {
                Some("http::Request")
            }
            // Configured-policy request entry points yield the same
            // packed Result<Response, errors::Error> as `.send()`.
            ("http::Client", "request" | "request_bytes") => Some("http::SendResult"),
            ("http::ClientBuilder", "max_redirects" | "timeout_ms" | "cookie_jar" | "proxy") => {
                Some("http::ClientBuilder")
            }
            ("http::ClientBuilder", "build") => Some("http::Client"),
            ("http::Request", "header" | "body") => Some("http::Request"),
            // `.send()` yields `Result<Response, errors::Error>` -
            // a dedicated tag so chained `.map_err(..)` / `.map(..)`
            // route through the result helpers instead of the
            // identity copy.
            ("http::Request", "send") => Some("http::SendResult"),
            ("http::Middleware", "serve") => Some("http::Response"),
            _ => None,
        }
    }

    /// True when `expr` is a chained `.send()` whose result is the
    /// packed `Result<Response, errors::Error>` - the HIR type is an
    /// inference Var there, so result-combinator dispatch consults
    /// this structural probe as a fallback.
    pub(crate) fn expr_is_send_result(&self, expr: &HirExpr) -> bool {
        self.expr_runtime_kind(expr) == Some("http::SendResult")
    }

    /// Payload field types of `variant` as a value of `scrut_ty` holds them.
    ///
    /// A generic enum declares its payloads over its own type parameters, and
    /// the value's type names the arguments this use gives them. The enum's
    /// parameter positions are not the reading body's: in a non-generic body
    /// they name nothing, and in a generic one they may name a different
    /// parameter. A binding takes the instantiated type so its value
    /// representation is the one the payload was stored with.
    /// [`Self::placed_variant_tys`] gives the types payloads are laid out by.
    pub(crate) fn instantiated_variant_field_tys(
        &mut self,
        scrut_ty: Ty,
        enum_name: &str,
        variant: &str,
    ) -> Option<Vec<Ty>> {
        use gossamer_types::{GenericArg, TyKind};
        let declared = self.enums.field_tys_of(enum_name, variant)?;
        let mut cur = scrut_ty;
        while let TyKind::Ref { inner, .. } = self.tcx.kind_of(cur) {
            cur = *inner;
        }
        let TyKind::Adt { def, substs } = self.tcx.kind_of(cur).clone() else {
            return Some(declared);
        };
        if substs.is_empty() || self.tcx.enum_variant_names(def).is_none() {
            return Some(declared);
        }
        // An argument inference left open says nothing about the payload, so
        // its position keeps the declared parameter.
        let subst_tys: Vec<Option<Ty>> = substs
            .as_slice()
            .iter()
            .map(|arg| match arg {
                GenericArg::Type(t)
                    if !matches!(self.tcx.kind_of(*t), TyKind::Var(_) | TyKind::Error) =>
                {
                    Some(*t)
                }
                _ => None,
            })
            .collect();
        Some(
            declared
                .into_iter()
                .map(|t| crate::monomorph::subst_param_ty(self.tcx, t, &subst_tys))
                .collect(),
        )
    }

    /// Byte offset of each payload field within a heap enum node's slot slab.
    ///
    /// A field occupies its declared slot width, the way a struct field does,
    /// so a two-word `Option` / `Result` / inline-enum field keeps both its
    /// discriminant and its payload word. Every other field is one word: a
    /// multi-slot struct / tuple / array payload is stored as the pointer to
    /// its box, and a field whose declared type never resolved is read and
    /// written as a bare word.
    ///
    /// Construction and every match site must agree on these offsets, so both
    /// ends compute them from the same declared field types.
    pub(crate) fn variant_payload_offsets(&self, field_tys: &[Ty], n_fields: usize) -> Vec<i64> {
        let mut offsets = Vec::with_capacity(n_fields);
        let mut byte = 0i64;
        for i in 0..n_fields {
            offsets.push(byte);
            byte += self.payload_field_bytes(field_tys.get(i).copied());
        }
        offsets
    }

    /// Total payload bytes of a variant whose fields have these offsets.
    pub(crate) fn variant_payload_bytes(&self, field_tys: &[Ty], n_fields: usize) -> i64 {
        let byte: i64 = (0..n_fields)
            .map(|i| self.payload_field_bytes(field_tys.get(i).copied()))
            .sum();
        byte.max(8)
    }

    /// The bytes one payload field takes in an enum node: a struct, tuple, or
    /// array is stored in the node, word-aligned; a two-word `Option`,
    /// `Result`, or 128-bit integer takes two words; anything else one.
    fn payload_field_bytes(&self, ty: Option<Ty>) -> i64 {
        use gossamer_types::TyKind;
        let Some(t) =
            ty.filter(|&t| !matches!(self.tcx.kind_of(t), TyKind::Var(_) | TyKind::Error))
        else {
            return 8;
        };
        if !self.tcx.ty_contains_param(t) && self.is_inline_aggregate_payload(t) {
            return (i64::from(self.type_slot_bytes(t)) + 7) / 8 * 8;
        }
        if crate::lower::carrier_ref::is_two_word_carrier(self.tcx, t) || self.tcx.is_wide_int(t) {
            16
        } else {
            8
        }
    }

    /// Whether a payload of type `ty` is a struct, tuple, or array stored in
    /// the enum node itself: one wider than a word, or one holding strings,
    /// vectors, or other counted values.
    pub(crate) fn is_inline_aggregate_payload(&self, ty: Ty) -> bool {
        self.is_aggregate_payload(ty)
            && !self.tcx.is_payload_enum(ty)
            && (self.type_slot_bytes(ty) > 8 || !self.aggr_child_entries(ty).is_empty())
    }

    /// Whether field `i` of a variant whose declared field types are
    /// `declared` is a struct, tuple, or array stored in the node. A field
    /// declared as a type parameter takes one word, whatever fills it.
    pub(crate) fn declared_inline_payload(&self, declared: &[Ty], i: usize) -> bool {
        declared
            .get(i)
            .is_some_and(|&t| !self.tcx.ty_contains_param(t) && self.is_inline_aggregate_payload(t))
    }

    /// The type that places a payload declared as `declared` whose type in this
    /// instance is `actual`. A type parameter's payload takes one word, or two
    /// when an `Option`, a `Result`, or a 128-bit integer fills it.
    pub(crate) fn placed_payload_ty(&self, declared: Ty, actual: Ty) -> Ty {
        let two_words = |ty| {
            crate::lower::carrier_ref::is_two_word_carrier(self.tcx, ty) || self.tcx.is_wide_int(ty)
        };
        if self.tcx.ty_contains_param(declared) && (two_words(declared) || two_words(actual)) {
            actual
        } else {
            declared
        }
    }

    /// The types that place the payload of `variant` in a node of `enum_ty`:
    /// the declared ones, with a two-word value a type parameter stands for
    /// spelled as itself.
    pub(crate) fn placed_variant_tys(
        &mut self,
        enum_ty: Ty,
        enum_name: &str,
        variant: &str,
    ) -> Option<Vec<Ty>> {
        let declared = self.enums.field_tys_of(enum_name, variant)?;
        let Some(actual) = self.instantiated_variant_field_tys(enum_ty, enum_name, variant) else {
            return Some(declared);
        };
        Some(
            declared
                .iter()
                .enumerate()
                .map(|(i, &ty)| {
                    actual
                        .get(i)
                        .map_or(ty, |&actual| self.placed_payload_ty(ty, actual))
                })
                .collect(),
        )
    }

    /// Whether a payload declared as `declared`, over the enum's type
    /// parameters, is stored as the address of a box when its type is `actual`.
    pub(crate) fn parameter_payload_is_boxed(&self, declared: Ty, actual: Ty) -> bool {
        self.tcx.ty_contains_param(declared)
            && self.is_boxable_aggregate_payload(actual)
            && (self.tcx.is_flat_enum_ty(actual) || !self.tcx.is_payload_enum(actual))
    }

    /// The child entries of an inline payload of type `ty` that starts at
    /// word `word` of the node.
    pub(crate) fn inline_payload_child_entries(&self, ty: Ty, word: i64) -> Vec<i64> {
        let mut out = Vec::new();
        self.collect_aggr_child_entries(ty, word, 0, &mut out);
        out
    }

    /// Whether `ty`'s Ok / Some payload is itself a `Result` or `Option`.
    ///
    /// A carrier is two words and does not fit the payload half, so a
    /// nested one is boxed and the payload holds its address. A reader
    /// that hands the payload back as a value must load it rather than
    /// treat the address as the carrier.
    /// Whether the carrier's payload is a `Vec` / `[T]` - the case where
    /// `unwrap_or`'s fallback is itself a heap value and only one of the two
    /// becomes the answer.
    /// Whether the carrier's payload is a `Map`, which the carrier lends
    /// rather than owns, so `unwrap_or` answers a copy.
    pub(crate) fn carrier_payload_is_map(&self, ty: Ty) -> bool {
        use gossamer_types::TyKind;
        let mut cur = ty;
        loop {
            match self.tcx.kind_of(cur) {
                TyKind::Ref { inner, .. } => cur = *inner,
                TyKind::Adt { def, substs }
                    if def.local == u32::MAX || def.local == u32::MAX - 1 =>
                {
                    return substs.types().first().is_some_and(|payload| {
                        matches!(self.tcx.kind_of(*payload), TyKind::HashMap { .. })
                    });
                }
                _ => return false,
            }
        }
    }

    pub(crate) fn carrier_payload_is_sequence(&self, ty: Ty) -> bool {
        use gossamer_types::TyKind;
        let mut cur = ty;
        loop {
            match self.tcx.kind_of(cur) {
                TyKind::Ref { inner, .. } => cur = *inner,
                TyKind::Adt { def, substs }
                    if def.local == u32::MAX || def.local == u32::MAX - 1 =>
                {
                    return substs.types().first().is_some_and(|payload| {
                        matches!(
                            self.tcx.kind_of(*payload),
                            TyKind::Vec(_) | TyKind::Slice(_)
                        )
                    });
                }
                _ => return false,
            }
        }
    }

    /// Whether the carrier's payload is a `String` - the case where
    /// `unwrap_or`'s fallback is itself a heap value and only one of the two
    /// becomes the answer.
    /// Whether the carrier's payload is a counted node (a payload-enum node or
    /// a callable's environment), whose `unwrap_or` answers a share of its own.
    pub(crate) fn carrier_payload_is_counted_node(&self, ty: Ty) -> bool {
        use gossamer_types::TyKind;
        let mut cur = ty;
        loop {
            match self.tcx.kind_of(cur) {
                TyKind::Ref { inner, .. } => cur = *inner,
                TyKind::Adt { def, substs }
                    if def.local == u32::MAX || def.local == u32::MAX - 1 =>
                {
                    return substs
                        .types()
                        .first()
                        .is_some_and(|payload| self.tcx.is_counted_node(*payload));
                }
                _ => return false,
            }
        }
    }

    pub(crate) fn carrier_payload_is_string(&self, ty: Ty) -> bool {
        use gossamer_types::TyKind;
        let mut cur = ty;
        loop {
            match self.tcx.kind_of(cur) {
                TyKind::Ref { inner, .. } => cur = *inner,
                TyKind::Adt { def, substs }
                    if def.local == u32::MAX || def.local == u32::MAX - 1 =>
                {
                    return substs.types().first().is_some_and(|payload| {
                        matches!(self.tcx.kind_of(*payload), TyKind::String)
                    });
                }
                _ => return false,
            }
        }
    }

    /// The release helper for a carrier's heap payload, or `None` when the
    /// payload owns no storage of its own.
    pub(crate) fn carrier_payload_free_helper(&self, ty: Ty) -> Option<&'static str> {
        use gossamer_types::TyKind;
        let mut cur = ty;
        loop {
            match self.tcx.kind_of(cur) {
                TyKind::Ref { inner, .. } => cur = *inner,
                TyKind::Adt { def, substs }
                    if def.local == u32::MAX || def.local == u32::MAX - 1 =>
                {
                    return substs.types().first().and_then(|payload| {
                        match self.tcx.kind_of(*payload) {
                            TyKind::String => Some("gos_rt_str_free_typed"),
                            TyKind::Vec(_) | TyKind::Slice(_) => Some("gos_rt_vec_free"),
                            _ => None,
                        }
                    });
                }
                _ => return None,
            }
        }
    }

    pub(crate) fn carrier_payload_is_carrier(&self, ty: Ty) -> bool {
        use gossamer_types::TyKind;
        let mut cur = ty;
        loop {
            match self.tcx.kind_of(cur) {
                TyKind::Ref { inner, .. } => cur = *inner,
                TyKind::Adt { def, substs }
                    if def.local == u32::MAX || def.local == u32::MAX - 1 =>
                {
                    return substs
                        .types()
                        .first()
                        .is_some_and(|payload| self.is_result_or_option_adt(*payload));
                }
                _ => return false,
            }
        }
    }

    pub(crate) fn is_result_or_option_adt(&self, ty: Ty) -> bool {
        use gossamer_types::TyKind;
        let mut cur = ty;
        loop {
            match self.tcx.kind_of(cur) {
                TyKind::Ref { inner, .. } => cur = *inner,
                TyKind::Adt { def, .. } => {
                    return def.local == u32::MAX || def.local == u32::MAX - 1;
                }
                _ => return false,
            }
        }
    }

    /// True for the Option sentinel Adt specifically (ref-transparent).
    pub(crate) fn is_option_adt(&self, ty: Ty) -> bool {
        use gossamer_types::TyKind;
        let mut cur = ty;
        loop {
            match self.tcx.kind_of(cur) {
                TyKind::Ref { inner, .. } => cur = *inner,
                TyKind::Adt { def, .. } => return def.local == u32::MAX - 1,
                _ => return false,
            }
        }
    }

    /// True when `ty` lowers to the 2-word by-value enum
    /// representation (sentinel Result/Option Adt or an inline user
    /// enum). Payloads of this shape are heap-copied at
    /// `gos_rt_result_new` and must be extracted through
    /// `gos_rt_result_payload_i128`, not the scalar extractor.
    pub(crate) fn is_by_value_enum_ty(&self, ty: Ty) -> bool {
        use gossamer_types::TyKind;
        matches!(
            self.tcx.kind_of(ty),
            TyKind::Adt { def, .. } if def.local == u32::MAX || def.local == u32::MAX - 1
        ) || self.tcx.is_inline_enum_ty(ty)
    }

    pub(crate) fn adt_generic_at(&self, ty: Ty, idx: usize) -> Option<Ty> {
        use gossamer_types::TyKind;
        let mut cur = ty;
        loop {
            match self.tcx.kind_of(cur) {
                TyKind::Ref { inner, .. } => cur = *inner,
                TyKind::Adt { substs, .. } => {
                    return substs.types().get(idx).copied();
                }
                _ => return None,
            }
        }
    }

    /// Flat `(disc_word, payload_word)` pairs for the guarded copy-blob
    /// meta of a struct type: one pair per `Option`/`Result` field whose
    /// `Ok`/`Some` payload is a multi-slot aggregate (the shapes the LLVM
    /// backend heap-copies and stores by pointer in the payload word),
    /// recursing through multi-slot inline struct fields. Word offsets
    /// are absolute within the struct's flat slot layout.
    pub(crate) fn guarded_child_pairs(&self, ty: Ty) -> Vec<(i64, i64, i64)> {
        let mut pairs = Vec::new();
        self.collect_guarded_pairs(ty, 0, 0, &mut pairs);
        pairs
    }

    /// The discriminant under which a by-value carrier's payload word holds a
    /// copy blob: 0 for `Ok` / `Some`, 1 for `Err`, -1 for both, or `None`
    /// when neither arm's payload is one.
    ///
    /// The shape has to match what the backend actually copies. A one-field
    /// struct is a single slot and is copied like any other, so its owner keeps
    /// a share of it too.
    pub(crate) fn carrier_blob_gate(&self, ty: Ty) -> Option<i64> {
        use gossamer_types::TyKind;
        let TyKind::Adt { def, substs } = self.tcx.kind_of(ty) else {
            return None;
        };
        if def.local != u32::MAX && def.local != u32::MAX - 1 {
            return None;
        }
        let is_copy_shape = |t: Ty| {
            self.is_inline_slot_block(t)
                || self.is_result_or_option_adt(t)
                || self.tcx.is_wide_int(t)
        };
        let ok_side = substs.types().first().copied().is_some_and(is_copy_shape);
        let err_side = substs.types().get(1).copied().is_some_and(is_copy_shape);
        match (ok_side, err_side) {
            (true, true) => Some(-1),
            (true, false) => Some(0),
            (false, true) => Some(1),
            (false, false) => None,
        }
    }

    /// `ty` with each type parameter replaced by its argument in `type_args`,
    /// so a field declared as `T` reads as the type an instantiation gives it.
    /// The rebuilt type is one the program already interned wherever it holds
    /// a value of it; a shape nothing interned keeps its declared spelling.
    /// The field types of struct `def` instantiated with `substs`: the
    /// instantiation's own field table, the one its layout was built from,
    /// with associated types (`D::Conn`) resolved, else the declared fields
    /// with the type arguments substituted.
    fn instance_field_tys_of(
        &self,
        def: gossamer_resolve::DefId,
        substs: &gossamer_types::Substs,
    ) -> Option<Vec<Ty>> {
        if let Some(fields) = self.tcx.struct_fields_instance(def, substs) {
            return Some(fields.to_vec());
        }
        let type_args = crate::monomorph::subst_type_arguments(substs);
        Some(
            self.tcx
                .struct_field_tys(def)?
                .iter()
                .map(|field| self.instantiated_ty(*field, &type_args))
                .collect(),
        )
    }

    fn instantiated_ty(&self, ty: Ty, type_args: &[Option<Ty>]) -> Ty {
        use gossamer_types::TyKind;
        let rebuilt = match self.tcx.kind_of(ty).clone() {
            TyKind::Param { idx, .. } => {
                return type_args
                    .get(idx.0 as usize)
                    .copied()
                    .flatten()
                    .unwrap_or(ty);
            }
            TyKind::Vec(elem) => TyKind::Vec(self.instantiated_ty(elem, type_args)),
            TyKind::Slice(elem) => TyKind::Slice(self.instantiated_ty(elem, type_args)),
            TyKind::Array { elem, len } => TyKind::Array {
                elem: self.instantiated_ty(elem, type_args),
                len,
            },
            TyKind::Tuple(items) => TyKind::Tuple(
                items
                    .iter()
                    .map(|item| self.instantiated_ty(*item, type_args))
                    .collect(),
            ),
            TyKind::Adt { def, substs } if substs.types().len() == substs.as_slice().len() => {
                let args: Vec<Ty> = substs
                    .types()
                    .iter()
                    .map(|arg| self.instantiated_ty(*arg, type_args))
                    .collect();
                TyKind::Adt {
                    def,
                    substs: gossamer_types::Substs::from_types(args),
                }
            }
            _ => return ty,
        };
        self.tcx.interned(&rebuilt).unwrap_or(ty)
    }

    fn collect_guarded_pairs(
        &self,
        ty: Ty,
        base_word: i64,
        depth: u32,
        out: &mut Vec<(i64, i64, i64)>,
    ) {
        use gossamer_types::TyKind;
        if depth > 8 {
            return;
        }
        let field_tys: Vec<Ty> = match self.tcx.kind_of(ty) {
            TyKind::Tuple(elems) => elems.clone(),
            TyKind::Adt { def, substs } if def.local != u32::MAX && def.local != u32::MAX - 1 => {
                let Some(field_tys) = self.instance_field_tys_of(*def, substs) else {
                    return;
                };
                field_tys
            }
            TyKind::Array {
                elem,
                len: gossamer_types::ArrayLen::Concrete(len),
            } => vec![*elem; *len],
            _ => return,
        };
        let packed = self.tcx.packed_field_words(ty);
        let mut next = base_word;
        for (index, fty) in field_tys.into_iter().enumerate() {
            let fwords = i64::from(self.type_slot_bytes(fty).max(8) / 8);
            // A packed struct places each field other than a scalar at a
            // word of its own layout.
            let word = packed
                .as_ref()
                .and_then(|words| words.get(index))
                .map_or(next, |at| base_word + at);
            next += fwords;
            // An `Option` held in one word is its `Some` payload's blob, or
            // null: an unconditional pair naming that one word.
            if self.tcx.is_niche_field(ty, index) {
                out.push((-1, word, word));
                continue;
            }
            match self.tcx.kind_of(fty) {
                TyKind::Adt { def, .. } if def.local == u32::MAX || def.local == u32::MAX - 1 => {
                    // By-value `{disc, payload}` field: the payload word holds
                    // a heap-copy pointer on the arms `carrier_blob_gate`
                    // names. The runtime walk re-checks the discriminant gate
                    // and the copy-blob provenance set, so over-approximating
                    // is safe.
                    if let Some(gate) = self.carrier_blob_gate(fty) {
                        out.push((gate, word, word + 1));
                    }
                }
                TyKind::Adt { .. } | TyKind::Tuple(_) | TyKind::Array { .. }
                    if fwords > 1 || self.is_inline_aggregate_ty(fty) =>
                {
                    // Inline sub-struct, tuple, or array: its fields occupy
                    // this aggregate's slots directly. One word is enough to
                    // own something, since an `Option` field can be one.
                    self.collect_guarded_pairs(fty, word, depth + 1, out);
                }
                _ => {}
            }
        }
    }

    /// Registers the copy layout of every struct, tuple, or other wide payload
    /// an `Option` or `Result` local of this body holds. The frame releases
    /// such a payload by its layout, so one that names it only as the answer of
    /// a runtime call needs it as much as one that builds the carrier.
    pub(crate) fn ensure_carrier_payload_metas(&mut self) {
        let mut payloads: Vec<Ty> = Vec::new();
        for local in &self.locals {
            if !self.is_result_or_option_adt(local.ty) {
                continue;
            }
            if let gossamer_types::TyKind::Adt { substs, .. } = self.tcx.kind_of(local.ty) {
                payloads.extend(substs.types().iter().take(2));
            }
        }
        payloads.sort_unstable();
        payloads.dedup();
        for payload in payloads {
            if self.tcx.elem_is_addressed_aggregate(payload) && !self.ty_mentions_param(payload) {
                let _ = self.ensure_aggr_copy_meta(payload);
            }
        }
    }

    /// Gives a set, deque, or heap built in a `send` argument its type. The
    /// constructors type their result as a plain word, and the channel frees an
    /// unread value by its type.
    pub(crate) fn type_sent_table(&mut self, value: Local, ty: Ty) {
        let decl = &self.locals[value.0 as usize];
        if matches!(self.tcx.kind_of(decl.ty), gossamer_types::TyKind::Int(_))
            && self.handle_runtime_kind(ty).is_some()
        {
            self.locals[value.0 as usize].ty = ty;
        }
    }

    /// Registers the metas a carrier sent on a channel is boxed under: the
    /// channel carries a counted copy of its two words, which the receiver's
    /// release gives back.
    pub(crate) fn ensure_sent_carrier_metas(&mut self, value: Local) {
        let ty = self.locals[value.0 as usize].ty;
        if self.is_result_or_option_adt(ty) {
            let _ = self.ensure_aggr_copy_meta(ty);
            self.ensure_map_carrier_box_meta(ty);
        }
    }

    /// Registers the box meta a carrier stored as a map value is boxed under,
    /// so the box takes and gives back its share of a copy-blob payload.
    /// Registers the metas a map value of type `value` crosses an insert
    /// with: an aggregate or a two-word carrier crosses as one handle word
    /// whose counted copy owns the children the structural meta names, and a
    /// carrier's box takes the meta that walks its payload. The copy meta is
    /// also what tags the map as holding blob values.
    pub(crate) fn ensure_map_value_metas(&mut self, value: Ty) {
        let _ = self.ensure_aggr_struct_meta(value);
        if self.map_value_is_copied(value) || self.is_result_or_option_adt(value) {
            let _ = self.ensure_aggr_copy_meta(value);
        }
        self.ensure_map_carrier_box_meta(value);
    }

    pub(crate) fn ensure_map_carrier_box_meta(&mut self, value: Ty) {
        if self.is_result_or_option_adt(value) {
            let _ = self.ensure_carrier_box_meta(value);
        }
    }

    /// Registers (idempotently) the guarded meta for a counted box holding a
    /// carrier of type `ty` whose payload is a copy blob on some arm - a
    /// struct, a tuple, or another boxed carrier - and returns its symbol, or
    /// `None` when neither arm's payload is one.
    ///
    /// A carrier held by value is two words its owner reaches through the
    /// option-slot helpers, so its own copy meta stays a leaf; only the box
    /// walks the payload blob, under this symbol.
    pub(crate) fn ensure_carrier_box_meta(&mut self, ty: Ty) -> Option<String> {
        use gossamer_types::TyKind;
        let TyKind::Adt { def, substs } = self.tcx.kind_of(ty).clone() else {
            return None;
        };
        if def.local != u32::MAX && def.local != u32::MAX - 1 {
            return None;
        }
        let is_copy_shape = |t: Ty| {
            self.is_inline_slot_block(t)
                || self.is_result_or_option_adt(t)
                || self.tcx.is_wide_int(t)
        };
        let ok_side = substs.types().first().copied().is_some_and(is_copy_shape);
        let err_side = substs.types().get(1).copied().is_some_and(is_copy_shape);
        let gate = match (ok_side, err_side) {
            (true, true) => -1,
            (true, false) => 0,
            (false, true) => 1,
            (false, false) => return None,
        };
        let symbol = format!("gos_rc_meta_carrierbox_{}", ty.as_u32());
        if self.tcx.rc_meta(&symbol).is_none() {
            self.tcx.register_rc_meta(
                symbol.clone(),
                vec![gossamer_abi::rc::RC_KIND_STRUCT_GUARDED, 1, gate, 0, 1],
            );
        }
        Some(symbol)
    }

    /// Registers the guarded copy-blob meta of a fixed array whose elements
    /// hold copy blobs, so a local of it owns them as a struct of the same
    /// fields does. An array of anything else keeps no meta.
    pub(crate) fn ensure_array_copy_meta(&mut self, ty: Ty) {
        if !self.guarded_child_pairs(ty).is_empty() {
            let _ = self.ensure_aggr_copy_meta(ty);
        }
    }

    /// Registers (idempotently) the `RC_KIND_STRUCT_GUARDED` copy-blob
    /// meta for `ty` and returns its symbol, or `None` when the type has
    /// no guarded child slots (a leaf - its copies need no meta and no
    /// drop-pass walks).
    pub(crate) fn ensure_aggr_copy_meta(&mut self, ty: Ty) -> Option<String> {
        use gossamer_types::TyKind;
        // A scalar or a string is held in its own word and is never a copy
        // blob; a meta keyed on one would make every carrier of that type an
        // option holder whose payload word the slot helpers read as a pointer.
        // A 128-bit integer is the exception: it is two words, so a carrier
        // holds it in a counted copy whose address is the payload word.
        if !self.tcx.is_wide_int(ty)
            && matches!(
                self.tcx.kind_of(ty),
                TyKind::Int(_)
                    | TyKind::Float(_)
                    | TyKind::Bool
                    | TyKind::Char
                    | TyKind::Unit
                    | TyKind::String
            )
        {
            return None;
        }
        if let Some(sym) = self.tcx.aggr_copy_meta(ty) {
            return Some(sym.to_string());
        }
        let pairs = self.guarded_child_pairs(ty);
        let symbol = if pairs.is_empty() {
            // Leaf struct: its copies carry no child pointers of their
            // own, but they still need the guarded-kind meta so the
            // provenance set entry is removed at free, and so a parent's
            // guarded slot can reclaim them. One shared blob serves
            // every leaf type.
            let symbol = "gos_rc_meta_copyblob_leaf".to_string();
            self.tcx.register_rc_meta(
                symbol.clone(),
                vec![gossamer_abi::rc::RC_KIND_STRUCT_GUARDED, 0],
            );
            symbol
        } else {
            let symbol = format!("gos_rc_meta_copyblob_{}", ty.as_u32());
            let mut blob = vec![gossamer_abi::rc::RC_KIND_STRUCT_GUARDED, pairs.len() as i64];
            for (g, d, p) in &pairs {
                blob.push(*g);
                blob.push(*d);
                blob.push(*p);
            }
            self.tcx.register_rc_meta(symbol.clone(), blob);
            symbol
        };
        self.tcx.register_aggr_copy_meta(ty, symbol.clone());
        Some(symbol)
    }

    /// Encoded child entries for a by-value aggregate `ty`, recursing through
    /// inline sub-structs / tuples at absolute word offsets. Both RC-managed
    /// children (`String` / enum nodes) and `Vec` children must be named: an
    /// escaped aggregate copy owns a share of each and releases them through
    /// their respective runtime paths.
    pub(crate) fn aggr_child_entries(&self, ty: Ty) -> Vec<i64> {
        let mut out = Vec::new();
        self.collect_aggr_child_entries(ty, 0, 0, &mut out);
        out
    }

    fn collect_aggr_child_entries(&self, ty: Ty, base_word: i64, depth: u32, out: &mut Vec<i64>) {
        use gossamer_types::TyKind;
        if depth > 16 {
            return;
        }
        let carrier_entries =
            crate::lower::helpers::carrier_heap_child_entries(self.tcx, ty, base_word);
        if !carrier_entries.is_empty() {
            // A box of the carrier owns its copy-blob arm too, as a carrier
            // field's entries do: the heap entries name only the other arms.
            if let Some(gate) = self.carrier_blob_gate(ty) {
                out.push(
                    (gossamer_abi::rc::rc_child_blob_kind(gate)
                        << gossamer_abi::rc::RC_CHILD_KIND_SHIFT)
                        | (base_word + 1),
                );
            }
            out.extend(carrier_entries);
            return;
        }
        let field_tys: Vec<Ty> = match self.tcx.kind_of(ty) {
            TyKind::Adt { def, substs }
                if def.local < u32::MAX - 16 && !self.tcx.is_inline_enum_ty(ty) =>
            {
                match self.instance_field_tys_of(*def, substs) {
                    Some(fields) => fields,
                    None => return,
                }
            }
            TyKind::Tuple(elems) => elems.clone(),
            TyKind::Array { elem, len } => vec![*elem; len.to_usize()],
            _ => return,
        };
        let packed = self.tcx.packed_field_words(ty);
        let mut next = base_word;
        for (index, fty) in field_tys.into_iter().enumerate() {
            let fwords = i64::from(self.type_slot_bytes(fty).max(8) / 8);
            // A packed struct places each field other than a scalar at a
            // word of its own layout.
            let word = packed
                .as_ref()
                .and_then(|words| words.get(index))
                .map_or(next, |at| base_word + at);
            next += fwords;
            if self.tcx.is_niche_field(ty, index) {
                // An `Option` held in one word is its `Some` payload's blob,
                // or null, whatever word comes before it.
                out.push(
                    (gossamer_abi::rc::RC_CHILD_BLOB_ANY << gossamer_abi::rc::RC_CHILD_KIND_SHIFT)
                        | word,
                );
            } else if matches!(self.tcx.kind_of(fty), TyKind::Vec(_) | TyKind::Slice(_)) {
                out.push(
                    (gossamer_abi::rc::RC_CHILD_VEC << gossamer_abi::rc::RC_CHILD_KIND_SHIFT)
                        | word,
                );
            } else if matches!(self.tcx.kind_of(fty), TyKind::HashMap { .. }) {
                // A `GosMap` has no reference count, so a copy of this
                // aggregate cannot share the field's table: the blob takes a
                // clone of its own and frees it at its death.
                out.push(
                    (gossamer_abi::rc::RC_CHILD_MAP << gossamer_abi::rc::RC_CHILD_KIND_SHIFT)
                        | word,
                );
            } else if let Some(container) = crate::lower::handle_container(self.tcx, fty) {
                // A set, a deque, and a heap are held the way a map is: the
                // blob owns a store of its own and frees it at its death.
                let kind = match container {
                    crate::lower::HandleContainer::Set => gossamer_abi::rc::RC_CHILD_SET,
                    crate::lower::HandleContainer::Deque => gossamer_abi::rc::RC_CHILD_DEQUE,
                    crate::lower::HandleContainer::Heap => gossamer_abi::rc::RC_CHILD_HEAP,
                };
                out.push((kind << gossamer_abi::rc::RC_CHILD_KIND_SHIFT) | word);
            } else if let Some(kind) = crate::lower::helpers::lazy_iter_child_kind(self.tcx, fty) {
                // An iterator field holds a share of the handle, which the
                // aggregate gives back at its death.
                out.push((kind << gossamer_abi::rc::RC_CHILD_KIND_SHIFT) | word);
            } else if matches!(self.tcx.kind_of(fty), TyKind::JsonValue) {
                out.push(
                    (gossamer_abi::rc::RC_CHILD_JSON << gossamer_abi::rc::RC_CHILD_KIND_SHIFT)
                        | word,
                );
            } else if self.tcx.is_weak_ty(fty) {
                out.push(
                    (gossamer_abi::rc::RC_CHILD_WEAK << gossamer_abi::rc::RC_CHILD_KIND_SHIFT)
                        | word,
                );
            } else if self.tcx.is_rc_managed(fty) {
                out.push(
                    (gossamer_abi::rc::RC_CHILD_RC << gossamer_abi::rc::RC_CHILD_KIND_SHIFT) | word,
                );
            } else if let Some(gate) = self.carrier_blob_gate(fty) {
                out.push(
                    (gossamer_abi::rc::rc_child_blob_kind(gate)
                        << gossamer_abi::rc::RC_CHILD_KIND_SHIFT)
                        | (word + 1),
                );
                out.extend(crate::lower::helpers::carrier_heap_child_entries(
                    self.tcx, fty, word,
                ));
            } else if crate::lower::helpers::carrier_arm_child_kinds(self.tcx, fty).is_some() {
                out.extend(crate::lower::helpers::carrier_heap_child_entries(
                    self.tcx, fty, word,
                ));
            } else if matches!(
                self.tcx.kind_of(fty),
                TyKind::Tuple(_) | TyKind::Adt { .. } | TyKind::Array { .. }
            ) {
                // Inline sub-struct / tuple / array: its fields occupy these
                // slots.
                self.collect_aggr_child_entries(fty, word, depth + 1, out);
            }
        }
    }

    /// Registers the metas a channel send boxes an aggregate value under.
    ///
    /// The queue carries a counted copy of the value, and the structural meta
    /// is what makes that copy own the value's heap children: the copy takes a
    /// share of each, and the receiver's release of the copy gives them back.
    pub(crate) fn ensure_sent_aggregate_meta(&mut self, ty: Ty) {
        // An `Option` or a `Result` is boxed too, and its box owns a payload counted in place.
        let carrier = self.is_result_or_option_adt(ty)
            && crate::lower::helpers::carrier_arm_child_kinds(self.tcx, ty).is_some();
        if !carrier && !self.is_inline_aggregate_ty(ty) {
            return;
        }
        let _ = self.ensure_aggr_struct_meta(ty);
        let _ = self.ensure_aggr_copy_meta(ty);
    }

    /// Registers (idempotently) the `RC_KIND_STRUCT` child-word meta for an
    /// enum-payload box of aggregate type `ty`, returning its symbol, or
    /// `None` when the aggregate has no owning children (a scalar struct like
    /// `Point` - its box is a meta-less leaf the release walk frees directly).
    pub(crate) fn ensure_aggr_struct_meta(&mut self, ty: Ty) -> Option<String> {
        let entries = self.aggr_child_entries(ty);
        if entries.is_empty() {
            return None;
        }
        let symbol = format!("gos_rc_meta_boxaggr_{}", ty.as_u32());
        if self.tcx.rc_meta(&symbol).is_some() {
            return Some(symbol);
        }
        let kind = if self.tcx.can_join_cycle(ty) {
            gossamer_abi::rc::RC_KIND_STRUCT
        } else {
            gossamer_abi::rc::RC_KIND_STRUCT | gossamer_abi::rc::RC_KIND_ACYCLIC
        };
        let mut blob = vec![kind, 1, 0, entries.len() as i64];
        blob.extend_from_slice(&entries);
        self.tcx.register_rc_meta(symbol.clone(), blob);
        Some(symbol)
    }

    /// Builds (idempotently) the structural-equality descriptor for a heap
    /// (recursive / `Box`) user enum `ty` and returns its codegen symbol, or
    /// `None` when a field is one the walk cannot describe (a nested enum of a
    /// *different* type, or a non-scalar/non-self aggregate) - the caller then
    /// keeps pointer identity for that enum. Blob (pure `i64`, consumed by
    /// `gos_rt_enum_struct_eq`): `[num_variants]` then, per variant in
    /// declaration order, `[num_fields, kind_0, ..]`.
    pub(crate) fn ensure_enum_eq_desc(&mut self, ty: gossamer_types::Ty) -> Option<String> {
        use gossamer_types::TyKind;
        // `a == b` on heap enums often compares `&Tree`; a reference to a heap
        // enum is the same node pointer, so peel refs to reach the `Adt`.
        let mut ty = ty;
        while let TyKind::Ref { inner, .. } = self.tcx.kind_of(ty) {
            ty = *inner;
        }
        let TyKind::Adt { def, .. } = *self.tcx.kind_of(ty) else {
            return None;
        };
        // Only heap (RC-managed, non-inline 2-word) user enums reach the
        // pointer-identity path this replaces.
        if self.tcx.is_inline_enum_ty(ty) || !self.tcx.is_rc_managed(ty) {
            return None;
        }
        let symbol = format!("gos_rc_meta_enumeq_{}", ty.as_u32());
        if self.tcx.rc_meta(&symbol).is_some() {
            return Some(symbol);
        }
        let blob = self.enum_eq_blob(def, ty)?;
        self.tcx.register_rc_meta(symbol.clone(), blob);
        Some(symbol)
    }

    /// Classifies one enum-variant field for the structural-eq descriptor:
    /// `0` word (int/bool/char), `1` `f64`, `2` `String`, `3` a nested field of
    /// the same enum (recurse), `4` `Vec<Self>`, `5` `Vec<(String, Self)>`,
    /// `6` a `Vec` of integers, `bool`s, or `char`s, `7` `Vec<String>`, `8`
    /// `Vec<f64>`. `None` for anything else (a *different* nested enum, other
    /// aggregate), which makes the whole enum fall back to pointer identity.
    fn enum_eq_field_kind(
        &self,
        fty: gossamer_types::Ty,
        self_def: gossamer_resolve::DefId,
    ) -> Option<i64> {
        use gossamer_types::TyKind;
        let is_self_enum = |this: &Self, t: gossamer_types::Ty| matches!(this.tcx.kind_of(t), TyKind::Adt { def, .. } if *def == self_def);
        match self.tcx.kind_of(fty) {
            TyKind::Bool | TyKind::Char | TyKind::Int(_) => Some(0),
            TyKind::Float(_) => Some(1),
            TyKind::String => Some(2),
            TyKind::Adt { def, .. } if *def == self_def => Some(3),
            TyKind::Vec(elem) | TyKind::Slice(elem) => {
                let elem = *elem;
                if is_self_enum(self, elem) {
                    Some(4)
                } else if let TyKind::Tuple(ts) = self.tcx.kind_of(elem)
                    && ts.len() == 2
                    && matches!(self.tcx.kind_of(ts[0]), TyKind::String)
                    && is_self_enum(self, ts[1])
                {
                    Some(5)
                } else {
                    match self.tcx.kind_of(elem) {
                        TyKind::Bool | TyKind::Char | TyKind::Int(_) => Some(6),
                        TyKind::String => Some(7),
                        TyKind::Float(gossamer_types::FloatTy::F64) => Some(8),
                        _ => None,
                    }
                }
            }
            _ => None,
        }
    }

    /// Whether a value of this type lives in a container slot as its own
    /// words rather than as a handle: a tuple, a fixed array, or a user
    /// struct. A binding to one names the slot's address, and its field reads
    /// take their offsets from there.
    /// Whether a map value of type `ty` crosses an insert as a counted copy
    /// of its slots: a multi-slot aggregate, or a 128-bit integer.
    pub(crate) fn map_value_is_copied(&self, ty: Ty) -> bool {
        self.is_inline_aggregate_ty(ty) || self.tcx.is_wide_int(ty)
    }

    pub(crate) fn is_inline_aggregate_ty(&self, ty: Ty) -> bool {
        use gossamer_types::TyKind;
        match self.tcx.kind_of(ty) {
            TyKind::Tuple(_) | TyKind::Array { .. } => true,
            TyKind::Adt { def, .. } => {
                def.local < u32::MAX - 16 && self.tcx.struct_field_tys(*def).is_some()
            }
            _ => false,
        }
    }

    pub(crate) fn elem_bytes_of(&self, ty: Ty) -> u32 {
        self.tcx
            .vec_scalar_elem_bytes(ty)
            .or_else(|| self.tcx.packed_elem_bytes(ty))
            .unwrap_or_else(|| self.type_slot_bytes(ty))
    }

    /// Builds the `Weak<T>` sentinel Adt (def `u32::MAX - 6`), matching
    /// the typechecker's `weak_adt_ty`. Used to pin the result of
    /// `x.downgrade()` so the drop pass releases it via the weak helpers.
    pub(crate) fn weak_adt_ty(&mut self, payload: Ty) -> Ty {
        use gossamer_types::TyKind;
        let def = gossamer_resolve::DefId::local(u32::MAX - 6);
        let substs = gossamer_types::Substs::from_types([payload]);
        self.tcx.intern(TyKind::Adt { def, substs })
    }

    /// Builds the `WeakCell<T>` sentinel Adt (def `u32::MAX - 33`): the RC
    /// cell a `Weak<T>` observes when `T` is a by-value aggregate with no RC
    /// header of its own. Registered as RC-managed so the drop pass gives the
    /// cell the ordinary strong retain/release schedule, and left with no
    /// registered field layout so every backend treats it as a pointer word.
    pub(crate) fn weak_cell_adt_ty(&mut self, payload: Ty) -> Ty {
        use gossamer_types::TyKind;
        let def = gossamer_resolve::DefId::local(u32::MAX - 33);
        self.tcx.register_def_name(def, "WeakCell");
        let substs = gossamer_types::Substs::from_types([payload]);
        let ty = self.tcx.intern(TyKind::Adt { def, substs });
        self.tcx.register_rc_managed_ty(ty);
        ty
    }

    /// True when a `.downgrade()` receiver of this type is a by-value
    /// aggregate whose runtime value is inline slot data rather than an RC
    /// payload pointer, so the weak must observe an RC cell holding a copy.
    pub(crate) fn weak_referent_needs_cell(&self, ty: Ty) -> bool {
        use gossamer_types::TyKind;
        if self.tcx.is_rc_managed(ty) {
            return false;
        }
        match self.tcx.kind_of(ty) {
            // Stdlib sentinel Adts (`u32::MAX - 16 ..= u32::MAX`) are opaque
            // runtime handles, not slot data.
            TyKind::Adt { def, .. } => def.local < u32::MAX - 16 && !self.tcx.is_inline_enum_ty(ty),
            TyKind::Tuple(_) | TyKind::Array { .. } => true,
            _ => false,
        }
    }

    /// Extracts `T` from a `Weak<T>` sentinel Adt; returns `None` for any
    /// other type.
    pub(crate) fn weak_payload_ty(&self, ty: Ty) -> Option<Ty> {
        use gossamer_types::TyKind;
        match self.tcx.kind_of(ty) {
            TyKind::Adt { def, substs } if def.local == u32::MAX - 6 => {
                substs.types().first().copied()
            }
            _ => None,
        }
    }

    /// Builds the `Option<T>` sentinel Adt (def `u32::MAX - 1`) carrying
    /// a concrete payload subst. Used to pin the result of `w.upgrade()`
    /// so the standard match/if-let machinery reads the discriminant and
    /// binds the payload at the right type.
    /// The value a callable expression answers: the declared return of a
    /// closure literal, or the output its type names.
    pub(crate) fn closure_expr_output_ty(&self, expr: &HirExpr) -> Option<Ty> {
        use gossamer_types::TyKind;
        let concrete = |this: &Self, ty: Ty| {
            (!matches!(
                this.tcx.kind_of(ty),
                TyKind::Var(_) | TyKind::Error | TyKind::Never
            ))
            .then_some(ty)
        };
        if let HirExprKind::Closure { body, ret, .. } = &expr.kind {
            if let Some(declared) = ret.and_then(|ty| concrete(self, ty)) {
                return Some(declared);
            }
            if let Some(from_body) = concrete(self, body.ty) {
                return Some(from_body);
            }
        }
        match self.tcx.kind_of(expr.ty) {
            TyKind::FnPtr(sig) | TyKind::FnTrait(sig) => {
                let output = sig.output;
                concrete(self, output)
            }
            _ => None,
        }
    }

    /// The value a callable local answers, when its type names one.
    pub(crate) fn callable_output_ty(&self, callable: Local) -> Option<Ty> {
        use gossamer_types::TyKind;
        let ty = self.locals[callable.0 as usize].ty;
        let (TyKind::FnPtr(sig) | TyKind::FnTrait(sig)) = self.tcx.kind_of(ty) else {
            return None;
        };
        let output = sig.output;
        (!matches!(
            self.tcx.kind_of(output),
            TyKind::Var(_) | TyKind::Error | TyKind::Never
        ))
        .then_some(output)
    }

    pub(crate) fn option_payload_adt_ty(&mut self, payload: Ty) -> Ty {
        use gossamer_types::TyKind;
        let def = gossamer_resolve::DefId::local(u32::MAX - 1);
        let substs = gossamer_types::Substs::from_types([payload]);
        self.tcx.intern(TyKind::Adt { def, substs })
    }

    /// Payload type of an `Option<T>`, or `None` for any other type.
    pub(crate) fn option_payload_of(&self, ty: Ty) -> Option<Ty> {
        use gossamer_types::TyKind;
        match self.tcx.kind_of(ty) {
            TyKind::Adt { def, substs } if def.local == u32::MAX - 1 => {
                substs.types().first().copied()
            }
            _ => None,
        }
    }

    pub(crate) fn type_slot_bytes(&self, ty: Ty) -> u32 {
        // Single source of truth on the `TyCtxt` so the vec-element
        // layout passes (`insert_vec_elem_metas`) and the builder agree.
        // A generic ADT whose per-instantiation field table is not on the
        // `TyCtxt` yet still has its concrete arguments in its own `substs`,
        // so resolve the declared `Param` fields through them here: a layout
        // baked into MIR (a Vec's element width, an aggregate copy size)
        // has to describe the instantiation, not the template.
        self.slot_bytes_instantiated(ty, &[])
    }

    /// Slot footprint of `ty` in bytes with `params` supplying the enclosing
    /// instantiation's type arguments for any `Param` field it reaches.
    fn slot_bytes_instantiated(&self, ty: Ty, params: &[Ty]) -> u32 {
        use gossamer_types::TyKind;
        // A packed struct is never generic, so its own layout is the whole
        // answer.
        if let Some(layout) = self.tcx.packed_layout(ty) {
            return layout.size;
        }
        match self.tcx.kind_of(ty) {
            TyKind::Param { idx, .. } => params
                .get(idx.0 as usize)
                .map_or_else(|| self.tcx.slot_bytes(ty), |t| self.type_slot_bytes(*t)),
            TyKind::Tuple(elems) => {
                let total: u32 = elems
                    .iter()
                    .map(|t| self.slot_bytes_instantiated(*t, params).max(8) / 8)
                    .sum();
                total.max(1) * 8
            }
            TyKind::Array { elem, len } => {
                let elem_bytes = self.slot_bytes_instantiated(*elem, params).max(8);
                u32::try_from(len.to_usize())
                    .unwrap_or(1)
                    .saturating_mul(elem_bytes)
            }
            // Sentinel ADTs (`Option` / `Result` and the opaque stdlib
            // handles) carry a fixed width the `TyCtxt` owns.
            TyKind::Adt { def, .. } if def.local >= u32::MAX - 6 => self.tcx.slot_bytes(ty),
            TyKind::Adt { def, substs } => {
                let Some(field_tys) = self.tcx.adt_field_tys(*def, substs) else {
                    return self.tcx.slot_bytes(ty);
                };
                let args = substs.types();
                let total: u32 = field_tys
                    .iter()
                    .map(|t| self.slot_bytes_instantiated(*t, &args).max(8) / 8)
                    .sum();
                total.max(1) * 8
            }
            _ => self.tcx.slot_bytes(ty),
        }
    }

    pub(crate) fn binding_type_to_mir(&mut self, t: &gossamer_resolve::BindingType) -> Ty {
        use gossamer_resolve::BindingType as B;
        use gossamer_types::TyKind;
        match t {
            B::Unit => self.tcx.unit(),
            B::Bool => self.tcx.bool_ty(),
            B::I64 => self.tcx.int_ty(gossamer_types::IntTy::I64),
            B::F64 => self.tcx.float_ty(gossamer_types::FloatTy::F64),
            B::Char => self.tcx.char_ty(),
            B::String => self.tcx.string_ty(),
            // A binding answers a buffer of its own: a `Vec<u8>` the caller
            // owns, one word per byte as every compiled byte vector holds it.
            B::Bytes => {
                let u8_ty = self.tcx.int_ty(gossamer_types::IntTy::U8);
                self.tcx.intern(TyKind::Vec(u8_ty))
            }
            B::Vec(inner) => {
                let inner_ty = self.binding_type_to_mir(inner);
                self.tcx.intern(TyKind::Vec(inner_ty))
            }
            // A binding's variant with no declared arms is the open
            // dynamic value: its shape is decided by the data, so it
            // carries the runtime's `DynValue`.
            B::Variant(arms) if arms.is_empty() => self.tcx.intern(TyKind::DynValue),
            // Option / Result / a declared arm set map to the runtime's
            // tagged-union pointer; the codegen treats them as ptr-sized.
            B::Option(_) | B::Result(_, _) | B::Variant(_) => {
                self.tcx.int_ty(gossamer_types::IntTy::I64)
            }
            // Map / Callback / Tuple / Opaque / Any all flow as
            // ptr-sized values (handles or untyped passthroughs).
            B::Map(_, _) | B::Callback(_, _) | B::Tuple(_) | B::Opaque(_) | B::Any => {
                self.tcx.int_ty(gossamer_types::IntTy::I64)
            }
        }
    }

    pub(crate) fn struct_name_from_expr(&self, expr: &HirExpr) -> Option<String> {
        use gossamer_types::TyKind;
        if let Some(name) = self.struct_name_of(expr.ty) {
            return Some(name);
        }
        match &expr.kind {
            // A range read (`xs[lo..hi]`) answers a sequence, not an element.
            HirExprKind::Index { index, .. } if matches!(index.kind, HirExprKind::Range { .. }) => {
                None
            }
            HirExprKind::Index { base, .. } => {
                // Prefer the element-type registration (survives
                // inference-variable leakage) before walking the
                // base's static type.
                if let HirExprKind::Path { segments, .. } = &base.kind {
                    if let Some(local) = self.path_local(segments) {
                        if let Some(name) = self.local_elem_struct.get(&local).cloned() {
                            return Some(name);
                        }
                    }
                }
                let mut cur = base.ty;
                loop {
                    match self.tcx.kind_of(cur) {
                        TyKind::Array { elem, .. } | TyKind::Slice(elem) | TyKind::Vec(elem) => {
                            return self.struct_name_of(*elem);
                        }
                        TyKind::Ref { inner, .. } => cur = *inner,
                        _ => return self.struct_name_from_expr(base),
                    }
                }
            }
            HirExprKind::TupleIndex { receiver, index } => {
                let mut cur = receiver.ty;
                loop {
                    match self.tcx.kind_of(cur) {
                        TyKind::Tuple(elems) => {
                            let elem = *elems.get(*index as usize)?;
                            return self.struct_name_of(elem);
                        }
                        TyKind::Ref { inner, .. } => cur = *inner,
                        _ => return self.struct_name_from_expr(receiver),
                    }
                }
            }
            HirExprKind::Path { segments, .. } => {
                let local = self.path_local(segments)?;
                // A variant constructor's type is left a `Var`, so recover the
                // struct / enum name from the `local_struct` tag first.
                if let Some(name) = self.local_struct.get(&local).cloned() {
                    return Some(name);
                }
                let ty = self.locals.get(local.0 as usize)?.ty;
                self.struct_name_of(ty)
            }
            _ => None,
        }
    }

    pub(crate) fn substs_of(&self, ty: Ty) -> gossamer_types::Substs {
        match self.tcx.kind(ty) {
            Some(gossamer_types::TyKind::FnDef { substs, .. }) => substs.clone(),
            _ => gossamer_types::Substs::new(),
        }
    }

    /// Element type of a sequence or iterator type, peeling a reference.
    pub(crate) fn sequence_elem_ty_of(&self, ty: Ty) -> Option<Ty> {
        use gossamer_types::TyKind;
        let mut peeled = ty;
        while let TyKind::Ref { inner, .. } = self.tcx.kind_of(peeled) {
            peeled = *inner;
        }
        match self.tcx.kind_of(peeled) {
            TyKind::Array { elem, .. }
            | TyKind::Slice(elem)
            | TyKind::Vec(elem)
            | TyKind::Iterator(elem) => Some(*elem),
            _ => None,
        }
    }

    pub(crate) fn iter_element_kind(&self, ty: Ty) -> Option<gossamer_types::TyKind> {
        use gossamer_types::TyKind;
        let kind = self.tcx.kind_of(ty).clone();
        let kind = match kind {
            TyKind::Ref { inner, .. } => self.tcx.kind_of(inner).clone(),
            other => other,
        };
        match kind {
            TyKind::Array { elem, .. }
            | TyKind::Slice(elem)
            | TyKind::Vec(elem)
            | TyKind::Iterator(elem) => Some(self.tcx.kind_of(elem).clone()),
            _ => None,
        }
    }
}

/// The runtime kind of a stdlib handle type, by the name its sentinel type
/// registers. The rendered tail is not enough: a user type may share it.
fn sentinel_runtime_kind(name: &str) -> Option<&'static str> {
    Some(match name {
        "sync::Mutex" => "sync::Mutex",
        "sync::Once" => "sync::Once",
        "sync::WaitGroup" => "sync::WaitGroup",
        "sync::Barrier" => "sync::Barrier",
        "sync::AtomicI64" => "sync::AtomicI64",
        "sync::AtomicI32" => "sync::AtomicI32",
        "sync::AtomicU64" => "sync::AtomicU64",
        "sync::AtomicBool" => "sync::AtomicBool",
        "sync::RwLock" => "sync::RwLock",
        "metrics::Counter" => "metrics::Counter",
        "metrics::Gauge" => "metrics::Gauge",
        "metrics::Histogram" => "metrics::Histogram",
        "metrics::Registry" => "metrics::Registry",
        "rand::Rng" => "math::rand::Rng",
        "bufio::Scanner" => "bufio::Scanner",
        "bytes::Buffer" => "bytes::Buffer",
        "bytes::Builder" => "bytes::Builder",
        "middleware::Chain" => "http::Middleware",
        "http::Client" => "http::Client",
        "http::ClientBuilder" => "http::ClientBuilder",
        "http::Request" => "http::Request",
        _ => return None,
    })
}

/// The runtime symbol a `std::sync` handle's method lowers to. Each kind
/// names its own shims, so a method name two kinds share (`wait` on a
/// `WaitGroup` and on a `Barrier`) reaches the right one.
pub(crate) fn sync_method_symbol(kind: &str, method: &str) -> Option<&'static str> {
    Some(match (kind, method) {
        ("sync::Mutex", "lock") => "gos_rt_mutex_lock",
        ("sync::Mutex", "unlock") => "gos_rt_mutex_unlock",
        ("sync::Mutex", "__acquire") => "gos_rt_mutex_acquire",
        ("sync::Mutex", "__release") => "gos_rt_mutex_release",
        ("sync::WaitGroup", "add") => "gos_rt_wg_add",
        ("sync::WaitGroup", "done") => "gos_rt_wg_done",
        ("sync::WaitGroup", "wait") => "gos_rt_wg_wait",
        ("sync::WaitGroup", "wait_ctx") => "gos_rt_wg_wait_ctx",
        ("sync::Barrier", "wait") => "gos_rt_barrier_wait",
        ("sync::AtomicBool", "load") => "gos_rt_atomic_bool_load",
        ("sync::AtomicBool", "store") => "gos_rt_atomic_bool_store",
        ("sync::AtomicBool", "compare_exchange") => "gos_rt_atomic_bool_cas",
        // An `AtomicI32` shares the i64 cell; its arithmetic wraps at 32 bits.
        ("sync::AtomicI32", "fetch_add") => "gos_rt_atomic_i32_fetch_add",
        ("sync::AtomicI32", "fetch_sub") => "gos_rt_atomic_i32_fetch_sub",
        ("sync::AtomicI64" | "sync::AtomicI32" | "sync::AtomicU64", "load") => {
            "gos_rt_atomic_i64_load"
        }
        ("sync::AtomicI64" | "sync::AtomicI32" | "sync::AtomicU64", "store") => {
            "gos_rt_atomic_i64_store"
        }
        ("sync::AtomicI64" | "sync::AtomicI32" | "sync::AtomicU64", "compare_exchange") => {
            "gos_rt_atomic_i64_cas"
        }
        ("sync::AtomicI64" | "sync::AtomicU64", "fetch_add") => "gos_rt_atomic_i64_fetch_add",
        ("sync::AtomicI64" | "sync::AtomicU64", "fetch_sub") => "gos_rt_atomic_i64_fetch_sub",
        _ => return None,
    })
}
