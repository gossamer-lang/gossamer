//! `Frozen<T>`: a counted, read-only share of a value.
//!
//! A `Frozen` value is the box a drop type shares its record through, holding
//! a `T` instead (see `drop_types`), so a copy of one takes one share of the
//! box. The checker refuses every write through one, so this pass only lowers
//! reads onto the box intrinsics:
//!
//! - `Frozen::new(v)` boxes `v` (`__gos_drop_box_new`);
//! - a path of fields below one (`f.a.b`) reads that field where it lies, a
//!   copy of its own (`__gos_drop_get(f, a, b)`), without copying `a` first;
//! - `f.get()` copies the whole value out;
//! - a method called on one or on a field below one, the base of an index
//!   (`f[i]`, `f.items[k]`), an operand of a comparison, a value a print
//!   renders, and the sequence or map a `for` loop walks (`for x in f`,
//!   `for x in f.items`) read in place, with no copy (`__gos_drop_peek`), as a
//!   `&self` method reads a struct.
//!
//! Each step of a path is two literals: the field's position, which the
//! compiled tiers address the record by, and its name, which the bytecode VM
//! reads a struct by (empty for a tuple position).

use std::collections::HashMap;

use gossamer_ast::Ident;
use gossamer_lex::Span;
use gossamer_resolve::DefId;
use gossamer_types::{Ty, TyCtxt, TyKind};

use crate::ids::HirIdGenerator;
use crate::tree::{
    HirAdtKind, HirBinaryOp, HirBlock, HirExpr, HirExprKind, HirFn, HirItemKind, HirLiteral,
    HirProgram, HirStmtKind, for_each_child_expr_mut,
};

const DROP_BOX_NEW: &str = "__gos_drop_box_new";
const DROP_GET: &str = "__gos_drop_get";
const DROP_PEEK: &str = "__gos_drop_peek";

/// Lowers every `Frozen` value of `program` onto the box intrinsics.
pub(crate) fn desugar_frozen(program: &mut HirProgram, tcx: &mut TyCtxt, ids: &mut HirIdGenerator) {
    let mut field_names: HashMap<DefId, Vec<String>> = HashMap::new();
    for item in &program.items {
        if let (HirItemKind::Adt(adt), Some(def)) = (&item.kind, item.def)
            && let HirAdtKind::Struct(names) = &adt.kind
        {
            field_names.insert(def, names.iter().map(|n| n.name.clone()).collect());
        }
    }
    let mut pass = FrozenPass {
        tcx,
        ids,
        field_names,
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
}

struct FrozenPass<'a> {
    tcx: &'a mut TyCtxt,
    ids: &'a mut HirIdGenerator,
    /// The declared field names of each struct, in order.
    field_names: HashMap<DefId, Vec<String>>,
}

/// One step of a path of fields: its position and, for a struct, its name.
type Step = (u32, String);

impl FrozenPass<'_> {
    fn visit_fn(&mut self, decl: &mut HirFn) {
        if let Some(body) = decl.body.as_mut() {
            self.visit_block(&mut body.block);
        }
    }

    fn visit_block(&mut self, block: &mut HirBlock) {
        for stmt in &mut block.stmts {
            match &mut stmt.kind {
                HirStmtKind::Let { init, .. } => {
                    if let Some(init) = init.as_mut() {
                        self.visit_expr(init);
                    }
                }
                HirStmtKind::Expr { expr, .. } | HirStmtKind::Defer(expr) => self.visit_expr(expr),
                HirStmtKind::Item(item) => match &mut item.kind {
                    HirItemKind::Fn(decl) => self.visit_fn(decl),
                    HirItemKind::Impl(imp) => imp.methods.iter_mut().for_each(|m| self.visit_fn(m)),
                    _ => {}
                },
            }
        }
        if let Some(tail) = block.tail.as_mut() {
            self.visit_expr(tail);
        }
    }

    fn visit_expr(&mut self, expr: &mut HirExpr) {
        if matches!(
            expr.kind,
            HirExprKind::Field { .. } | HirExprKind::TupleIndex { .. }
        ) && self.read_path(expr, DROP_GET)
        {
            return;
        }
        match &mut expr.kind {
            HirExprKind::Block(block) => {
                self.visit_block(block);
                return;
            }
            HirExprKind::MethodCall {
                receiver,
                name,
                args,
                ..
            } => {
                if name.name == "get"
                    && args.is_empty()
                    && self.tcx.frozen_payload(receiver.ty).is_some()
                {
                    let span = expr.span;
                    let ty = expr.ty;
                    let mut boxed = std::mem::replace(receiver.as_mut(), placeholder(span, ty));
                    self.visit_expr(&mut boxed);
                    *expr = self.box_call(DROP_GET, vec![boxed], ty, span);
                    return;
                }
                for arg in args.iter_mut() {
                    self.visit_expr(arg);
                }
                self.peek(receiver);
                return;
            }
            // `f[i]` reads one element of the value in place.
            HirExprKind::Index { base, index } => {
                self.peek(base);
                self.visit_expr(index);
                return;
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
                self.peek(lhs);
                self.peek(rhs);
                return;
            }
            HirExprKind::Call { callee, args } => {
                // A loop over a path of fields below a `Frozen` value walks
                // the field where it lies (see `lower_for`).
                if is_path(callee, &[DROP_PEEK])
                    && let [field] = args.as_mut_slice()
                    && self.frozen_path_depth(field).is_some()
                {
                    let mut read = field.clone();
                    if self.read_path(&mut read, DROP_PEEK) {
                        *expr = read;
                        return;
                    }
                }
                if is_path(callee, &["Frozen", "new"]) {
                    for arg in args.iter_mut() {
                        self.visit_expr(arg);
                    }
                    let args = std::mem::take(args);
                    let span = expr.span;
                    let ty = expr.ty;
                    *expr = self.box_call(DROP_BOX_NEW, args, ty, span);
                    return;
                }
                if renders_its_arguments(callee) {
                    for arg in args.iter_mut() {
                        self.peek(arg);
                    }
                    return;
                }
            }
            _ => {}
        }
        for_each_child_expr_mut(expr, &mut |child| self.visit_expr(child));
    }

    /// Lowers `operand`, reading it in place when it is a `Frozen` value or a
    /// path of fields below one.
    fn peek(&mut self, operand: &mut HirExpr) {
        if self.read_path(operand, DROP_PEEK) {
            return;
        }
        if let Some(payload) = self.tcx.frozen_payload(operand.ty) {
            let span = operand.span;
            let mut boxed = std::mem::replace(operand, placeholder(span, payload));
            self.visit_expr(&mut boxed);
            *operand = self.box_call(DROP_PEEK, vec![boxed], payload, span);
            return;
        }
        self.visit_expr(operand);
    }

    /// Rewrites `expr`, a path of fields below a `Frozen` value, into one
    /// `intrinsic` read of that path. Answers whether it did.
    fn read_path(&mut self, expr: &mut HirExpr, intrinsic: &str) -> bool {
        let Some(depth) = self.frozen_path_depth(expr) else {
            return false;
        };
        let span = expr.span;
        let ty = expr.ty;
        let mut steps: Vec<Step> = Vec::with_capacity(depth);
        let mut current = &mut *expr;
        for _ in 0..depth {
            let receiver_ty = match &current.kind {
                HirExprKind::Field { receiver, .. } | HirExprKind::TupleIndex { receiver, .. } => {
                    receiver.ty
                }
                _ => return false,
            };
            let step = match &current.kind {
                HirExprKind::Field { name, .. } => {
                    let Some(position) = self.field_position(receiver_ty, &name.name) else {
                        return false;
                    };
                    (position, name.name.clone())
                }
                HirExprKind::TupleIndex { index, .. } => (*index, String::new()),
                _ => return false,
            };
            steps.push(step);
            current = match &mut current.kind {
                HirExprKind::Field { receiver, .. } | HirExprKind::TupleIndex { receiver, .. } => {
                    receiver.as_mut()
                }
                _ => return false,
            };
        }
        steps.reverse();
        let base_ty = current.ty;
        let mut boxed = std::mem::replace(current, placeholder(span, base_ty));
        self.visit_expr(&mut boxed);
        let mut args = vec![boxed];
        for (position, name) in steps {
            args.push(self.int_literal(position, span));
            args.push(self.string_literal(&name, span));
        }
        *expr = self.box_call(intrinsic, args, ty, span);
        true
    }

    /// How many fields `expr` reads below a `Frozen` value, through structs
    /// and tuples held by value, or `None` when it reads none.
    fn frozen_path_depth(&self, expr: &HirExpr) -> Option<usize> {
        let mut depth = 0;
        let mut current = expr;
        loop {
            match &current.kind {
                HirExprKind::Field { receiver, .. } | HirExprKind::TupleIndex { receiver, .. } => {
                    depth += 1;
                    if self.tcx.frozen_payload(receiver.ty).is_some() {
                        return Some(depth);
                    }
                    if !self.holds_fields_inline(receiver.ty) {
                        return None;
                    }
                    current = receiver;
                }
                _ => return None,
            }
        }
    }

    /// Whether a value of `ty` holds its fields inline: a struct without
    /// `impl Drop`, or a tuple.
    fn holds_fields_inline(&self, ty: Ty) -> bool {
        match self.tcx.kind(ty) {
            Some(TyKind::Tuple(_)) => true,
            Some(TyKind::Adt { def, .. }) => {
                !self.tcx.is_drop_type(*def) && self.field_names.contains_key(def)
            }
            _ => false,
        }
    }

    /// The position of field `name` of the value `ty`, through `Frozen`.
    fn field_position(&self, ty: Ty, name: &str) -> Option<u32> {
        let ty = self.tcx.frozen_payload(ty).unwrap_or(ty);
        let Some(TyKind::Adt { def, .. }) = self.tcx.kind(ty) else {
            return None;
        };
        if self.tcx.is_drop_type(*def) {
            return None;
        }
        let names = self.field_names.get(def)?;
        names
            .iter()
            .position(|n| n == name)
            .and_then(|p| u32::try_from(p).ok())
    }

    fn box_call(&mut self, name: &str, args: Vec<HirExpr>, ty: Ty, span: Span) -> HirExpr {
        let error = self.tcx.error_ty();
        HirExpr {
            id: self.ids.next(),
            span,
            ty,
            kind: HirExprKind::Call {
                callee: Box::new(HirExpr {
                    id: self.ids.next(),
                    span,
                    ty: error,
                    kind: HirExprKind::Path {
                        segments: vec![Ident::new(name)],
                        def: None,
                    },
                }),
                args,
            },
        }
    }

    fn int_literal(&mut self, value: u32, span: Span) -> HirExpr {
        let ty = self.tcx.int_ty(gossamer_types::IntTy::I64);
        HirExpr {
            id: self.ids.next(),
            span,
            ty,
            kind: HirExprKind::Literal(HirLiteral::Int(value.to_string())),
        }
    }

    fn string_literal(&mut self, text: &str, span: Span) -> HirExpr {
        let ty = self.tcx.string_ty();
        HirExpr {
            id: self.ids.next(),
            span,
            ty,
            kind: HirExprKind::Literal(HirLiteral::String(text.to_string())),
        }
    }
}

/// Whether `callee` is the path `segments`.
fn is_path(callee: &HirExpr, segments: &[&str]) -> bool {
    matches!(&callee.kind, HirExprKind::Path { segments: written, .. }
        if written.len() == segments.len()
            && written.iter().zip(segments).all(|(w, s)| w.name == *s))
}

/// Whether `callee` renders each argument as text: a print or a format.
fn renders_its_arguments(callee: &HirExpr) -> bool {
    matches!(&callee.kind, HirExprKind::Path { segments, def: None }
        if matches!(segments.as_slice(), [only]
            if matches!(only.name.as_str(),
                "__concat" | "__debug" | "println" | "print" | "eprintln" | "eprint"
                    | "format" | "panic")))
}

fn placeholder(span: Span, ty: Ty) -> HirExpr {
    HirExpr {
        id: crate::ids::HirId(u32::MAX),
        span,
        ty,
        kind: HirExprKind::Placeholder,
    }
}
