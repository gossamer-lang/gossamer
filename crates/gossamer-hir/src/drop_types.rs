//! Types with `impl Drop`: shared handles whose `drop` runs exactly once,
//! when the last reference goes.
//!
//! A drop type `T` keeps its fields in one shared box: the record, a tuple of
//! the field types. `T` itself becomes `{ __box }`, so copying a `T` takes one
//! more share of the box, and every copy reads and writes the one record. A
//! read of field `N` is `__gos_drop_get(box, N)`, a copy of the field. A
//! write (an assignment, a method call on a field, `&mut` of a field) takes
//! the field out with `__gos_drop_take`, runs on it as a local, and gives it
//! back with a deferred `__gos_drop_set`, so the record holds the
//! field's final value on every way out of the write, an early `return` or a
//! panic included. The box is made with the type's drop glue,
//! `fn __drop_glue_N(box)`, which builds a `T` over the box and calls `drop`
//! on it. The runtime runs the glue once, when the box's last share goes, and
//! the release of the glue's own `T` then frees the box.
//!
//! Every use of `T`'s fields is rewritten: a literal builds the record and
//! calls the type's constructor, a read goes through `__gos_drop_get`, a write
//! through the take and set pair, `==` compares records, and a struct pattern
//! matches the record.

use std::collections::HashMap;

use gossamer_ast::Ident;
use gossamer_lex::Span;
use gossamer_resolve::DefId;
use gossamer_types::{Substs, Ty, TyCtxt, TyKind};

use crate::ids::HirIdGenerator;
use crate::tree::{
    FnOrigin, HirAdtKind, HirBinaryOp, HirBlock, HirBody, HirExpr, HirExprKind, HirFieldPat, HirFn,
    HirItem, HirItemKind, HirLiteral, HirParam, HirPat, HirPatKind, HirProgram, HirStmt,
    HirStmtKind, HirUnaryOp, for_each_child_expr_mut,
};

/// The parts of one drop type the rewrite needs.
#[derive(Clone)]
struct DropType {
    /// The type `T`.
    ty: Ty,
    /// The identity a `T` literal builds values under.
    identity: String,
    /// The declared field names, in order.
    fields: Vec<String>,
    /// The declared field types, in order.
    field_tys: Vec<Ty>,
    /// The record: a tuple of the field types.
    record: Ty,
    /// The shared box holding the record.
    box_ty: Ty,
    /// The constructor that wraps a record in a new `T`.
    constructor: String,
    /// The function that runs `drop` over a box whose last share went.
    glue: String,
}

/// Rewrites every type with an `impl Drop` into a shared handle.
/// The structs an `impl Drop` names, each once, in source order.
fn drop_impl_defs(program: &HirProgram, tcx: &TyCtxt) -> Vec<DefId> {
    let mut drop_defs: Vec<DefId> = Vec::new();
    for item in &program.items {
        if let HirItemKind::Impl(imp) = &item.kind
            && imp
                .trait_name
                .as_ref()
                .is_some_and(|name| name.name == "Drop")
            && let Some(TyKind::Adt { def, substs }) = tcx.kind(imp.self_ty)
            && substs.is_empty()
            && !drop_defs.contains(def)
        {
            drop_defs.push(*def);
        }
    }
    drop_defs
}

pub(crate) fn desugar_drop_types(
    program: &mut HirProgram,
    tcx: &mut TyCtxt,
    ids: &mut HirIdGenerator,
    identities: &HashMap<DefId, String>,
) {
    let drop_defs = drop_impl_defs(program, tcx);
    if drop_defs.is_empty() {
        return;
    }
    let mut types: HashMap<Ty, DropType> = HashMap::new();
    for item in &mut program.items {
        let HirItemKind::Adt(adt) = &mut item.kind else {
            continue;
        };
        // The item's own `self_ty` is not filled for a struct; its def is.
        let Some(def) = item.def.filter(|def| drop_defs.contains(def)) else {
            continue;
        };
        let self_ty = tcx.intern(TyKind::Adt {
            def,
            substs: Substs::new(),
        });
        let HirAdtKind::Struct(names) = &adt.kind else {
            continue;
        };
        let Some(field_tys) = tcx.struct_field_tys(def).map(<[Ty]>::to_vec) else {
            continue;
        };
        if field_tys.len() != names.len() {
            continue;
        }
        let record = tcx.intern(TyKind::Tuple(field_tys.clone()));
        let box_ty = tcx.frozen_ty(record);
        let fields: Vec<String> = names.iter().map(|name| name.name.clone()).collect();
        adt.kind = HirAdtKind::Struct(vec![Ident::new(BOX_FIELD)]);
        tcx.register_struct_fields(def, vec![box_ty]);
        tcx.register_drop_type(def);
        let identity = identities
            .get(&def)
            .cloned()
            .unwrap_or_else(|| adt.name.name.clone());
        types.insert(
            self_ty,
            DropType {
                ty: self_ty,
                identity,
                fields,
                field_tys,
                record,
                box_ty,
                constructor: format!("__drop_new_{}", def.local),
                glue: format!("__drop_glue_{}", def.local),
            },
        );
    }
    if types.is_empty() {
        return;
    }
    let tcx_unit = tcx.unit();
    let mut_methods = receiver_writing_methods(program, tcx);
    let mut pass = DropPass {
        tcx,
        ids,
        types,
        unit: tcx_unit,
        mut_methods,
        next: 0,
    };
    for item in &mut program.items {
        match &mut item.kind {
            HirItemKind::Fn(decl) => pass.visit_fn(decl),
            HirItemKind::Impl(imp) => imp.methods.iter_mut().for_each(|m| pass.visit_fn(m)),
            HirItemKind::Trait(tr) => tr.methods.iter_mut().for_each(|m| pass.visit_fn(m)),
            HirItemKind::Const(c) => pass.visit_expr(&mut c.value),
            HirItemKind::Static(s) => pass.visit_expr(&mut s.value),
            HirItemKind::Adt(_) => {}
        }
    }
    let mut drop_types: Vec<DropType> = pass.types.values().cloned().collect();
    drop_types.sort_by(|a, b| a.constructor.cmp(&b.constructor));
    for drop_type in drop_types {
        let item = pass.constructor(&drop_type);
        program.items.push(item);
        let item = pass.drop_glue(&drop_type);
        program.items.push(item);
    }
}

struct DropPass<'a> {
    tcx: &'a mut TyCtxt,
    ids: &'a mut HirIdGenerator,
    types: HashMap<Ty, DropType>,
    unit: Ty,
    /// `(type, method)` for each method declared `&mut self`.
    mut_methods: std::collections::HashSet<(Ty, String)>,
    /// Counter naming the bindings the rewrite introduces.
    next: u32,
}

impl DropPass<'_> {
    fn fresh_name(&mut self, stem: &str) -> String {
        let name = format!("__drop_{stem}_{}", self.next);
        self.next += 1;
        name
    }

    /// The drop type `ty` names, through references.
    fn drop_type(&self, ty: Ty) -> Option<DropType> {
        let mut ty = ty;
        while let Some(TyKind::Ref { inner, .. }) = self.tcx.kind(ty) {
            ty = *inner;
        }
        self.types.get(&ty).cloned()
    }

    fn visit_fn(&mut self, decl: &mut HirFn) {
        for param in &mut decl.params {
            self.visit_pat(&mut param.pattern);
        }
        if let Some(body) = decl.body.as_mut() {
            self.visit_block(&mut body.block);
        }
    }

    fn visit_block(&mut self, block: &mut HirBlock) {
        for stmt in &mut block.stmts {
            match &mut stmt.kind {
                HirStmtKind::Let { pattern, ty, init } => {
                    if let Some(init) = init.as_mut() {
                        self.visit_expr(init);
                    }
                    // `let T { a, b } = value` destructures the record.
                    if matches!(pattern.kind, HirPatKind::Struct { .. })
                        && let Some(drop_type) = self.drop_type(pattern.ty)
                        && let Some(value) = init.take()
                    {
                        let span = value.span;
                        *init = Some(self.read_record(value, &drop_type, span));
                        self.record_pattern(pattern, &drop_type);
                        *ty = drop_type.record;
                    }
                }
                HirStmtKind::Expr { expr, .. } | HirStmtKind::Defer(expr) => self.visit_expr(expr),
                HirStmtKind::Item(item) => match &mut item.kind {
                    HirItemKind::Fn(decl) => self.visit_fn(decl),
                    HirItemKind::Impl(imp) => {
                        imp.methods.iter_mut().for_each(|m| self.visit_fn(m));
                    }
                    _ => {}
                },
            }
        }
        if let Some(tail) = block.tail.as_mut() {
            self.visit_expr(tail);
        }
    }

    fn visit_pat(&mut self, _pat: &mut HirPat) {}

    fn visit_expr(&mut self, expr: &mut HirExpr) {
        // A write through a field of a drop type reads the record, writes
        // it, and gives it back; the rewrite visits what it wraps.
        if let Some(rewritten) = self.rewrite_write(expr) {
            *expr = rewritten;
            return;
        }
        if let HirExprKind::Block(block) = &mut expr.kind {
            self.visit_block(block);
            return;
        }
        for_each_child_expr_mut(expr, &mut |child| self.visit_expr(child));
        self.rewrite_read(expr);
    }

    /// A read of a field, a literal, an equality, or a match of a drop type,
    /// after its parts have been rewritten.
    fn rewrite_read(&mut self, expr: &mut HirExpr) {
        let span = expr.span;
        self.peek_read_operands(expr);
        match &mut expr.kind {
            HirExprKind::Field { receiver, name } => {
                let Some(drop_type) = self.drop_type(receiver.ty) else {
                    return;
                };
                let Some(index) = drop_type.fields.iter().position(|f| *f == name.name) else {
                    return;
                };
                let receiver = std::mem::replace(receiver.as_mut(), placeholder(span, self.unit));
                expr.kind = self.read_field(receiver, &drop_type, index, span).kind;
            }
            HirExprKind::Call { callee, args } if is_struct_literal(callee) => {
                let Some(drop_type) = self.types.get(&expr.ty).cloned() else {
                    return;
                };
                let args = std::mem::take(args);
                if let Some(built) = self.construct(args, &drop_type, span) {
                    expr.kind = built.kind;
                }
            }
            HirExprKind::Binary {
                op: HirBinaryOp::Eq | HirBinaryOp::Ne,
                lhs,
                rhs,
            } => {
                let Some(drop_type) = self.drop_type(lhs.ty) else {
                    return;
                };
                let left = std::mem::replace(lhs.as_mut(), placeholder(span, self.unit));
                let right = std::mem::replace(rhs.as_mut(), placeholder(span, self.unit));
                **lhs = self.read_record(left, &drop_type, span);
                **rhs = self.read_record(right, &drop_type, span);
            }
            HirExprKind::Match { scrutinee, arms } => {
                let Some(drop_type) = self.drop_type(scrutinee.ty) else {
                    return;
                };
                let structural = arms
                    .iter()
                    .any(|arm| matches!(arm.pattern.kind, HirPatKind::Struct { .. }))
                    && arms.iter().all(|arm| {
                        matches!(
                            arm.pattern.kind,
                            HirPatKind::Struct { .. } | HirPatKind::Wildcard
                        )
                    });
                if !structural {
                    return;
                }
                let held = std::mem::replace(scrutinee.as_mut(), placeholder(span, self.unit));
                **scrutinee = self.read_record(held, &drop_type, span);
                for arm in arms.iter_mut() {
                    self.record_pattern(&mut arm.pattern, &drop_type);
                }
            }
            _ => {}
        }
    }

    /// `value.__box`: the box a drop value shares its record through.
    fn box_of(&mut self, value: HirExpr, drop_type: &DropType, span: Span) -> HirExpr {
        HirExpr {
            id: self.ids.next(),
            span,
            ty: drop_type.box_ty,
            kind: HirExprKind::Field {
                receiver: Box::new(value),
                name: Ident::new(BOX_FIELD),
            },
        }
    }

    /// `index` as an `i64` literal.
    fn index_literal(&mut self, index: usize, span: Span) -> HirExpr {
        let ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
        HirExpr {
            id: self.ids.next(),
            span,
            ty,
            kind: HirExprKind::Literal(HirLiteral::Int(index.to_string())),
        }
    }

    /// The empty name of a tuple position in a path.
    fn empty_name(&mut self, span: Span) -> HirExpr {
        let ty = self.tcx.string_ty();
        HirExpr {
            id: self.ids.next(),
            span,
            ty,
            kind: HirExprKind::Literal(HirLiteral::String(String::new())),
        }
    }

    /// A call of the box intrinsic `name` answering `ty`.
    fn box_call(&mut self, name: &str, args: Vec<HirExpr>, ty: Ty, span: Span) -> HirExpr {
        let error = self.tcx.error_ty();
        let callee = self.path(name, error, span);
        HirExpr {
            id: self.ids.next(),
            span,
            ty,
            kind: HirExprKind::Call {
                callee: Box::new(callee),
                args,
            },
        }
    }

    /// `__gos_drop_get(value.__box, N)`: a copy of field `index` of a drop
    /// value.
    fn read_field(
        &mut self,
        value: HirExpr,
        drop_type: &DropType,
        index: usize,
        span: Span,
    ) -> HirExpr {
        let boxed = self.box_of(value, drop_type, span);
        let index_arg = self.index_literal(index, span);
        // A path step names its position, and a struct field its name; the
        // record is a tuple, so the name is empty.
        let name_arg = self.empty_name(span);
        self.box_call(
            DROP_GET,
            vec![boxed, index_arg, name_arg],
            drop_type.field_tys[index],
            span,
        )
    }

    /// `__gos_drop_take(value.__box, N)`: field `index` of a drop value,
    /// taken out for a write that gives it back.
    fn take_field(
        &mut self,
        value: HirExpr,
        drop_type: &DropType,
        index: usize,
        span: Span,
    ) -> HirExpr {
        let boxed = self.box_of(value, drop_type, span);
        let index_arg = self.index_literal(index, span);
        self.box_call(
            DROP_TAKE,
            vec![boxed, index_arg],
            drop_type.field_tys[index],
            span,
        )
    }

    /// `__gos_drop_set(value.__box, N, field)`: replaces field `index` of a
    /// drop value.
    fn write_field(
        &mut self,
        value: HirExpr,
        field: HirExpr,
        drop_type: &DropType,
        index: usize,
        span: Span,
    ) -> HirExpr {
        let boxed = self.box_of(value, drop_type, span);
        let index_arg = self.index_literal(index, span);
        let unit = self.tcx.unit();
        self.box_call(DROP_SET, vec![boxed, index_arg, field], unit, span)
    }

    /// The record a drop value holds: a tuple of every field, the value read
    /// once.
    fn read_record(&mut self, value: HirExpr, drop_type: &DropType, span: Span) -> HirExpr {
        let handle_name = self.fresh_name("whole");
        let handle_ty = value.ty;
        let bind = self.let_stmt(&handle_name, handle_ty, value, false, span);
        let elems = (0..drop_type.fields.len())
            .map(|index| {
                let handle = self.path(&handle_name, handle_ty, span);
                self.read_field(handle, drop_type, index, span)
            })
            .collect();
        let record = HirExpr {
            id: self.ids.next(),
            span,
            ty: drop_type.record,
            kind: HirExprKind::Tuple(elems),
        };
        self.block(vec![bind], Some(record), drop_type.record, span)
    }

    /// A struct pattern on a drop type, as the tuple pattern on its record.
    fn record_pattern(&mut self, pat: &mut HirPat, drop_type: &DropType) {
        let HirPatKind::Struct { fields, .. } = &mut pat.kind else {
            pat.ty = drop_type.record;
            return;
        };
        let mut elems = Vec::with_capacity(drop_type.fields.len());
        for (name, ty) in drop_type.fields.iter().zip(&drop_type.field_tys) {
            let given = fields.iter_mut().find(|field| field.name.name == *name);
            let elem = match given {
                Some(HirFieldPat {
                    pattern: Some(sub), ..
                }) => std::mem::replace(
                    sub,
                    HirPat {
                        id: self.ids.next(),
                        span: pat.span,
                        ty: *ty,
                        kind: HirPatKind::Wildcard,
                    },
                ),
                Some(HirFieldPat {
                    name: field,
                    pattern: None,
                }) => HirPat {
                    id: self.ids.next(),
                    span: pat.span,
                    ty: *ty,
                    kind: HirPatKind::Binding {
                        name: field.clone(),
                        mutable: false,
                    },
                },
                None => HirPat {
                    id: self.ids.next(),
                    span: pat.span,
                    ty: *ty,
                    kind: HirPatKind::Wildcard,
                },
            };
            elems.push(elem);
        }
        pat.kind = HirPatKind::Tuple(elems);
        pat.ty = drop_type.record;
    }

    /// `__struct("T", "f", v, …)` of a drop type: the constructor called on
    /// the record, its fields in declared order. `None` when the literal
    /// builds the handle itself.
    fn construct(
        &mut self,
        args: Vec<HirExpr>,
        drop_type: &DropType,
        span: Span,
    ) -> Option<HirExpr> {
        let mut given: HashMap<String, HirExpr> = HashMap::new();
        let mut rest = args.into_iter().skip(1);
        while let (Some(name), Some(value)) = (rest.next(), rest.next()) {
            let HirExprKind::Literal(HirLiteral::String(name)) = name.kind else {
                return None;
            };
            if name == BOX_FIELD {
                return None;
            }
            given.insert(name, value);
        }
        let mut stmts = Vec::new();
        let base = given.remove("__base").map(|base| {
            let name = self.fresh_name("base");
            let record = self.read_record(base, drop_type, span);
            stmts.push(self.let_stmt(&name, drop_type.record, record, false, span));
            name
        });
        let mut elems = Vec::with_capacity(drop_type.fields.len());
        for (index, (name, ty)) in drop_type
            .fields
            .iter()
            .zip(&drop_type.field_tys)
            .enumerate()
        {
            let value = match (given.remove(name), &base) {
                (Some(value), _) => value,
                (None, Some(base)) => {
                    let record = self.path(base, drop_type.record, span);
                    HirExpr {
                        id: self.ids.next(),
                        span,
                        ty: *ty,
                        kind: HirExprKind::TupleIndex {
                            receiver: Box::new(record),
                            index: u32::try_from(index).unwrap_or(0),
                        },
                    }
                }
                (None, None) => return None,
            };
            elems.push(value);
        }
        let record = HirExpr {
            id: self.ids.next(),
            span,
            ty: drop_type.record,
            kind: HirExprKind::Tuple(elems),
        };
        let callee = self.path(&drop_type.constructor, drop_type.ty, span);
        let call = HirExpr {
            id: self.ids.next(),
            span,
            ty: drop_type.ty,
            kind: HirExprKind::Call {
                callee: Box::new(callee),
                args: vec![record],
            },
        };
        if stmts.is_empty() {
            return Some(call);
        }
        Some(self.block(stmts, Some(call), drop_type.ty, span))
    }

    /// The rewrite of `expr` when it writes through a field of a drop type:
    /// an assignment to such a place, a method call on one, or a call that
    /// lends one with `&mut`. The field is taken out of the record, written
    /// as a local, and given back by a `defer`, which runs on every way out of
    /// the block, an early `return` or a panic included.
    fn rewrite_write(&mut self, expr: &mut HirExpr) -> Option<HirExpr> {
        if !self.writes_drop_field(expr) {
            return None;
        }
        // The value, the arguments, and the indices of the place are read
        // before the field is taken, as a two-phase borrow reads them, so they
        // see the record as it was.
        let mut stmts = Vec::new();
        self.hoist_operands(expr, &mut stmts);
        let span = expr.span;
        if let Some(stored) = self.replace_whole_field(expr, &mut stmts) {
            stmts.push(stored);
            let unit = self.tcx.unit();
            return Some(self.block(stmts, None, unit, span));
        }
        // Every field the write goes through is taken out and given back: the
        // place an assignment or a writing method names, and the place each
        // `&mut` argument lends. A field two of them reach through the same
        // handle is taken once, and both name the one local.
        let mut taken: Vec<TakenField> = Vec::new();
        let mut took = false;
        match &mut expr.kind {
            HirExprKind::Assign { place, .. } => {
                took |= self.take_written_field(place, &mut stmts, &mut taken, span);
            }
            HirExprKind::MethodCall {
                receiver,
                name,
                args,
                ..
            } => {
                if self.method_writes(receiver, &name.name) {
                    took |= self.take_written_field(receiver, &mut stmts, &mut taken, span);
                }
                for arg in args.iter_mut() {
                    if let Some(operand) = self.lent_drop_field(arg) {
                        took |= self.take_written_field(operand, &mut stmts, &mut taken, span);
                    }
                }
            }
            HirExprKind::Call { args, .. } => {
                for arg in args.iter_mut() {
                    if let Some(operand) = self.lent_drop_field(arg) {
                        took |= self.take_written_field(operand, &mut stmts, &mut taken, span);
                    }
                }
            }
            _ => {}
        }
        if !took {
            return None;
        }
        // The rest of the write (its value, its arguments, the place below
        // the record) is rewritten as any other expression is.
        let mut write = std::mem::replace(expr, placeholder(span, self.unit));
        for_each_child_expr_mut(&mut write, &mut |child| self.visit_expr(child));
        let value_ty = write.ty;
        let unit = self.tcx.unit();
        let answers = !matches!(self.tcx.kind(value_ty), Some(TyKind::Unit | TyKind::Never));
        if answers {
            return Some(self.block(stmts, Some(write), value_ty, span));
        }
        stmts.push(self.expr_stmt(write));
        Some(self.block(stmts, None, unit, span))
    }

    /// The store for `value.field = new`, which needs nothing from the old
    /// field. `None` when `expr` writes only part of a field or is no
    /// assignment.
    fn replace_whole_field(
        &mut self,
        expr: &mut HirExpr,
        stmts: &mut Vec<HirStmt>,
    ) -> Option<HirStmt> {
        let span = expr.span;
        let HirExprKind::Assign { place, value } = &mut expr.kind else {
            return None;
        };
        let HirExprKind::Field { receiver, name } = &mut place.kind else {
            return None;
        };
        let mut owner = receiver.ty;
        while let Some(TyKind::Ref { inner, .. }) = self.tcx.kind(owner) {
            owner = *inner;
        }
        let drop_type = self.drop_type(owner)?;
        let index = drop_type.fields.iter().position(|f| *f == name.name)?;
        let field_ty = drop_type.field_tys[index];
        let mut handle = std::mem::replace(receiver.as_mut(), placeholder(span, self.unit));
        let mut new = std::mem::replace(value.as_mut(), placeholder(span, self.unit));
        self.visit_expr(&mut handle);
        self.visit_expr(&mut new);
        // The binding copies `new`, so the field stays independent of it.
        let stored = self.fresh_name("field");
        stmts.push(self.let_stmt(&stored, field_ty, new, true, span));
        let stored = self.path(&stored, field_ty, span);
        let store = self.write_field(handle, stored, &drop_type, index, span);
        Some(self.expr_stmt(store))
    }

    /// The place `arg` lends when it is `&mut` of a place that goes through a
    /// field of a drop value.
    fn lent_drop_field<'e>(&self, arg: &'e mut HirExpr) -> Option<&'e mut HirExpr> {
        match &mut arg.kind {
            HirExprKind::Unary {
                op: HirUnaryOp::RefMut,
                operand,
            } if self.written_field(operand).is_some() => Some(operand.as_mut()),
            _ => None,
        }
    }

    /// Takes the drop-value field nearest the write in `place` into a local
    /// of its own, gives it back with a deferred set, and names the local in
    /// the field's place; answers whether there was such a field.
    fn take_written_field(
        &mut self,
        place: &mut HirExpr,
        stmts: &mut Vec<HirStmt>,
        taken: &mut Vec<TakenField>,
        span: Span,
    ) -> bool {
        let Some((drop_type, index)) = self.written_field(place) else {
            return false;
        };
        // Take the drop value the field is read from out of the place.
        let Some(handle_slot) = written_field_slot(place, &self.types, self.tcx) else {
            return false;
        };
        let HirExprKind::Field { receiver, .. } = &mut handle_slot.kind else {
            return false;
        };
        let key = place_key(receiver).map(|handle| (handle, index));
        if let Some(key) = &key
            && let Some(earlier) = taken.iter().find(|field| field.key == *key)
        {
            let (name, ty) = (earlier.local.clone(), earlier.ty);
            handle_slot.kind = self.path(&name, ty, span).kind;
            return true;
        }
        let mut handle = std::mem::replace(receiver.as_mut(), placeholder(span, self.unit));
        self.visit_expr(&mut handle);
        let field_name = self.fresh_name("field");
        // A handle named by a binding is read where it is; any other is
        // evaluated once, into a binding of its own.
        let handle = if matches!(handle.kind, HirExprKind::Path { .. }) {
            handle
        } else {
            let handle_name = self.fresh_name("handle");
            let handle_ty = handle.ty;
            stmts.push(self.let_stmt(&handle_name, handle_ty, handle, false, span));
            self.path(&handle_name, handle_ty, span)
        };
        let field_index = index as usize;
        let field_ty = drop_type.field_tys[field_index];
        let take = self.take_field(handle.clone(), &drop_type, field_index, span);
        stmts.push(self.let_stmt(&field_name, field_ty, take, true, span));
        let mut handle_path = handle;
        handle_path.id = self.ids.next();
        let field_path = self.path(&field_name, field_ty, span);
        let give_back = self.write_field(handle_path, field_path, &drop_type, field_index, span);
        stmts.push(HirStmt {
            id: self.ids.next(),
            span,
            kind: HirStmtKind::Defer(give_back),
        });
        handle_slot.kind = self.path(&field_name, field_ty, span).kind;
        if let Some(key) = key {
            taken.push(TakenField {
                key,
                local: field_name,
                ty: field_ty,
            });
        }
        true
    }

    /// Whether `expr` writes through a field of a drop value.
    fn writes_drop_field(&self, expr: &HirExpr) -> bool {
        match &expr.kind {
            HirExprKind::Assign { place, .. } => self.written_field(place).is_some(),
            HirExprKind::MethodCall {
                receiver,
                name,
                args,
                ..
            } => {
                (self.method_writes(receiver, &name.name) && self.written_field(receiver).is_some())
                    || args.iter().any(|arg| self.lends_drop_field(arg))
            }
            HirExprKind::Call { args, .. } => args.iter().any(|arg| self.lends_drop_field(arg)),
            _ => false,
        }
    }

    /// Whether `arg` is `&mut` of a place that goes through a field of a drop
    /// value.
    fn lends_drop_field(&self, arg: &HirExpr) -> bool {
        matches!(&arg.kind, HirExprKind::Unary { op: HirUnaryOp::RefMut, operand }
            if self.written_field(operand).is_some())
    }

    /// Turns the field reads `expr` only reads into peeks: the receiver of a
    /// method that leaves it alone and returns a value with nowhere to hold
    /// it, the operands of a comparison, and the base of an index read. A peek reads the field where it
    /// lies, with no copy of its own, which nothing can tell from a copy that
    /// is read and dropped at once.
    fn peek_read_operands(&mut self, expr: &mut HirExpr) {
        let answer_holds_nothing = self.holds_nothing(expr.ty);
        match &mut expr.kind {
            HirExprKind::MethodCall { receiver, name, .. }
                if answer_holds_nothing && !self.method_writes(receiver, &name.name) =>
            {
                Self::turn_into_peek(receiver);
            }
            HirExprKind::Binary {
                op:
                    HirBinaryOp::Eq
                    | HirBinaryOp::Ne
                    | HirBinaryOp::Lt
                    | HirBinaryOp::Le
                    | HirBinaryOp::Gt
                    | HirBinaryOp::Ge,
                lhs,
                rhs,
            } => {
                Self::turn_into_peek(lhs);
                Self::turn_into_peek(rhs);
            }
            // `h.shards.links[0]` reads one element, which takes its own
            // copy, so the vector is read in place rather than copied whole.
            HirExprKind::Index { base, .. } => Self::turn_into_peek(base),
            _ => {}
        }
    }

    /// Whether a value of `ty` has nowhere to hold a container: a number, a
    /// `bool`, a `char`, `()`, or a `String`.
    fn holds_nothing(&self, ty: Ty) -> bool {
        matches!(
            self.tcx.kind(ty),
            Some(
                TyKind::Int(_)
                    | TyKind::Float(_)
                    | TyKind::Bool
                    | TyKind::Char
                    | TyKind::Unit
                    | TyKind::String
            )
        )
    }

    /// Makes `operand`, when it is a field read, a peek of the field.
    fn turn_into_peek(operand: &mut HirExpr) {
        if let HirExprKind::Call { callee, .. } = &mut operand.kind
            && let HirExprKind::Path { segments, .. } = &mut callee.kind
            && let [only] = segments.as_mut_slice()
            && only.name == DROP_GET
        {
            *only = Ident::new(DROP_PEEK);
        }
    }

    /// Whether calling `method` on `receiver` writes the receiver: a container
    /// mutator, or a method declared `&mut self`.
    fn method_writes(&self, receiver: &HirExpr, method: &str) -> bool {
        let mut ty = receiver.ty;
        while let Some(TyKind::Ref { inner, .. }) = self.tcx.kind(ty) {
            ty = *inner;
        }
        // A method on a handle changes what the handle shares, never the
        // record's slot that holds it, so the record is only read; taking the
        // field out would write the record behind any lock the handle is.
        if self.shares_behind_handle(ty) {
            return false;
        }
        gossamer_types::is_mutating_method_name(method)
            || self.mut_methods.contains(&(ty, method.to_string()))
    }

    /// Whether a value of `ty` is a handle onto state every copy shares: a
    /// standard library handle (a lock, a cell, an atomic, a file), a channel
    /// end, a goroutine handle, or another drop type.
    fn shares_behind_handle(&self, ty: Ty) -> bool {
        if self.types.contains_key(&ty) {
            return true;
        }
        match self.tcx.kind(ty) {
            Some(TyKind::Sender(_) | TyKind::Receiver(_) | TyKind::JoinHandle(_)) => true,
            Some(TyKind::Adt { def, .. }) => {
                def.local >= u32::MAX - gossamer_types::HANDLE_SENTINEL_SPAN
            }
            _ => false,
        }
    }

    /// Binds each operand of the write `expr` the field's value does not
    /// flow through (its value, its arguments, the indices of its place) to a
    /// local of its own, in evaluation order, and names the local in its place.
    fn hoist_operands(&mut self, expr: &mut HirExpr, stmts: &mut Vec<HirStmt>) {
        match &mut expr.kind {
            HirExprKind::Assign { place, value } => {
                self.hoist_place_indices(place, stmts);
                self.hoist(value, stmts);
            }
            HirExprKind::MethodCall { receiver, args, .. } => {
                self.hoist_place_indices(receiver, stmts);
                self.hoist_args(args, stmts);
            }
            HirExprKind::Call { args, .. } => self.hoist_args(args, stmts),
            _ => {}
        }
    }

    /// Hoists each argument of a write, or, for a `&mut` argument that lends
    /// a place through a drop field, the indices of that place.
    fn hoist_args(&mut self, args: &mut [HirExpr], stmts: &mut Vec<HirStmt>) {
        for arg in args.iter_mut() {
            if self.lends_drop_field(arg) {
                if let HirExprKind::Unary { operand, .. } = &mut arg.kind {
                    self.hoist_place_indices(operand, stmts);
                }
            } else {
                self.hoist(arg, stmts);
            }
        }
    }

    /// Hoists the index of every `[..]` in the place `place`.
    fn hoist_place_indices(&mut self, place: &mut HirExpr, stmts: &mut Vec<HirStmt>) {
        match &mut place.kind {
            HirExprKind::Index { base, index } => {
                self.hoist_place_indices(base, stmts);
                self.hoist(index, stmts);
            }
            HirExprKind::Field { receiver, .. } | HirExprKind::TupleIndex { receiver, .. } => {
                self.hoist_place_indices(receiver, stmts);
            }
            HirExprKind::Unary {
                op: HirUnaryOp::Deref,
                operand,
            } => self.hoist_place_indices(operand, stmts),
            _ => {}
        }
    }

    /// Binds `operand` to a local of its own, rewritten first, unless it is a
    /// literal, a name, or a closure, which read nothing when evaluated.
    fn hoist(&mut self, operand: &mut HirExpr, stmts: &mut Vec<HirStmt>) {
        if matches!(
            operand.kind,
            HirExprKind::Literal(_)
                | HirExprKind::Path { .. }
                | HirExprKind::Closure { .. }
                | HirExprKind::LiftedClosure { .. }
                | HirExprKind::Placeholder
        ) {
            return;
        }
        let span = operand.span;
        let ty = operand.ty;
        let mut value = std::mem::replace(operand, placeholder(span, self.unit));
        self.visit_expr(&mut value);
        let name = self.fresh_name("operand");
        stmts.push(self.let_stmt(&name, ty, value, false, span));
        *operand = self.path(&name, ty, span);
    }

    /// The drop type and field index of the field of a drop value a write to
    /// `place` goes through: the one nearest the write.
    fn written_field(&self, place: &HirExpr) -> Option<(DropType, u32)> {
        let mut current = place;
        loop {
            match &current.kind {
                HirExprKind::Field { receiver, name } => {
                    if let Some(drop_type) = self.drop_type(receiver.ty)
                        && let Some(index) = drop_type.fields.iter().position(|f| *f == name.name)
                    {
                        return Some((drop_type, u32::try_from(index).unwrap_or(0)));
                    }
                    current = receiver;
                }
                HirExprKind::TupleIndex { receiver, .. }
                | HirExprKind::Index { base: receiver, .. } => current = receiver,
                HirExprKind::Unary {
                    op: HirUnaryOp::Deref,
                    operand,
                } => current = operand,
                _ => return None,
            }
        }
    }

    fn path(&mut self, name: &str, ty: Ty, span: Span) -> HirExpr {
        HirExpr {
            id: self.ids.next(),
            span,
            ty,
            kind: HirExprKind::Path {
                segments: vec![Ident::new(name)],
                def: None,
            },
        }
    }

    fn let_stmt(
        &mut self,
        name: &str,
        ty: Ty,
        init: HirExpr,
        mutable: bool,
        span: Span,
    ) -> HirStmt {
        HirStmt {
            id: self.ids.next(),
            span,
            kind: HirStmtKind::Let {
                pattern: HirPat {
                    id: self.ids.next(),
                    span,
                    ty,
                    kind: HirPatKind::Binding {
                        name: Ident::new(name),
                        mutable,
                    },
                },
                ty,
                init: Some(init),
            },
        }
    }

    fn expr_stmt(&mut self, expr: HirExpr) -> HirStmt {
        HirStmt {
            id: self.ids.next(),
            span: expr.span,
            kind: HirStmtKind::Expr {
                expr,
                has_semi: true,
            },
        }
    }

    fn block(&mut self, stmts: Vec<HirStmt>, tail: Option<HirExpr>, ty: Ty, span: Span) -> HirExpr {
        HirExpr {
            id: self.ids.next(),
            span,
            ty,
            kind: HirExprKind::Block(HirBlock {
                id: self.ids.next(),
                span,
                stmts,
                tail: tail.map(Box::new),
                ty,
                is_comptime: false,
            }),
        }
    }

    /// `T { __box }` over the box `boxed`.
    fn handle_literal(&mut self, drop_type: &DropType, boxed: HirExpr, span: Span) -> HirExpr {
        let string_ty = self.tcx.string_ty();
        let text = |pass: &mut Self, text: &str| HirExpr {
            id: pass.ids.next(),
            span,
            ty: string_ty,
            kind: HirExprKind::Literal(HirLiteral::String(text.to_string())),
        };
        let error = self.tcx.error_ty();
        let callee = self.path("__struct", error, span);
        let args = vec![
            text(self, &drop_type.identity),
            text(self, BOX_FIELD),
            boxed,
        ];
        HirExpr {
            id: self.ids.next(),
            span,
            ty: drop_type.ty,
            kind: HirExprKind::Call {
                callee: Box::new(callee),
                args,
            },
        }
    }

    /// `fn __drop_new_N(record) -> T`: the box holding the record, made with
    /// the type's drop glue.
    fn constructor(&mut self, drop_type: &DropType) -> HirItem {
        let span = Span::default();
        let boxed = "__drop_box";
        let record = self.path("__drop_record", drop_type.record, span);
        let string_ty = self.tcx.string_ty();
        let glue = HirExpr {
            id: self.ids.next(),
            span,
            ty: string_ty,
            kind: HirExprKind::Literal(HirLiteral::String(drop_type.glue.clone())),
        };
        let new_box = self.box_call(DROP_BOX_NEW, vec![record, glue], drop_type.box_ty, span);
        let stmts = vec![self.let_stmt(boxed, drop_type.box_ty, new_box, false, span)];
        let handle_box = self.path(boxed, drop_type.box_ty, span);
        let handle = self.handle_literal(drop_type, handle_box, span);
        self.constructor_item(drop_type, stmts, handle, span)
    }

    /// `fn __drop_glue_N(box)`: calls `drop` on a `T` over a box whose last
    /// share went. The runtime runs it once per box, so the release of this
    /// `T` frees the box rather than running `drop` again.
    fn drop_glue(&mut self, drop_type: &DropType) -> HirItem {
        let span = Span::default();
        let unit = self.tcx.unit();
        let boxed = "__drop_box";
        let shared_box = self.path(boxed, drop_type.box_ty, span);
        let last_value = self.handle_literal(drop_type, shared_box, span);
        let last = "__drop_last";
        let bind_last = self.let_stmt(last, drop_type.ty, last_value, true, span);
        let mut_ref = self.tcx.intern(TyKind::Ref {
            mutability: gossamer_types::Mutbl::Mut,
            inner: drop_type.ty,
        });
        let receiver = self.path(last, drop_type.ty, span);
        let receiver = HirExpr {
            id: self.ids.next(),
            span,
            ty: mut_ref,
            kind: HirExprKind::Unary {
                op: HirUnaryOp::RefMut,
                operand: Box::new(receiver),
            },
        };
        let callee = self.path(&format!("{}::drop", drop_type.identity), unit, span);
        let run_drop = HirExpr {
            id: self.ids.next(),
            span,
            ty: unit,
            kind: HirExprKind::Call {
                callee: Box::new(callee),
                args: vec![receiver],
            },
        };
        let run_drop = self.expr_stmt(run_drop);
        let block = HirBlock {
            id: self.ids.next(),
            span,
            stmts: vec![bind_last, run_drop],
            tail: None,
            ty: unit,
            is_comptime: false,
        };
        HirItem {
            id: self.ids.next(),
            span,
            def: None,
            module_path: Vec::new(),
            kind: HirItemKind::Fn(HirFn {
                name: Ident::new(&drop_type.glue),
                params: vec![HirParam {
                    pattern: HirPat {
                        id: self.ids.next(),
                        span,
                        ty: drop_type.box_ty,
                        kind: HirPatKind::Binding {
                            name: Ident::new(boxed),
                            mutable: false,
                        },
                    },
                    ty: drop_type.box_ty,
                    is_comptime: false,
                }],
                ret: Some(unit),
                body: Some(HirBody { block }),
                is_unsafe: false,
                is_comptime: false,
                has_self: false,
                origin: FnOrigin::Declared,
                foreign_link: None,
                foreign_symbol: None,
                export_symbol: None,
                span,
            }),
        }
    }

    /// The constructor function of `drop_type`, taking its record and
    /// answering the handle `stmts` build and `handle` names.
    fn constructor_item(
        &mut self,
        drop_type: &DropType,
        stmts: Vec<HirStmt>,
        handle: HirExpr,
        span: Span,
    ) -> HirItem {
        let block = HirBlock {
            id: self.ids.next(),
            span,
            stmts,
            tail: Some(Box::new(handle)),
            ty: drop_type.ty,
            is_comptime: false,
        };
        HirItem {
            id: self.ids.next(),
            span,
            def: None,
            module_path: Vec::new(),
            kind: HirItemKind::Fn(HirFn {
                name: Ident::new(&drop_type.constructor),
                params: vec![HirParam {
                    pattern: HirPat {
                        id: self.ids.next(),
                        span,
                        ty: drop_type.record,
                        kind: HirPatKind::Binding {
                            name: Ident::new("__drop_record"),
                            mutable: false,
                        },
                    },
                    ty: drop_type.record,
                    is_comptime: false,
                }],
                ret: Some(drop_type.ty),
                body: Some(HirBody { block }),
                is_unsafe: false,
                is_comptime: false,
                has_self: false,
                origin: FnOrigin::Declared,
                foreign_link: None,
                foreign_symbol: None,
                export_symbol: None,
                span,
            }),
        }
    }
}

/// The handle field holding the box.
const BOX_FIELD: &str = "__box";

/// The intrinsic that boxes a record.
const DROP_BOX_NEW: &str = "__gos_drop_box_new";

/// The intrinsic answering a copy of one field of a boxed record.
const DROP_GET: &str = "__gos_drop_get";

/// The intrinsic reading one field of a boxed record where it lies, for a
/// read that keeps nothing of it.
const DROP_PEEK: &str = "__gos_drop_peek";

/// The intrinsic taking one field out of a boxed record for a write.
const DROP_TAKE: &str = "__gos_drop_take";

/// The intrinsic replacing one field of a boxed record.
const DROP_SET: &str = "__gos_drop_set";

fn placeholder(span: Span, ty: Ty) -> HirExpr {
    HirExpr {
        id: crate::ids::HirId(u32::MAX),
        span,
        ty,
        kind: HirExprKind::Placeholder,
    }
}

/// A field one write has taken out of a drop value: the handle place and
/// field index it came from, and the local holding it until it is given back.
struct TakenField {
    key: (String, u32),
    local: String,
    ty: Ty,
}

/// A spelling of `place` that two evaluations share when they read the same
/// value: a binding and the fields below it. `None` for any place that
/// evaluates something on the way (an index, a call).
fn place_key(place: &HirExpr) -> Option<String> {
    match &place.kind {
        HirExprKind::Path { segments, .. } => Some(
            segments
                .iter()
                .map(|segment| segment.name.as_str())
                .collect::<Vec<_>>()
                .join("::"),
        ),
        HirExprKind::Field { receiver, name } => {
            Some(format!("{}.{}", place_key(receiver)?, name.name))
        }
        HirExprKind::TupleIndex { receiver, index } => {
            Some(format!("{}.{index}", place_key(receiver)?))
        }
        _ => None,
    }
}

fn is_struct_literal(callee: &HirExpr) -> bool {
    matches!(&callee.kind, HirExprKind::Path { segments, .. }
        if matches!(segments.as_slice(), [only] if only.name == "__struct"))
}

/// The field node, inside `place`, that [`DropPass::written_field`] names.
fn written_field_slot<'p>(
    place: &'p mut HirExpr,
    types: &HashMap<Ty, DropType>,
    tcx: &TyCtxt,
) -> Option<&'p mut HirExpr> {
    let is_drop_field = |expr: &HirExpr| match &expr.kind {
        HirExprKind::Field { receiver, name } => {
            let mut ty = receiver.ty;
            while let Some(TyKind::Ref { inner, .. }) = tcx.kind(ty) {
                ty = *inner;
            }
            types
                .get(&ty)
                .is_some_and(|drop_type| drop_type.fields.contains(&name.name))
        }
        _ => false,
    };
    if is_drop_field(place) {
        return Some(place);
    }
    match &mut place.kind {
        HirExprKind::Field { receiver, .. }
        | HirExprKind::TupleIndex { receiver, .. }
        | HirExprKind::Index { base: receiver, .. }
        | HirExprKind::Unary {
            op: HirUnaryOp::Deref,
            operand: receiver,
        } => written_field_slot(receiver, types, tcx),
        _ => None,
    }
}

/// `(type, method)` for each method of the program declared `&mut self`.
fn receiver_writing_methods(
    program: &HirProgram,
    tcx: &TyCtxt,
) -> std::collections::HashSet<(Ty, String)> {
    methods_with_receiver(program, tcx, gossamer_types::Mutbl::Mut)
}

/// `(type, method)` for each program method whose receiver is a reference of
/// `mutability`: `&mut self` for `Mut`, `&self` for `Not`.
fn methods_with_receiver(
    program: &HirProgram,
    tcx: &TyCtxt,
    mutability: gossamer_types::Mutbl,
) -> std::collections::HashSet<(Ty, String)> {
    let mut out = std::collections::HashSet::new();
    for item in &program.items {
        let HirItemKind::Impl(imp) = &item.kind else {
            continue;
        };
        for method in &imp.methods {
            let matches = method.has_self
                && method.params.first().is_some_and(|param| {
                    matches!(
                        tcx.kind(param.ty),
                        Some(TyKind::Ref { mutability: m, .. }) if *m == mutability
                    )
                });
            if matches {
                out.insert((imp.self_ty, method.name.name.clone()));
            }
        }
    }
    out
}
