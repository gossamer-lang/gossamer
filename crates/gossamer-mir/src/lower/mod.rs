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
//! HIR → MIR lowering.
//! Produces a [`Body`] per HIR function. The lowerer is intentionally
//! straightforward: every HIR expression of interest becomes either a
//! sequence of [`StatementKind::Assign`]s targeting fresh temporaries
//! or a [`Terminator`] that closes the current block. Control flow
//! (`if`, `while`, `loop`, `match`) drops into the CFG by allocating
//! join blocks and stitching them with [`Terminator::Goto`] /
//! [`Terminator::SwitchInt`].

#![forbid(unsafe_code)]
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

/// Calling-convention shape of a `r.get(pattern, handler)` handler value
/// at the runtime ABI boundary. Returned by
/// [`builder::Builder::emit_router_handler_abi`] so the caller can pick
/// between the env-carrying and bare entry points.
pub(crate) enum RouterHandlerAbi {
    /// Top-level `fn(http::Request) -> Result<...>` value. Caller routes
    /// to the `_fn` runtime symbol and passes only `fn_addr`.
    Bare(Operand),
    /// Struct or closure value with a `(env, req) -> Result<...>` ABI.
    /// Caller keeps the original runtime symbol and pushes both operands.
    WithEnv {
        /// The handler env operand (struct value pointer or closure env).
        env: Operand,
        /// The handler `fn_addr` operand (`gos_fn_addr("…::serve")`).
        fn_addr: Operand,
    },
}

/// Registers every inline-able user enum (by `DefId.local`) in `tcx` so the
/// codegen renders it as the 2-word by-value `i128` `[disc, payload]` shape
/// instead of a heap node. An enum is inline-able iff every variant has at most
/// one field and that field fits in a single 8-byte slot (scalar / String /
/// Vec / map / ref / fn-pointer / handle). Multi-field variants (e.g. a tree
/// node) keep the heap-node representation. An enum a map or set is keyed by
/// also needs payloads that all order alike, since they share one word.
fn register_inline_enums(program: &HirProgram, tcx: &mut TyCtxt) {
    let keys = tcx.keyed_tys();
    for item in &program.items {
        let HirItemKind::Adt(adt) = &item.kind else {
            continue;
        };
        let HirAdtKind::Enum(variants) = &adt.kind else {
            continue;
        };
        let inline_able = variants.iter().all(|v| match &v.struct_field_tys {
            None => true,
            Some(tys) => tys.len() <= 1 && tys.iter().all(|t| field_fits_inline(tcx, *t)),
        });
        if !inline_able {
            continue;
        }
        if let gossamer_types::TyKind::Adt { def, .. } = tcx.kind_of(adt.self_ty) {
            let def = *def;
            let mut orders = variants
                .iter()
                .filter_map(|v| v.struct_field_tys.as_deref()?.first())
                .map(|ty| tcx.word_order(*ty));
            let first = orders.next();
            let mixed = orders.any(|order| Some(order) != first);
            if mixed && flat_enums::is_keyed(tcx, &keys, def) {
                continue;
            }
            tcx.register_inline_enum_def(def.local);
        }
    }
}

/// True when a value of `ty` occupies a single 8-byte slot and is never itself
/// an inline (2-word) enum - the safe set for an inline enum payload word.
/// Conservatively excludes `Adt` / `Tuple` / `Array` (which may be multi-slot
/// or themselves inline enums, which would not fit in one payload word).
fn field_fits_inline(tcx: &TyCtxt, ty: gossamer_types::Ty) -> bool {
    use gossamer_types::TyKind;
    !tcx.is_wide_int(ty)
        && matches!(
            tcx.kind_of(ty),
            TyKind::Bool
                | TyKind::Char
                | TyKind::Int(_)
                | TyKind::Float(_)
                | TyKind::String
                | TyKind::Slice(_)
                | TyKind::Vec(_)
                | TyKind::HashMap { .. }
                | TyKind::Sender(_)
                | TyKind::Receiver(_)
                | TyKind::JoinHandle(_)
                | TyKind::Ref { .. }
                | TyKind::FnPtr(_)
                | TyKind::JsonValue
                | TyKind::DynError
        )
}

/// Records the fields of every concrete generic struct type the front end
/// named and admits each to pack. Every layout read after this sees the same
/// answer for them; an instantiation lowering first meets later keeps one
/// word per field throughout.
fn admit_packed_instances(tcx: &mut TyCtxt) {
    let instances: Vec<(Ty, gossamer_resolve::DefId, gossamer_types::Substs)> = tcx
        .interned_tys()
        .filter_map(|ty| match tcx.kind_of(ty) {
            gossamer_types::TyKind::Adt { def, substs }
                if !substs.as_slice().is_empty()
                    && def.local < u32::MAX - 16
                    && tcx.struct_field_tys(*def).is_some()
                    && !tcx.ty_contains_param(ty) =>
            {
                Some((ty, *def, substs.clone()))
            }
            _ => None,
        })
        .collect();
    let admitted: Vec<Ty> = instances
        .into_iter()
        .filter(|(_, def, substs)| {
            crate::monomorph::instance_field_tys(tcx, *def, substs).is_some()
        })
        .map(|(ty, _, _)| ty)
        .collect();
    tcx.admit_packed_instances(admitted);
}

/// Lower an entire HIR program to MIR `Body`s, one per top-level function.
pub fn lower_program(program: &HirProgram, tcx: &mut TyCtxt) -> Vec<Body> {
    // A struct holding a generic instantiation (`n: InlineVec<i64, 8>`) is
    // laid out from that instantiation's fields, so each one a declaration
    // names is recorded before any layout is read.
    let roots = tcx.declared_field_tys();
    crate::monomorph::register_type_instantiations(tcx, roots);
    admit_packed_instances(tcx);
    crate::opt::intern_row_table_types(tcx);
    let tables = ProgramTables::collect(program, tcx);
    let mut bodies = Vec::new();
    for item in creation_order(&program.items) {
        tables.collect_item(item, tcx, &mut bodies);
    }
    finish_lowered_bodies(&mut bodies, 0, tcx);
    bodies
}

/// `items` in an order where each lifted closure follows the item whose body
/// creates it, however deeply closures nest: lowering a creation records the
/// runtime kind of each handle the closure captures, which lowering the
/// closure's body reads.
fn creation_order(items: &[HirItem]) -> Vec<&HirItem> {
    let lifted = |item: &HirItem| match &item.kind {
        HirItemKind::Fn(func)
            if func
                .name
                .name
                .starts_with(gossamer_hir::LIFTED_CLOSURE_PREFIX) =>
        {
            Some(func.name.name.clone())
        }
        _ => None,
    };
    let by_name: HashMap<String, usize> = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| lifted(item).map(|name| (name, index)))
        .collect();
    let created: Vec<Vec<usize>> = items
        .iter()
        .map(|item| {
            let mut found = Vec::new();
            walk_item_exprs(item, &mut |expr| {
                if let HirExprKind::LiftedClosure { name, .. } = &expr.kind
                    && let Some(&index) = by_name.get(&name.name)
                {
                    found.push(index);
                }
            });
            found
        })
        .collect();
    let mut queue: std::collections::VecDeque<usize> = (0..items.len())
        .filter(|&index| lifted(&items[index]).is_none())
        .collect();
    let mut placed = vec![false; items.len()];
    let mut order = Vec::with_capacity(items.len());
    while let Some(index) = queue.pop_front() {
        if std::mem::replace(&mut placed[index], true) {
            continue;
        }
        order.push(&items[index]);
        queue.extend(&created[index]);
    }
    // A lifted closure no item creates keeps its place after the rest.
    order.extend(
        items
            .iter()
            .zip(&placed)
            .filter(|&(_, &done)| !done)
            .map(|(item, _)| item),
    );
    order
}

/// Keeps one word per field for every struct whose layout a narrow-field
/// address or a Rust binding depends on.
///
/// A `&mut` to a field hands its callee an address a whole word is written
/// through, and a binding passes a struct one word per field; either would
/// reach past a narrow field of a packed struct into its neighbour. Runs
/// before any body is lowered, so every layout lowering reads is final.
fn keep_word_fields_where_required(
    program: &HirProgram,
    struct_defs: &HashMap<gossamer_resolve::DefId, String>,
    tcx: &mut TyCtxt,
) {
    let mut kept = Vec::new();
    let mut kept_tuples = Vec::new();
    let mut unresolved = false;
    for item in &program.items {
        walk_item_exprs(item, &mut |expr| {
            match narrow_field_borrow(expr, tcx) {
                NarrowBorrow::None => {}
                NarrowBorrow::Of(def) => kept.push(def),
                NarrowBorrow::OfTuple(ty) => kept_tuples.push(ty),
                NarrowBorrow::Unresolved => unresolved = true,
            }
            // A compiler-private runtime builtin answers its tuples one word
            // per element, the layout the injected wrapper reading it expects.
            if let HirExprKind::Call { callee, .. } = &expr.kind
                && let HirExprKind::Path { segments, .. } = &callee.kind
                && segments
                    .last()
                    .is_some_and(|segment| segment.name.starts_with("__gos_"))
            {
                push_tuple_tys(tcx, expr.ty, &mut kept_tuples);
            }
        });
    }
    for ty in kept_tuples {
        tcx.keep_word_tuple(ty);
    }
    if unresolved {
        tcx.keep_word_tuples();
    }
    let mut binding_names = std::collections::HashSet::new();
    for module in gossamer_resolve::all_external_modules() {
        for item in &module.items {
            for ty in item.params.iter().chain(std::iter::once(&item.ret)) {
                push_opaque_binding_names(ty, &mut binding_names);
            }
        }
    }
    kept.extend(
        struct_defs
            .iter()
            .filter(|(_, name)| unresolved || binding_names.contains(name.as_str()))
            .map(|(def, _)| *def),
    );
    for def in kept {
        tcx.keep_word_fields(def);
    }
}

/// Every tuple type `ty` holds, through `Option`, `Result`, and sequences.
fn push_tuple_tys(tcx: &TyCtxt, ty: gossamer_types::Ty, out: &mut Vec<gossamer_types::Ty>) {
    use gossamer_types::TyKind;
    match tcx.kind_of(ty) {
        TyKind::Tuple(elems) => {
            out.push(ty);
            for elem in elems.clone() {
                push_tuple_tys(tcx, elem, out);
            }
        }
        TyKind::Vec(inner) | TyKind::Slice(inner) | TyKind::Ref { inner, .. } => {
            push_tuple_tys(tcx, *inner, out);
        }
        TyKind::Adt { def, substs } if def.local == u32::MAX || def.local == u32::MAX - 1 => {
            for arg in substs.types() {
                push_tuple_tys(tcx, arg, out);
            }
        }
        _ => {}
    }
}

/// What a `&mut <place>.field` borrow says about the struct holding the field.
/// A narrow scalar and an `Option` held in one word both answer for it.
enum NarrowBorrow {
    /// The expression borrows no narrow field.
    None,
    /// It borrows a narrow field of this struct.
    Of(gossamer_resolve::DefId),
    /// It borrows a narrow element of this tuple type.
    OfTuple(gossamer_types::Ty),
    /// It borrows a field whose owner the checker left unresolved, so no
    /// struct can be ruled out.
    Unresolved,
}

fn narrow_field_borrow(expr: &HirExpr, tcx: &TyCtxt) -> NarrowBorrow {
    use gossamer_types::{IntTy, TyKind};
    let HirExprKind::Unary {
        op: HirUnaryOp::RefMut,
        operand,
    } = &expr.kind
    else {
        return NarrowBorrow::None;
    };
    let receiver = match &operand.kind {
        HirExprKind::Field { receiver, .. } | HirExprKind::TupleIndex { receiver, .. } => receiver,
        _ => return NarrowBorrow::None,
    };
    let narrow = matches!(
        tcx.kind_of(operand.ty),
        TyKind::Bool
            | TyKind::Char
            | TyKind::Int(
                IntTy::I8 | IntTy::U8 | IntTy::I16 | IntTy::U16 | IntTy::I32 | IntTy::U32
            )
            | TyKind::Var(_)
            | TyKind::Error
    ) || tcx.is_niche_option(operand.ty)
        || tcx.narrow_int_storage(operand.ty).is_some();
    if !narrow {
        return NarrowBorrow::None;
    }
    let mut owner = receiver.ty;
    while let TyKind::Ref { inner, .. } = tcx.kind_of(owner) {
        owner = *inner;
    }
    match tcx.kind_of(owner) {
        TyKind::Adt { def, .. } => NarrowBorrow::Of(*def),
        TyKind::Tuple(_) => NarrowBorrow::OfTuple(owner),
        TyKind::Var(_) | TyKind::Error => NarrowBorrow::Unresolved,
        _ => NarrowBorrow::None,
    }
}

/// Every struct name a binding signature passes by value.
fn push_opaque_binding_names(
    ty: &gossamer_resolve::BindingType,
    out: &mut std::collections::HashSet<String>,
) {
    use gossamer_resolve::BindingType as B;
    match ty {
        B::Opaque(name) => {
            out.insert(name.clone());
        }
        B::Tuple(items) => {
            for item in items {
                push_opaque_binding_names(item, out);
            }
        }
        B::Vec(inner) | B::Option(inner) => push_opaque_binding_names(inner, out),
        B::Result(first, second) | B::Map(first, second) => {
            push_opaque_binding_names(first, out);
            push_opaque_binding_names(second, out);
        }
        B::Variant(arms) => {
            for arm in arms {
                for payload in &arm.payload {
                    push_opaque_binding_names(payload, out);
                }
            }
        }
        B::Callback(args, ret) => {
            for arg in args {
                push_opaque_binding_names(arg, out);
            }
            push_opaque_binding_names(ret, out);
        }
        B::Unit | B::Bool | B::I64 | B::F64 | B::Char | B::String | B::Bytes | B::Any => {}
    }
}

/// Marks every function and method whose signature or body names a generic
/// type with a const parameter: the monomorphiser specialises each per value,
/// so its callers hand over and receive concrete `[T; N]` arrays.
fn mark_const_layout_callables(program: &HirProgram, tcx: &mut TyCtxt) {
    let names_const_layout = |func: &HirFn, tcx: &TyCtxt| {
        let mut found = func.params.iter().any(|p| tcx.names_const_param_adt(p.ty))
            || func.ret.is_some_and(|ret| tcx.names_const_param_adt(ret));
        if !found && let Some(body) = &func.body {
            walk_block_exprs(&body.block, &mut |expr| {
                found |= tcx.names_const_param_adt(expr.ty);
            });
        }
        found
    };
    let mut marked = Vec::new();
    for item in &program.items {
        match &item.kind {
            HirItemKind::Fn(func) if names_const_layout(func, tcx) => {
                if let Some(def) = item.def {
                    marked.push(const_layout_fn_key(def));
                }
            }
            HirItemKind::Impl(decl) => {
                let Some(prefix) = decl.self_name.as_ref() else {
                    continue;
                };
                for method in &decl.methods {
                    if names_const_layout(method, tcx) {
                        marked.push(format!("{}::{}", prefix.name, method.name.name));
                    }
                }
            }
            _ => {}
        }
    }
    for name in marked {
        tcx.mark_const_layout_callable(name);
    }
}

/// The key a free function is marked under in the const-layout set.
pub(crate) fn const_layout_fn_key(def: gossamer_resolve::DefId) -> String {
    format!("{def:?}")
}

fn walk_item_exprs(item: &HirItem, visit: &mut dyn FnMut(&HirExpr)) {
    match &item.kind {
        HirItemKind::Fn(func) => walk_fn_exprs(func, visit),
        HirItemKind::Const(konst) => walk_exprs(&konst.value, visit),
        HirItemKind::Static(stat) => walk_exprs(&stat.value, visit),
        HirItemKind::Impl(imp) => {
            for method in &imp.methods {
                walk_fn_exprs(method, visit);
            }
        }
        HirItemKind::Trait(tr) => {
            for method in &tr.methods {
                walk_fn_exprs(method, visit);
            }
        }
        HirItemKind::Adt(_) => {}
    }
}

fn walk_fn_exprs(func: &HirFn, visit: &mut dyn FnMut(&HirExpr)) {
    if let Some(body) = &func.body {
        walk_block_exprs(&body.block, visit);
    }
}

fn walk_block_exprs(block: &HirBlock, visit: &mut dyn FnMut(&HirExpr)) {
    for stmt in &block.stmts {
        match &stmt.kind {
            HirStmtKind::Let { init, .. } => {
                if let Some(init) = init {
                    walk_exprs(init, visit);
                }
            }
            HirStmtKind::Expr { expr, .. } | HirStmtKind::Defer(expr) => walk_exprs(expr, visit),
            HirStmtKind::Item(item) => walk_item_exprs(item, visit),
        }
    }
    if let Some(tail) = &block.tail {
        walk_exprs(tail, visit);
    }
}

/// Hands `expr` and every expression inside it to `visit`. Every kind is
/// named, so a new expression kind does not compile until it is walked.
pub(crate) fn walk_exprs(expr: &HirExpr, visit: &mut dyn FnMut(&HirExpr)) {
    visit(expr);
    match &expr.kind {
        HirExprKind::Literal(_)
        | HirExprKind::Path { .. }
        | HirExprKind::Continue { .. }
        | HirExprKind::Placeholder => {}
        HirExprKind::Call { callee, args } => {
            walk_exprs(callee, visit);
            for arg in args {
                walk_exprs(arg, visit);
            }
        }
        HirExprKind::MethodCall { receiver, args, .. } => {
            walk_exprs(receiver, visit);
            for arg in args {
                walk_exprs(arg, visit);
            }
        }
        HirExprKind::Field { receiver, .. } | HirExprKind::TupleIndex { receiver, .. } => {
            walk_exprs(receiver, visit);
        }
        HirExprKind::Index { base, index } => {
            walk_exprs(base, visit);
            walk_exprs(index, visit);
        }
        HirExprKind::Unary { operand, .. } => walk_exprs(operand, visit),
        HirExprKind::Binary { lhs, rhs, .. } => {
            walk_exprs(lhs, visit);
            walk_exprs(rhs, visit);
        }
        HirExprKind::Assign { place, value } => {
            walk_exprs(place, visit);
            walk_exprs(value, visit);
        }
        HirExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            walk_exprs(condition, visit);
            walk_exprs(then_branch, visit);
            if let Some(otherwise) = else_branch {
                walk_exprs(otherwise, visit);
            }
        }
        HirExprKind::Match { scrutinee, arms } => {
            walk_exprs(scrutinee, visit);
            for arm in arms {
                if let Some(guard) = &arm.guard {
                    walk_exprs(guard, visit);
                }
                walk_exprs(&arm.body, visit);
            }
        }
        HirExprKind::Loop { body, .. } | HirExprKind::Closure { body, .. } => {
            walk_exprs(body, visit);
        }
        HirExprKind::While {
            condition, body, ..
        } => {
            walk_exprs(condition, visit);
            walk_exprs(body, visit);
        }
        HirExprKind::Block(block) => walk_block_exprs(block, visit),
        HirExprKind::LiftedClosure { captures, .. } | HirExprKind::Tuple(captures) => {
            for capture in captures {
                walk_exprs(capture, visit);
            }
        }
        HirExprKind::Select { arms } => {
            for arm in arms {
                match &arm.op {
                    gossamer_hir::HirSelectOp::Recv { channel, .. } => walk_exprs(channel, visit),
                    gossamer_hir::HirSelectOp::Send { channel, value } => {
                        walk_exprs(channel, visit);
                        walk_exprs(value, visit);
                    }
                    gossamer_hir::HirSelectOp::Default => {}
                }
                walk_exprs(&arm.body, visit);
            }
        }
        HirExprKind::Return(value) | HirExprKind::Break { value, .. } => {
            if let Some(value) = value {
                walk_exprs(value, visit);
            }
        }
        HirExprKind::Array(gossamer_hir::HirArrayExpr::List(elems)) => {
            for elem in elems {
                walk_exprs(elem, visit);
            }
        }
        HirExprKind::Array(gossamer_hir::HirArrayExpr::Repeat { value, count }) => {
            walk_exprs(value, visit);
            walk_exprs(count, visit);
        }
        HirExprKind::Cast { value, .. } => walk_exprs(value, visit),
        HirExprKind::Range { start, end, .. } => {
            if let Some(start) = start {
                walk_exprs(start, visit);
            }
            if let Some(end) = end {
                walk_exprs(end, visit);
            }
        }
    }
}

/// The function that compares two lists element by element, which every
/// program carries.
pub(crate) const SEQ_EQ_HELPER: &str = "__gos_seq_eq";

/// The function that compares two maps entry by entry, which every program
/// carries.
pub(crate) const MAP_EQ_HELPER: &str = "__gos_map_eq";

/// The functions that compare two tuples field by field, by arity from two
/// fields up, which every program carries.
pub(crate) const TUPLE_EQ_HELPERS: [&str; 5] = [
    "__gos_tuple2_eq",
    "__gos_tuple3_eq",
    "__gos_tuple4_eq",
    "__gos_tuple5_eq",
    "__gos_tuple6_eq",
];

/// Whether `name` is one of the content-equality helpers every program
/// carries. Only compiled code calls them, for an `==` it lowers.
#[must_use]
pub fn is_content_eq_helper(name: &str) -> bool {
    matches!(name, SEQ_EQ_HELPER | MAP_EQ_HELPER) || TUPLE_EQ_HELPERS.contains(&name)
}

/// Names the content-equality helpers in `tcx`, so `==` on a list or a map
/// whose elements have no descriptor can call the one made for them.
fn register_content_eq_helpers(program: &HirProgram, tcx: &mut TyCtxt) {
    for item in &program.items {
        if let (HirItemKind::Fn(func), Some(def)) = (&item.kind, item.def)
            && is_content_eq_helper(func.name.name.as_str())
        {
            tcx.register_def_name(def, func.name.name.clone());
        }
    }
}

/// The program-wide tables the lowering of every body reads.
pub(crate) struct ProgramTables {
    structs: HashMap<String, Vec<String>>,
    struct_defs: HashMap<gossamer_resolve::DefId, String>,
    enums: EnumIndex,
    impl_methods: HashMap<String, Option<Ty>>,
    impl_method_receivers: HashMap<String, Ty>,
    impl_method_inputs: HashMap<String, Vec<Ty>>,
    fn_ret_names: HashMap<String, Ty>,
    fn_returns: HashMap<gossamer_resolve::DefId, Ty>,
    fn_inputs: HashMap<gossamer_resolve::DefId, Vec<Ty>>,
    fn_param_shareable: crate::lower::helpers::escape::ShareSummaries,
    consts: HashMap<gossamer_resolve::DefId, ConstValue>,
    mut_statics: HashMap<gossamer_resolve::DefId, crate::ir::StaticRef>,
    const_inits: HashMap<gossamer_resolve::DefId, HirExpr>,
    region_effects: crate::lower::helpers::effects::ProgramEffects,
    effect_free_pair_keys: HashMap<String, bool>,
}

impl ProgramTables {
    /// Reads every table off `program`, registering its inline enums in `tcx`.
    pub(crate) fn collect(program: &HirProgram, tcx: &mut TyCtxt) -> Self {
        mark_const_layout_callables(program, tcx);
        register_content_eq_helpers(program, tcx);
        register_generic_comparators(program, tcx);
        let (structs, struct_defs) = collect_struct_fields(program);
        keep_word_fields_where_required(program, &struct_defs, tcx);
        let enums = collect_enum_variants(program, tcx);
        if tcx.enums_by_value() {
            register_inline_enums(program, tcx);
            flat_enums::register_flat_enums(program, tcx);
        }
        let mut consts = collect_const_values(program);
        // Scalar `static mut` items become real mutable module globals;
        // remove them from the const-inline map so their reads load the
        // live cell instead of freezing at the declaration value.
        let mut_statics = collect_mut_static_defs(program, tcx, &consts);
        let fn_param_shareable = collect_shareable_params(program, tcx);
        for def in mut_statics.keys() {
            consts.remove(def);
        }
        Self {
            structs,
            struct_defs,
            enums,
            impl_methods: collect_impl_methods(program),
            impl_method_receivers: collect_impl_method_receivers(program),
            impl_method_inputs: collect_impl_method_inputs(program),
            fn_ret_names: collect_fn_ret_names(program),
            fn_returns: collect_fn_returns(program, tcx),
            fn_inputs: collect_fn_inputs(program),
            consts,
            mut_statics,
            const_inits: collect_const_init_exprs(program),
            // Conservative escape summary driving automatic arena regions.
            region_effects: crate::lower::helpers::effects::collect_program_effects_with(
                program,
                tcx,
                &fn_param_shareable,
            ),
            fn_param_shareable,
            effect_free_pair_keys: collect_effect_free_pair_keys(program),
        }
    }

    /// Whether the program declares a method body under `name` (`Type::method`).
    pub(crate) fn declares_method(&self, name: &str) -> bool {
        self.impl_methods.contains_key(name)
    }

    /// Lowers every body `item` declares into `out`.
    pub(crate) fn collect_item(&self, item: &HirItem, tcx: &mut TyCtxt, out: &mut Vec<Body>) {
        collect_item(
            item,
            tcx,
            &self.structs,
            &self.struct_defs,
            &self.enums,
            &self.impl_methods,
            &self.impl_method_receivers,
            &self.impl_method_inputs,
            &self.fn_ret_names,
            &self.fn_returns,
            &self.fn_inputs,
            &self.fn_param_shareable,
            &self.consts,
            &self.mut_statics,
            &self.const_inits,
            &self.region_effects,
            &self.effect_free_pair_keys,
            out,
        );
    }

    /// Lowers one function declaration.
    pub(crate) fn lower_fn(
        &self,
        decl: &HirFn,
        def: Option<gossamer_resolve::DefId>,
        span: Span,
        tcx: &mut TyCtxt,
    ) -> Option<Body> {
        lower_fn(
            decl,
            def,
            span,
            tcx,
            &self.structs,
            &self.struct_defs,
            &self.enums,
            &self.impl_methods,
            &self.impl_method_receivers,
            &self.impl_method_inputs,
            &self.fn_ret_names,
            &self.fn_returns,
            &self.fn_inputs,
            &self.fn_param_shareable,
            &self.consts,
            &self.mut_statics,
            &self.const_inits,
            &self.region_effects,
            &self.effect_free_pair_keys,
        )
    }
}

/// Runs the ownership, reuse, and canonicalisation passes over
/// `bodies[start..]`. The whole list is read for what each callee declares,
/// so bodies lowered after the first round see the same program the first
/// round did.
/// Runs `pass` over every body, each on its own: in parallel where the target
/// has threads.
fn for_each_body(bodies: &mut [Body], tcx: &TyCtxt, pass: impl Fn(&mut Body, &TyCtxt) + Sync) {
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(pool) = crate::compile_threads::pool_for(bodies.len()) {
        use rayon::prelude::*;
        pool.install(|| bodies.par_iter_mut().for_each(|body| pass(body, tcx)));
        return;
    }
    for body in bodies {
        pass(body, tcx);
    }
}

/// [`for_each_body`] with a slot of `out` per body for the pass to fill.
fn for_each_body_with<T: Send>(
    bodies: &mut [Body],
    out: &mut [T],
    tcx: &TyCtxt,
    pass: impl Fn(&mut Body, &mut T, &TyCtxt) + Sync,
) {
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(pool) = crate::compile_threads::pool_for(bodies.len()) {
        use rayon::prelude::*;
        pool.install(|| {
            bodies
                .par_iter_mut()
                .zip(out.par_iter_mut())
                .for_each(|(body, slot)| pass(body, slot, tcx));
        });
        return;
    }
    for (body, slot) in bodies.iter_mut().zip(out) {
        pass(body, slot, tcx);
    }
}

pub(crate) fn finish_lowered_bodies(bodies: &mut Vec<Body>, start: usize, tcx: &mut TyCtxt) {
    // A pass reading a field of a generic struct instance reads the
    // instance's own field types, not the declaration's parameters.
    crate::monomorph::register_struct_instantiations(&bodies[start..], tcx);
    let user_fn_names: std::collections::HashSet<String> =
        bodies.iter().map(|body| body.name.clone()).collect();
    let callee_params = crate::opt::CalleeParams::compute(bodies, tcx);
    let carrier_abi = flat_carriers::CarrierAbi::collect(bodies, tcx.flat_carrier_calls());
    // Each body runs the passes below in this order. A pass that interns a type
    // or registers a meta in `tcx` runs over the bodies in order, so what it
    // records, and the ids it assigns, are the same on every run; the passes
    // between them only read `tcx`, and each body's are run in parallel.
    let rest = &mut bodies[start..];
    for_each_body(rest, tcx, |body, tcx| {
        // Rewrite `s = s + frag` to the in-place `gos_rt_str_concat_drop_a`
        // BEFORE inserting RC retain/release statements. The rewrite matches a
        // copy-back pattern (the concat's result copied straight back into the
        // accumulator); the RC pass inserts statements into that gap, so
        // running it first would hide the pattern and leave every append on the
        // fresh-allocation path (O(n^2) string building).
        // Forward-propagate concrete types through `B = Copy(A)` chains before
        // the RC passes. A `?`/`unwrap` extraction is typed from the scrutinee's
        // substs, but the let-binding it is copied into can be left `Var` by the
        // checker (e.g. `let s = f()?` in a function whose own return type is
        // unrelated). Without the binding's concrete (RC-managed) type the drop
        // pass cannot tell it owns a `String` and never releases it (a leak).
        propagate_copy_types(body, tcx);
    });
    // Before any ownership pass: those account for a flattened carrier as the
    // tuple it now is.
    for body in rest.iter_mut() {
        flat_carriers::flatten_carriers(body, &carrier_abi, tcx);
    }
    for_each_body(rest, tcx, |body, tcx| {
        let params_lent = carrier_abi.reached_by_address(body);
        copy_stored_containers(body, tcx, params_lent);
        copy_values_into_holders(body, tcx, params_lent);
        hand_over_dying_payload_clones(body);
        borrow_lent_payload_reads(body, tcx);
        copy_returned_lent_tables(body, tcx, &user_fn_names);
        rewrite_str_concat_consuming(body);
        crate::opt::elide_vec_clone_in_three_way_swaps(body);
        crate::opt::reserve_vecs_for_counted_push_loops(body);
        // After the reservation, so a vector sized for the loop keeps that size.
        crate::opt::fuse_byte_append_loops(body, tcx);
    });
    for body in rest.iter_mut() {
        crate::opt::fuse_field_count_loops(body, tcx);
    }
    for_each_body(rest, tcx, |body, tcx| {
        crate::opt::end_diverging_calls(body, tcx);
        crate::opt::reserve_hashmaps_for_counted_insert_loops(body, tcx);
        // Fuse `seq.substring(i, i+k)` + `m.inc(kmer)` into the borrowed-slice
        // probe before the RC passes, so the eliminated scratch String gets no
        // retain/release.
        fuse_substring_map_inc(body, tcx);
        view_read_only_string_bytes(body);
        read_packed_elements_by_value(body, tcx);
        pack_runtime_built_tuples(body, tcx, &user_fn_names);
        release_mapped_payloads(body, tcx);
        clear_region_on_call_carriers(body, tcx);
        own_carrier_payloads(body, tcx, &user_fn_names);
    });
    for body in rest.iter_mut() {
        record_channel_elem_kind(body, tcx);
    }
    for_each_body(rest, tcx, |body, tcx| {
        shadow_rebound_counted_parameters(body, tcx);
        let rebound_tables = shadow_rebound_tables(body, tcx);
        clear_region_on_call_results(body);
        free_overwritten_ctor_values(body, tcx, &container_ctor_free);
        own_sequence_slot_stores(body, tcx);
        let merged_tables = insert_drops_at_returns(body, tcx, &user_fn_names);
        free_iterators_left_unread(body, tcx);
        complete_ok_or_err_kind(body, tcx);
        clone_json_field_reads(body, tcx);
        insert_rc_releases(body, tcx, &callee_params);
        free_owners_beside_returned_parameters(body);
        own_array_element_stores(body, tcx);
        retain_borrowed_fallback_payloads(body, tcx);
        insert_aggr_copy_drops(body, tcx, &callee_params);
        clone_lent_json_payloads(body, tcx);
        insert_json_frees(body, tcx, &callee_params);
        reuse_freed_json_updates(body);
        count_rebound_tables(body, tcx, &rebound_tables);
        count_merged_tables(body, tcx, &merged_tables);
    });
    for body in rest.iter_mut() {
        insert_vec_elem_metas(body, tcx, &user_fn_names);
    }
    for_each_body(rest, tcx, |body, tcx| {
        insert_narrow_vec_settles(body, tcx, &user_fn_names);
        insert_early_releases(body, tcx);
        insert_copied_key_releases(body, tcx);
        drop_unread_map_insert_results(body, tcx);
        hoist_loop_carried_releases(body, tcx);
        release_displaced_enum_targets(body, tcx);
        own_rebound_enum_parameters(body, tcx);
        release_rebound_rc_locals(body, tcx);
        pair_holder_err_arm_calls(body, tcx);
        lead_passthrough_shares(body);
        // `insert_*` calls are ownership-acquiring operations: the drop pass
        // emitted a retain for the container's share immediately before the
        // call, and it must retain the source binding's ordinary release.
        // Keeping both sides balanced covers overwrite, removal, early return,
        // and container teardown without a post-hoc "suppress the drop"
        // escape hatch (which used to turn every inserted value into a leak).
        crate::opt::fuse_slice_parse_ranges(body);
        // Copy/type and ownership lowering can expose the canonical
        // three-way swap only after their temporary assignments settle.
        crate::opt::elide_vec_clone_in_three_way_swaps(body);
        crate::opt::elide_vec_clone_of_fresh_temporary(body, tcx);
        crate::opt::elide_vec_clone_of_dead_aggregate_source(body, &user_fn_names);
        crate::opt::compact_nested_vecs_on_outliving_store(body, tcx);
        crate::opt::move_vec_clone_of_dead_local(body, tcx, &user_fn_names);
        crate::opt::share_vec_clones_of_dead_payloads(body, tcx, &user_fn_names);
        crate::opt::share_read_only_vec_bindings(body, tcx);
        // Follows the drop passes, so the carrier releases they place are part
        // of what it accounts for.
        crate::opt::pop_scalar_aggregates_in_place(body, tcx);
        // After every pass that gives back a landing pad's values.
        drop_repeated_pad_releases(body);
        hold_region_node_shares(body);
    });
    if std::env::var("GOS_DUMP_MIR_RC").is_ok() {
        for body in rest.iter() {
            eprintln!("=== MIR(post-rc) {} ===", body.name);
            for (index, local) in body.locals.iter().enumerate() {
                eprintln!("  _{index}: {}", gossamer_types::render_ty(tcx, local.ty));
            }
            for block in &body.blocks {
                eprintln!("  bb{}:", block.id.as_u32());
                for stmt in &block.stmts {
                    eprintln!("    {:?}", stmt.kind);
                }
                eprintln!("    term: {:?}", block.terminator);
            }
        }
    }
    // `&self` names the same value `self` does, so both spellings of a read of
    // the receiver reach the backends as the same load. Runs before the RC and
    // reuse passes walk these bodies, so what they account for is what the
    // backends are handed.
    load_reference_receiver_reads(bodies, start, tcx);
    // RC retain/release last-use elision (item 3). Runs after the drop
    // passes so the teardown releases they insert are visible to the
    // pass's post-release liveness check; a value moved into a surviving
    // holder and dead afterward keeps only the holder's reference. The
    // gate excludes goroutine-shared values, whose count is adjusted
    // concurrently under the atomic protocol. `GOS_RC_NO_ELIDE` disables
    // the pass for differential measurement and as a safety escape hatch.
    // A body that holds a value whose release runs a cleanup observes when
    // each release happens, so the passes below, which move and merge
    // releases, leave it as the drop passes placed them.
    let cleanup_types = tcx.has_cleanup_types();
    let observes_releases = move |body: &Body, tcx: &TyCtxt| {
        cleanup_types && body.locals.iter().any(|local| tcx.is_scope_bound(local.ty))
    };
    if std::env::var_os("GOS_RC_NO_ELIDE").is_none() {
        // Uniqueness-driven transfers run first, so the null sources they
        // leave are what the null-accounting elision below cleans up.
        // `GOS_RC_NO_UNIQUENESS` disables them for differential measurement.
        if std::env::var_os("GOS_RC_NO_UNIQUENESS").is_none() {
            let summaries = crate::uniqueness::CallSummaries::compute(bodies, tcx);
            let rest = &mut bodies[start..];
            let mut reports = vec![crate::opt::UniquenessReport::default(); rest.len()];
            for_each_body_with(rest, &mut reports, tcx, |body, report, tcx| {
                if observes_releases(body, tcx) {
                    return;
                }
                *report = crate::opt::UniquenessReport {
                    shares_transferred: crate::opt::transfer_last_use_shares(body, tcx, &summaries)
                        + crate::opt::transfer_carrier_payload_shares(body, tcx, &summaries)
                        + crate::opt::take_boxed_payload_children(body, tcx, &summaries)
                        + crate::opt::move_boxed_payload_sources(body, tcx, &summaries)
                        + crate::opt::move_pushed_aggregate_children(body, tcx, &summaries)
                        + crate::opt::move_sent_aggregates(body, tcx),
                    clones_moved: crate::opt::move_unique_clones(body, tcx, &summaries),
                };
            });
            for (body, report) in rest.iter().zip(reports) {
                crate::opt::record_uniqueness(&body.name, report);
            }
        }
        let callees = crate::opt::CalleeParams::compute(bodies, tcx);
        let sign_ty = tcx.int_ty(gossamer_types::IntTy::I32);
        for_each_body(&mut bodies[start..], tcx, |body, tcx| {
            // These only remove a retain paired with a release, or a release
            // of nothing, and never a scope-bound holder's own count, so no
            // release moves and every cleanup runs where it did.
            crate::opt::elide_unit_variant_rc(body);
            crate::opt::elide_null_rc_accounting(body);
            crate::opt::elide_redundant_rc_pairs(body, tcx);
            crate::opt::elide_borrowed_holder_rc(body, tcx, &callees);
            crate::opt::elide_lent_parameter_fields(body, tcx);
            crate::opt::elide_lent_shares(body, tcx, &callees);
            // A copy whose source is never read again keeps one share instead
            // of two; it leaves alone any value whose release runs a cleanup.
            crate::opt::elide_dead_source_copies(body, tcx);
            if observes_releases(body, tcx) {
                return;
            }
            crate::opt::elide_moved_aggregate_shares(body, tcx);
            crate::opt::move_stored_rc_shares(body, tcx);
            crate::opt::elide_settled_guarded_walks(body);
            crate::opt::reduce_materialised_counts(body);
            crate::opt::sink_exit_releases(body, tcx);
            // A release sunk to the edge that leaves its local's blocks can
            // land right after the copy that moves the local out.
            crate::opt::elide_redundant_rc_pairs(body, tcx);
            crate::opt::compare_swapped_values_once(body, tcx, sign_ty);
        });
    }
    for_each_body(&mut bodies[start..], tcx, |body, tcx| {
        if !observes_releases(body, tcx) {
            crate::opt::forward_moved_temporaries(body, tcx);
        }
    });
    // After the passes that move and elide shares, which read the marker as
    // a use of the binding, so its share stays the binding's to its release.
    for_each_body(&mut bodies[start..], tcx, release_scope_bound_bindings);
    if tcx.has_cleanup_types() {
        for_each_body(&mut bodies[start..], tcx, drain_cleanups_at_returns);
    }
    // Perceus reuse: recycle a uniquely-owned block being released into a
    // same-type constructor in place. Runs last so it sees the final release
    // set; `GOS_RC_NO_REUSE` disables it for differential measurement and as a
    // safety escape hatch. Compiled-tier only (the bytecode VM does not consume
    // this MIR), and a runtime refcount check makes any mis-pairing fall back to
    // a fresh allocation rather than corrupt.
    if std::env::var_os("GOS_RC_NO_REUSE").is_none() {
        for_each_body(&mut bodies[start..], tcx, |body, tcx| {
            if !observes_releases(body, tcx) {
                crate::opt::insert_rc_reuse(body, tcx);
            }
        });
    }
    // After every pass that places or moves a release, so the releases it
    // finds past a region's pop are the final ones.
    for_each_body(
        &mut bodies[start..],
        tcx,
        crate::opt::release_region_values_before_pop,
    );
    for_each_body(
        &mut bodies[start..],
        tcx,
        crate::opt::narrow_slot_calls_to_blob_arms,
    );
    // After every pass that reads or writes a struct's fields as carriers,
    // so each of them sees an `Option` field as the carrier it stands for.
    for body in &mut bodies[start..] {
        niche_fields::encode_niche_fields(body, tcx);
    }
    // After every pass that places a release or recognises a copy by its
    // call, so the free a rewritten copy relies on is the final one.
    for_each_body(&mut bodies[start..], tcx, |body, tcx| {
        crate::opt::own_self_replaced_vec_fields(body);
        if !observes_releases(body, tcx) {
            crate::opt::own_copies_of_dying_vecs(body, tcx);
        }
    });
    // After every pass that places or removes a count, so the ones it takes
    // out with a block are all there are.
    let readers = frame_closures::capture_readers(bodies);
    if !readers.is_empty() {
        for body in &mut bodies[start..] {
            frame_closures::keep_closures_in_frame(body, &readers, tcx);
        }
    }
    let unit = tcx.unit();
    for_each_body(&mut bodies[start..], tcx, |body, tcx| {
        recorded_panics::raise_recorded_panics(body, tcx, unit);
    });
    // Last, so a closure it copies is copied whole and finished.
    address_params::mark_carrier_address_params(bodies, start, tcx);
    #[cfg(debug_assertions)]
    crate::verify::debug_verify_program(bodies, tcx);
    crate::rc_verify::check_program(&bodies[start..]);
}

pub(crate) mod address_params;
pub mod builder;
pub(crate) mod carrier_ref;
pub(crate) mod flat_carriers;
pub(crate) mod flat_enums;
mod frame_closures;
pub mod helpers;
pub(crate) mod instantiate;
mod niche_fields;
mod recorded_panics;

pub(crate) use builder::Builder;
pub use helpers::*;
