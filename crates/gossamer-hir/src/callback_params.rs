//! Callbacks the standard library calls own the parameters they write.
//!
//! A program's own call copies an argument its callee writes. The library's
//! calls (`xs.map(f)`, `opt.map(f)`) hand a callback the element where it
//! lies, so a callback that declares a parameter `mut` starts by taking a
//! value of its own: `|mut m| body` becomes `|m| { let mut m = m.clone(); body }`.
//! A named function used as a value is wrapped in a closure that calls it,
//! and that call copies as any other does.
//!
//! The accumulator of `fold` and `reduce` is the fold's own value, replaced by
//! what the callback answers, and a lock's `update` hands over a copy it made,
//! so those are written in place. A step that answers the element it was lent
//! answers a copy, since the next step writes what this one answered.

use std::collections::{HashMap, HashSet};

use gossamer_ast::Ident;
use gossamer_lex::Span;
use gossamer_resolve::DefId;
use gossamer_types::{Ty, TyCtxt, TyKind};

use crate::capture_cells::HANDLE_COLLECTION_DEFS;
use crate::ids::HirIdGenerator;
use crate::tree::{
    HirBlock, HirExpr, HirExprKind, HirFn, HirItem, HirItemKind, HirLiteral, HirParam, HirPat,
    HirPatKind, HirProgram, HirStmt, HirStmtKind, for_each_child_expr, for_each_child_expr_mut,
};

/// Gives every callback that writes a parameter a value of its own to write.
pub(crate) fn own_written_params(
    program: &mut HirProgram,
    tcx: &mut TyCtxt,
    ids: &mut HirIdGenerator,
) {
    let mut writers = HashMap::new();
    collect_writers(&program.items, tcx, &mut writers);
    let mut steps = HashSet::new();
    collect_step_functions(&program.items, &writers, &mut steps);
    let mut pass = Pass {
        tcx,
        ids,
        writers,
        steps,
        fold_steps: HashSet::new(),
        next: 0,
    };
    for item in &mut program.items {
        pass.visit_item(item);
    }
}

/// The functions in `writers` named as the step of a `fold` or a `reduce`
/// whose accumulator they write.
fn collect_step_functions(
    items: &[HirItem],
    writers: &HashMap<DefId, Writer>,
    steps: &mut HashSet<DefId>,
) {
    fn visit(expr: &HirExpr, writers: &HashMap<DefId, Writer>, steps: &mut HashSet<DefId>) {
        if let HirExprKind::MethodCall {
            name,
            args,
            owner: None,
            ..
        } = &expr.kind
            && is_fold(&name.name)
        {
            steps.extend(args.iter().filter_map(|arg| match &arg.kind {
                HirExprKind::Path { def: Some(def), .. }
                    if writers.get(def).is_some_and(|w| w.writes[0]) =>
                {
                    Some(*def)
                }
                _ => None,
            }));
        }
        for_each_child_expr(expr, &mut |child| visit(child, writers, steps));
    }
    let mut bodies: Vec<&HirBlock> = Vec::new();
    for item in items {
        match &item.kind {
            HirItemKind::Fn(decl) => bodies.extend(decl.body.as_ref().map(|body| &body.block)),
            HirItemKind::Impl(imp) => bodies.extend(method_blocks(&imp.methods)),
            HirItemKind::Trait(tr) => bodies.extend(method_blocks(&tr.methods)),
            HirItemKind::Const(_) | HirItemKind::Static(_) | HirItemKind::Adt(_) => {}
        }
    }
    for block in bodies {
        crate::tree::for_each_child_expr_in_block(block, &mut |expr| visit(expr, writers, steps));
    }
}

fn method_blocks(methods: &[HirFn]) -> impl Iterator<Item = &HirBlock> {
    methods
        .iter()
        .filter_map(|method| method.body.as_ref().map(|body| &body.block))
}

/// Whether the library method `name` replaces an accumulator it owns with
/// what its callback answers.
fn is_fold(name: &str) -> bool {
    matches!(name, "fold" | "reduce")
}

/// The functions that write a parameter whose storage a caller may share, with
/// their parameter types and which parameters those are.
fn collect_writers(items: &[HirItem], tcx: &TyCtxt, out: &mut HashMap<DefId, Writer>) {
    let mut note = |def: Option<DefId>, decl: &HirFn| {
        let writes: Vec<bool> = decl
            .params
            .iter()
            .map(|param| writes_shared_storage(tcx, &param.pattern))
            .collect();
        if let Some(def) = def
            && writes.contains(&true)
        {
            let params = decl.params.iter().map(|param| param.ty).collect();
            out.insert(
                def,
                Writer {
                    params,
                    ret: decl.ret,
                    writes,
                },
            );
        }
    };
    for item in items {
        if let HirItemKind::Fn(decl) = &item.kind {
            note(item.def, decl);
        }
    }
}

/// A function that writes one of its parameters.
struct Writer {
    params: Vec<Ty>,
    ret: Option<Ty>,
    writes: Vec<bool>,
}

/// Whether `pattern` binds, as `mut`, a value whose storage a copy shares.
fn writes_shared_storage(tcx: &TyCtxt, pattern: &HirPat) -> bool {
    let mut found = false;
    for_each_written_binding(pattern, &mut |_, ty| {
        found |= shares_storage(tcx, ty, &mut Vec::new());
    });
    found
}

/// Calls `on` with each `mut` binding of `pattern` and its type.
fn for_each_written_binding(pattern: &HirPat, on: &mut impl FnMut(&Ident, Ty)) {
    walk_bindings(pattern, &mut |name, mutable, ty| {
        if mutable {
            on(name, ty);
        }
    });
}

/// Calls `on` with each name `pattern` binds.
fn for_each_binding(pattern: &HirPat, on: &mut impl FnMut(&Ident)) {
    walk_bindings(pattern, &mut |name, _, _| on(name));
}

pub(crate) fn walk_bindings(pattern: &HirPat, on: &mut impl FnMut(&Ident, bool, Ty)) {
    match &pattern.kind {
        HirPatKind::Binding { name, mutable } => on(name, *mutable, pattern.ty),
        HirPatKind::At { name, mutable, sub } => {
            on(name, *mutable, pattern.ty);
            walk_bindings(sub, on);
        }
        HirPatKind::Tuple(parts)
        | HirPatKind::Variant { fields: parts, .. }
        | HirPatKind::Or(parts) => {
            for part in parts {
                walk_bindings(part, on);
            }
        }
        HirPatKind::Ref { inner, .. } => walk_bindings(inner, on),
        HirPatKind::Slice {
            prefix,
            rest,
            suffix,
        } => {
            for part in prefix.iter().chain(rest.as_deref()).chain(suffix) {
                walk_bindings(part, on);
            }
        }
        HirPatKind::Struct { fields, .. } => {
            for field in fields {
                match &field.pattern {
                    Some(sub) => walk_bindings(sub, on),
                    // The shorthand `P { x }` binds an immutable `x`.
                    None => on(&field.name, false, pattern.ty),
                }
            }
        }
        HirPatKind::Wildcard
        | HirPatKind::Literal(_)
        | HirPatKind::Rest
        | HirPatKind::Range { .. } => {}
    }
}

/// Whether two copies of a value of `ty` may reach one storage: a list, a map,
/// a set, a slot container, an enum node, or an aggregate of them. A type
/// with an `impl Drop` is a handle whose copies are meant to.
pub(crate) fn shares_storage(tcx: &TyCtxt, ty: Ty, seen: &mut Vec<Ty>) -> bool {
    if seen.contains(&ty) {
        return false;
    }
    if seen.is_empty() && tcx.is_scope_bound(ty) {
        return false;
    }
    seen.push(ty);
    let mut any = |tys: &[Ty]| tys.iter().any(|part| shares_storage(tcx, *part, seen));
    match tcx.kind_of(ty) {
        TyKind::Vec(_) | TyKind::Slice(_) | TyKind::HashMap { .. } => true,
        TyKind::Param { .. } | TyKind::Projection { .. } => true,
        TyKind::Tuple(parts) => any(parts),
        TyKind::Array { elem, .. } => any(&[*elem]),
        TyKind::Adt { def, substs } => {
            HANDLE_COLLECTION_DEFS.contains(&def.local)
                || (tcx.enum_variant_tys(*def).is_some() && tcx.is_rc_managed(ty))
                || any(&substs.types())
                || tcx.struct_field_tys(*def).is_some_and(&mut any)
                || tcx
                    .enum_variant_tys(*def)
                    .is_some_and(|variants| variants.iter().any(|fields| any(fields)))
        }
        _ => false,
    }
}

struct Pass<'a> {
    tcx: &'a mut TyCtxt,
    ids: &'a mut HirIdGenerator,
    writers: HashMap<DefId, Writer>,
    /// The functions used as the step of a `fold` or a `reduce`.
    steps: HashSet<DefId>,
    /// The locals of the current function whose every use is as the step of a
    /// `fold` or a `reduce`.
    fold_steps: HashSet<String>,
    next: u32,
}

/// What the call a callback is handed to does with its first parameter.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lends {
    /// Lends storage something else holds.
    Every,
    /// Hands over an accumulator as its first argument, and lends the rest.
    AfterFirst,
    /// Hands over every argument.
    None,
}

impl Pass<'_> {
    fn visit_item(&mut self, item: &mut HirItem) {
        match &mut item.kind {
            HirItemKind::Fn(decl) => {
                self.visit_fn(decl);
                if item.def.is_some_and(|def| self.steps.contains(&def))
                    && let Some(body) = &mut decl.body
                {
                    let mut lent = lent_names(&decl.params);
                    self.answer_copies_in_block(&mut body.block, &mut lent, Position::Answer);
                }
            }
            HirItemKind::Impl(imp) => imp.methods.iter_mut().for_each(|m| self.visit_fn(m)),
            HirItemKind::Trait(tr) => tr.methods.iter_mut().for_each(|m| self.visit_fn(m)),
            HirItemKind::Const(_) | HirItemKind::Static(_) | HirItemKind::Adt(_) => {}
        }
    }

    fn visit_fn(&mut self, decl: &mut HirFn) {
        let Some(body) = &mut decl.body else { return };
        self.fold_steps = fold_step_locals(&body.block);
        self.visit_block(&mut body.block);
    }

    fn visit_block(&mut self, block: &mut HirBlock) {
        for stmt in &mut block.stmts {
            match &mut stmt.kind {
                HirStmtKind::Let { pattern, init, .. } => {
                    if let Some(init) = init {
                        let step = matches!(&pattern.kind, HirPatKind::Binding { name, .. }
                            if self.fold_steps.contains(&name.name));
                        self.visit(
                            init,
                            if step {
                                Lends::AfterFirst
                            } else {
                                Lends::Every
                            },
                        );
                    }
                }
                HirStmtKind::Expr { expr, .. } | HirStmtKind::Defer(expr) => {
                    self.visit(expr, Lends::Every);
                }
                HirStmtKind::Item(item) => {
                    let outer = std::mem::take(&mut self.fold_steps);
                    self.visit_item(item);
                    self.fold_steps = outer;
                }
            }
        }
        if let Some(tail) = &mut block.tail {
            self.visit(tail, Lends::Every);
        }
    }

    fn visit(&mut self, expr: &mut HirExpr, lends: Lends) {
        match &mut expr.kind {
            HirExprKind::Block(block) => self.visit_block(block),
            HirExprKind::Closure { params, body, .. } => {
                self.visit(body, Lends::Every);
                self.own_params(params, body, lends);
            }
            HirExprKind::Path { .. } => self.wrap_writer(expr, lends),
            HirExprKind::Call { callee, args } => {
                // A function called by name copies what it is lent.
                if !matches!(callee.kind, HirExprKind::Path { .. }) {
                    self.visit(callee, Lends::Every);
                }
                for arg in args {
                    self.visit(arg, Lends::Every);
                }
            }
            HirExprKind::MethodCall {
                receiver,
                name,
                args,
                owner,
                ..
            } => {
                self.visit(receiver, Lends::Every);
                let lends = if owner.is_some() {
                    Lends::Every
                } else {
                    self.lent_by(receiver.ty, &name.name)
                };
                for arg in args {
                    self.visit(arg, lends);
                }
            }
            _ => for_each_child_expr_mut(expr, &mut |child| self.visit(child, Lends::Every)),
        }
    }

    /// What the library method `name` of `receiver` does with the values it
    /// calls a callback with.
    fn lent_by(&self, receiver: Ty, name: &str) -> Lends {
        if is_fold(name) {
            return Lends::AfterFirst;
        }
        let mut ty = receiver;
        while let TyKind::Ref { inner, .. } = self.tcx.kind_of(ty) {
            ty = *inner;
        }
        if let TyKind::Adt { def, .. } = self.tcx.kind_of(ty)
            && matches!(name, "update" | "with_write")
            && self
                .tcx
                .def_name(*def)
                .is_some_and(|name| name.starts_with("sync::"))
        {
            return Lends::None;
        }
        Lends::Every
    }

    /// Binds each parameter a closure writes to a copy at the top of its body.
    fn own_params(&mut self, params: &mut [HirParam], body: &mut HirExpr, lends: Lends) {
        let mut owned: Vec<(Ident, Ty)> = Vec::new();
        for (index, param) in params.iter_mut().enumerate() {
            if lends == Lends::None || (lends == Lends::AfterFirst && index == 0) {
                continue;
            }
            for_each_written_binding(&param.pattern, &mut |name, ty| {
                let new = owned.iter().all(|(seen, _)| seen.name != name.name);
                if new && shares_storage(self.tcx, ty, &mut Vec::new()) {
                    owned.push((name.clone(), ty));
                }
            });
        }
        if lends == Lends::AfterFirst
            && params
                .first()
                .is_some_and(|param| writes_shared_storage(self.tcx, &param.pattern))
        {
            let mut lent = lent_names(params);
            self.answer_copies(body, &mut lent, Position::Answer);
        }
        if owned.is_empty() {
            return;
        }
        let span = body.span;
        let ty = body.ty;
        let stmts = owned
            .into_iter()
            .map(|(name, ty)| {
                let receiver = self.path(&name.name, ty, span);
                let copy = self.expr(ty, span, clone_call(receiver));
                HirStmt {
                    id: self.ids.next(),
                    span,
                    kind: HirStmtKind::Let {
                        pattern: self.binding(&name.name, true, ty, span),
                        ty,
                        init: Some(copy),
                    },
                }
            })
            .collect();
        let inner = std::mem::replace(&mut body.kind, HirExprKind::Literal(HirLiteral::Unit));
        let tail = self.expr(ty, span, inner);
        body.kind = HirExprKind::Block(HirBlock {
            id: self.ids.next(),
            span,
            stmts,
            tail: Some(Box::new(tail)),
            ty,
            is_comptime: false,
        });
    }

    /// Replaces a function that writes a parameter, named as a value, with a
    /// closure that calls it.
    fn wrap_writer(&mut self, expr: &mut HirExpr, lends: Lends) {
        let HirExprKind::Path { def: Some(def), .. } = &expr.kind else {
            return;
        };
        let Some(writer) = self.writers.get(def) else {
            return;
        };
        let from = usize::from(lends == Lends::AfterFirst);
        if lends == Lends::None || !writer.writes.iter().skip(from).any(|writes| *writes) {
            return;
        }
        let substs: Vec<Option<Ty>> = match self.tcx.kind_of(expr.ty) {
            TyKind::FnDef { substs, .. } => substs.types().into_iter().map(Some).collect(),
            _ => Vec::new(),
        };
        let param_tys = writer.params.clone();
        let ret = writer.ret.unwrap_or_else(|| self.tcx.unit());
        let ret = gossamer_types::instantiate::subst_param_ty(self.tcx, ret, &substs);
        let span = expr.span;
        let mut params = Vec::with_capacity(param_tys.len());
        let mut args = Vec::with_capacity(param_tys.len());
        for ty in param_tys {
            let ty = gossamer_types::instantiate::subst_param_ty(self.tcx, ty, &substs);
            let name = format!("__callback_arg_{}", self.next);
            self.next += 1;
            params.push(HirParam {
                pattern: self.binding(&name, false, ty, span),
                ty,
                is_comptime: false,
            });
            args.push(self.path(&name, ty, span));
        }
        let callee = expr.clone();
        let body = self.expr(
            ret,
            span,
            HirExprKind::Call {
                callee: Box::new(callee),
                args,
            },
        );
        expr.kind = HirExprKind::Closure {
            params,
            ret: Some(ret),
            body: Box::new(body),
        };
    }
    /// Copies each value `block` answers that is a place one of `lent` names.
    fn answer_copies_in_block(
        &mut self,
        block: &mut HirBlock,
        lent: &mut HashSet<String>,
        at: Position,
    ) {
        for stmt in &mut block.stmts {
            match &mut stmt.kind {
                HirStmtKind::Let { init, .. } => {
                    if let Some(init) = init {
                        self.answer_copies(init, lent, Position::Within);
                    }
                }
                HirStmtKind::Expr { expr, .. } | HirStmtKind::Defer(expr) => {
                    self.answer_copies(expr, lent, Position::Within);
                }
                HirStmtKind::Item(_) => {}
            }
        }
        if let Some(tail) = &mut block.tail {
            self.answer_copies(tail, lent, at);
        }
    }

    /// Copies each value `expr` hands to the function's caller, by position
    /// `at` or a `return`, that is a place one of `lent` names.
    fn answer_copies(&mut self, expr: &mut HirExpr, lent: &mut HashSet<String>, at: Position) {
        if at == Position::Answer
            && place_root(expr).is_some_and(|root| lent.contains(root))
            && shares_storage(self.tcx, expr.ty, &mut Vec::new())
        {
            let (ty, span) = (expr.ty, expr.span);
            let kind = std::mem::replace(&mut expr.kind, HirExprKind::Literal(HirLiteral::Unit));
            let place = self.expr(ty, span, kind);
            expr.kind = clone_call(place);
            return;
        }
        match &mut expr.kind {
            HirExprKind::Closure { .. } => {}
            HirExprKind::Block(block) => self.answer_copies_in_block(block, lent, at),
            HirExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.answer_copies(condition, lent, Position::Within);
                self.answer_copies(then_branch, lent, at);
                if let Some(other) = else_branch {
                    self.answer_copies(other, lent, at);
                }
            }
            HirExprKind::Match { scrutinee, arms } => {
                self.answer_copies(scrutinee, lent, Position::Within);
                let from_lent = place_root(scrutinee).is_some_and(|root| lent.contains(root));
                for arm in arms {
                    let mut bound = lent.clone();
                    if from_lent {
                        for_each_binding(&arm.pattern, &mut |name| {
                            bound.insert(name.name.clone());
                        });
                    }
                    self.answer_copies(&mut arm.body, &mut bound, at);
                }
            }
            HirExprKind::Return(Some(value)) => {
                self.answer_copies(value, lent, Position::Answer);
            }
            // A loop in answer position answers what its `break`s carry.
            HirExprKind::Break {
                value: Some(value), ..
            } => self.answer_copies(value, lent, Position::Answer),
            _ => for_each_child_expr_mut(expr, &mut |child| {
                self.answer_copies(child, lent, Position::Within);
            }),
        }
    }

    fn expr(&mut self, ty: Ty, span: Span, kind: HirExprKind) -> HirExpr {
        HirExpr {
            id: self.ids.next(),
            span,
            ty,
            kind,
        }
    }

    fn path(&mut self, name: &str, ty: Ty, span: Span) -> HirExpr {
        self.expr(
            ty,
            span,
            HirExprKind::Path {
                segments: vec![Ident::new(name)],
                def: None,
            },
        )
    }

    fn binding(&mut self, name: &str, mutable: bool, ty: Ty, span: Span) -> HirPat {
        HirPat {
            id: self.ids.next(),
            span,
            ty,
            kind: HirPatKind::Binding {
                name: Ident::new(name),
                mutable,
            },
        }
    }
}

/// Whether an expression's value is what the function answers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Position {
    Answer,
    Within,
}

/// `value.clone()`.
pub(crate) fn clone_call(value: HirExpr) -> HirExprKind {
    HirExprKind::MethodCall {
        receiver: Box::new(value),
        name: Ident::new("clone"),
        args: Vec::new(),
        owner: None,
        bound_trait: None,
    }
}

/// The names a step binds from what it is lent: every parameter but the
/// accumulator.
fn lent_names(params: &[HirParam]) -> HashSet<String> {
    let mut names = HashSet::new();
    for param in params.iter().skip(1) {
        for_each_binding(&param.pattern, &mut |name| {
            names.insert(name.name.clone());
        });
    }
    names
}

/// The local a field, element, or bare path expression reads from.
pub(crate) fn place_root(expr: &HirExpr) -> Option<&str> {
    match &expr.kind {
        HirExprKind::Path { segments, .. } => match segments.as_slice() {
            [name] => Some(&name.name),
            _ => None,
        },
        HirExprKind::Field { receiver, .. } | HirExprKind::TupleIndex { receiver, .. } => {
            place_root(receiver)
        }
        HirExprKind::Index { base, .. } => place_root(base),
        _ => None,
    }
}

/// The locals of `block` bound to a closure and named only as the step of a
/// `fold` or a `reduce`, whose accumulator the closure may write in place.
fn fold_step_locals(block: &HirBlock) -> HashSet<String> {
    let mut uses = StepUses::default();
    crate::tree::for_each_child_expr_in_block(block, &mut |expr| uses.visit(expr));
    uses.steps.retain(|name| !uses.others.contains(name));
    uses.steps
}

#[derive(Default)]
struct StepUses {
    steps: HashSet<String>,
    others: HashSet<String>,
}

impl StepUses {
    fn visit(&mut self, expr: &HirExpr) {
        match &expr.kind {
            HirExprKind::Path { segments, .. } => {
                if let [name] = segments.as_slice() {
                    self.others.insert(name.name.clone());
                }
            }
            HirExprKind::MethodCall {
                receiver,
                name,
                args,
                owner: None,
                ..
            } if is_fold(&name.name) => {
                self.visit(receiver);
                for arg in args {
                    match &arg.kind {
                        HirExprKind::Path { segments, .. } if segments.len() == 1 => {
                            self.steps.insert(segments[0].name.clone());
                        }
                        _ => self.visit(arg),
                    }
                }
            }
            _ => for_each_child_expr(expr, &mut |child| self.visit(child)),
        }
    }
}
