//! A `sync::MutexCell<T>` whose value is wider than a word.
//!
//! The slot a `MutexCell` guards is one word on every tier. An integer of at
//! most 64 bits is that word; any other value is boxed in a one-element
//! `Vec<T>`, whose handle is one word, and the calls on such a `MutexCell`
//! become the `__gos_mutex_cell_box_*` leaves here, where the guarded type is
//! known:
//!
//! - `MutexCell::new(v)` is `__gos_mutex_cell_box_new(#[v])`;
//! - `s.get()` is `__gos_mutex_cell_box_get(s)[0]`, and `s.set(v)` is `__gos_mutex_cell_box_set(s, #[v])`;
//! - `s.update(f)` takes the lock, runs `f` on the value, stores what `f`
//!   answers, and gives the lock back; `s.with(f)` does the same without
//!   the store. A `defer` gives the lock back when `f` panics, storing
//!   nothing, so the value stays as it was before the update began.

use gossamer_ast::{Expr as AstExpr, ExprKind as AstExprKind, Ident};
use gossamer_lex::Span;
use gossamer_types::{IntTy, Ty, TyKind};

use crate::tree::{
    HirArrayExpr, HirBlock, HirExpr, HirExprKind, HirLiteral, HirPat, HirPatKind, HirStmt,
    HirStmtKind,
};

use super::Lowerer;

/// The runtime leaves a locked call takes the lock and releases it through.
pub(super) struct CellLeaves {
    pub(super) lock: &'static str,
    pub(super) unlock: &'static str,
    pub(super) store_unlock: &'static str,
    /// Keeps what a call wrote into the lock's own map in place and releases
    /// the lock, storing nothing.
    pub(super) commit_unlock: &'static str,
    /// Takes the lock for an update that keeps no journal ([`writes_last`]),
    /// when the call has such a form.
    pub(super) write_last_lock: Option<&'static str>,
}

/// How a locked call runs: which leaves, whether it stores what the closure
/// returns, whether that result is unused, and whether the closure gets the
/// value itself rather than a copy.
#[derive(Clone, Copy)]
pub(super) struct LockedCall<'a> {
    pub(super) leaves: &'a CellLeaves,
    pub(super) store: bool,
    pub(super) discarded: bool,
    pub(super) lend: bool,
}

const MUTEX_CELL_WRITE: CellLeaves = CellLeaves {
    lock: "__gos_mutex_cell_box_lock",
    unlock: "__gos_mutex_cell_box_unlock",
    store_unlock: "__gos_mutex_cell_box_store_unlock",
    commit_unlock: "__gos_mutex_cell_box_commit_unlock",
    write_last_lock: Some("__gos_mutex_cell_box_lock_write_last"),
};

/// `with` takes the lock without a journal: its closure cannot write.
const MUTEX_CELL_READ: CellLeaves = CellLeaves {
    lock: "__gos_mutex_cell_box_lock_read",
    write_last_lock: None,
    ..MUTEX_CELL_WRITE
};

/// A closure literal a locked call runs in place, as a block: its one
/// parameter, bound by name, and its body.
struct InlineClosure<'a> {
    name: &'a str,
    body: &'a AstExpr,
    /// Whether the body ends with the parameter itself, which an update of a
    /// lent map then stores by leaving the map where it is.
    answers_parameter: bool,
}

/// `f` as an [`InlineClosure`], when it is a closure literal of one parameter
/// bound by a plain name whose body neither leaves early nor rebinds, takes a
/// reference to, or lets a nested closure capture that name.
fn inline_closure(f: &AstExpr) -> Option<InlineClosure<'_>> {
    let AstExprKind::Closure { params, body, .. } = &f.kind else {
        return None;
    };
    let [param] = params.as_slice() else {
        return None;
    };
    let gossamer_ast::PatternKind::Ident {
        name,
        subpattern: None,
        ..
    } = &param.pattern.kind
    else {
        return None;
    };
    let mut check = InlineCheck {
        name: &name.name,
        loops: 0,
        closures: 0,
        ok: true,
    };
    gossamer_ast::Visitor::visit_expr(&mut check, body);
    if !check.ok {
        return None;
    }
    let answers_parameter = match &body.kind {
        AstExprKind::Block(block) => block
            .tail
            .as_deref()
            .is_some_and(|tail| is_name(tail, &name.name)),
        _ => is_name(body, &name.name),
    };
    Some(InlineClosure {
        name: &name.name,
        body,
        answers_parameter,
    })
}

/// Whether `inline`'s only write to its parameter is the last statement of its
/// body and nothing after that write can panic, so an update that panics has
/// written nothing: the body is a block whose earlier statements never name
/// the parameter, whose last statement is one `inc`, `insert`, or `remove`
/// on it or one assignment to an element of it, with arguments that do not
/// name it, and whose tail is the parameter itself.
fn writes_last(inline: &InlineClosure<'_>) -> bool {
    let AstExprKind::Block(block) = &inline.body.kind else {
        return false;
    };
    let Some((last, before)) = block.stmts.split_last() else {
        return false;
    };
    let name = inline.name;
    if !inline.answers_parameter || before.iter().any(|stmt| stmt_names(stmt, name)) {
        return false;
    }
    let gossamer_ast::StmtKind::Expr { expr, .. } = &last.kind else {
        return false;
    };
    match &expr.kind {
        AstExprKind::MethodCall {
            receiver,
            name: method,
            generics,
            args,
            ..
        } => {
            is_name(receiver, name)
                && generics.is_empty()
                && matches!(method.name.as_str(), "inc" | "insert" | "remove")
                && !args.iter().any(|arg| names(arg, name))
        }
        AstExprKind::Assign { place, value, .. } => {
            matches!(&place.kind, AstExprKind::Index { base, index }
                if is_name(base, name) && !names(index, name))
                && !names(value, name)
        }
        _ => false,
    }
}

/// Whether `expr` names the binding `name` anywhere.
fn names(expr: &AstExpr, name: &str) -> bool {
    let mut find = NameFind { name, found: false };
    gossamer_ast::Visitor::visit_expr(&mut find, expr);
    find.found
}

/// Whether `stmt` names the binding `name` anywhere.
fn stmt_names(stmt: &gossamer_ast::Stmt, name: &str) -> bool {
    let mut find = NameFind { name, found: false };
    gossamer_ast::Visitor::visit_stmt(&mut find, stmt);
    find.found
}

struct NameFind<'a> {
    name: &'a str,
    found: bool,
}

impl gossamer_ast::Visitor for NameFind<'_> {
    fn visit_expr(&mut self, expr: &AstExpr) {
        if is_name(expr, self.name) {
            self.found = true;
            return;
        }
        gossamer_ast::visitor::walk_expr(self, expr);
    }
}

/// Whether `expr` is the path `name`.
fn is_name(expr: &AstExpr, name: &str) -> bool {
    matches!(&expr.kind, AstExprKind::Path(path)
        if matches!(path.segments.as_slice(), [segment] if segment.name.name == name && segment.generics.is_empty()))
}

/// Walks a closure body for what running it in place would change.
struct InlineCheck<'a> {
    name: &'a str,
    loops: usize,
    closures: usize,
    ok: bool,
}

impl gossamer_ast::Visitor for InlineCheck<'_> {
    fn visit_expr(&mut self, expr: &AstExpr) {
        match &expr.kind {
            // Leaving the closure would leave the enclosing function instead.
            AstExprKind::Return(_) | AstExprKind::Try(_) if self.closures == 0 => {
                self.ok = false;
            }
            AstExprKind::Break { .. } | AstExprKind::Continue { .. }
                if self.closures == 0 && self.loops == 0 =>
            {
                self.ok = false;
            }
            // The parameter stands for the cell's value, which is read in
            // place and never rebound.
            AstExprKind::Assign { place, .. } if is_name(place, self.name) => self.ok = false,
            AstExprKind::Unary {
                op: gossamer_ast::UnaryOp::RefShared | gossamer_ast::UnaryOp::RefMut,
                operand,
            } if is_name(operand, self.name) => self.ok = false,
            _ if self.closures > 0 && is_name(expr, self.name) => self.ok = false,
            _ => {}
        }
        let (loops, closures) = match &expr.kind {
            AstExprKind::Loop { .. } | AstExprKind::While { .. } | AstExprKind::For { .. } => {
                (1, 0)
            }
            AstExprKind::Closure { .. } => (0, 1),
            _ => (0, 0),
        };
        self.loops += loops;
        self.closures += closures;
        gossamer_ast::visitor::walk_expr(self, expr);
        self.loops -= loops;
        self.closures -= closures;
    }

    fn visit_pattern(&mut self, pattern: &gossamer_ast::Pattern) {
        if let gossamer_ast::PatternKind::Ident { name, .. } = &pattern.kind
            && name.name == self.name
        {
            self.ok = false;
        }
        gossamer_ast::visitor::walk_pattern(self, pattern);
    }
}

/// Replaces each path naming `name` in `expr` with a copy of `value` whose
/// nodes take ids from `fresh`.
fn substitute(
    expr: &mut HirExpr,
    name: &str,
    value: &HirExpr,
    fresh: &mut impl FnMut() -> crate::ids::HirId,
) {
    if matches!(&expr.kind, HirExprKind::Path { segments, def: None }
        if matches!(segments.as_slice(), [segment] if segment.name == name))
    {
        *expr = value.clone();
        renumber(expr, fresh);
        return;
    }
    crate::tree::for_each_child_expr_mut(expr, &mut |child| substitute(child, name, value, fresh));
}

/// Gives every node of `expr` an id from `fresh`.
fn renumber(expr: &mut HirExpr, fresh: &mut impl FnMut() -> crate::ids::HirId) {
    expr.id = fresh();
    crate::tree::for_each_child_expr_mut(expr, &mut |child| renumber(child, fresh));
}

impl Lowerer<'_> {
    /// The lowered call on a `MutexCell` of a value wider than a word, or `None`
    /// for any other expression.
    pub(super) fn lower_mutex_cell_payload(&mut self, expr: &AstExpr) -> Option<HirExpr> {
        let span = expr.span;
        match &expr.kind {
            AstExprKind::Call { callee, args } if args.len() == 1 => {
                let AstExprKind::Path(path) = &callee.kind else {
                    return None;
                };
                let names: Vec<&str> = path
                    .segments
                    .iter()
                    .map(|segment| segment.name.name.as_str())
                    .collect();
                if !matches!(names.as_slice(), [.., "MutexCell", "new"]) {
                    return None;
                }
                let ty = self.ty_of(expr.id);
                let guarded = self.boxed_mutex_cell_payload(ty)?;
                let value = self.lower_expr(&args[0]);
                let boxed = self.cell_boxed(value, guarded, span);
                Some(self.cell_leaf("__gos_mutex_cell_box_new", vec![boxed], ty, span))
            }
            AstExprKind::MethodCall {
                receiver,
                name,
                args,
                ..
            } => {
                let receiver_ty = self.ty_of(receiver.id);
                let guarded = self.boxed_mutex_cell_payload(receiver_ty)?;
                let ty = self.ty_of(expr.id);
                match (name.name.as_str(), args.as_slice()) {
                    ("get", []) => {
                        let shared = self.lower_expr(receiver);
                        let vec_ty = self.tcx.intern(TyKind::Vec(guarded));
                        let boxed =
                            self.cell_leaf("__gos_mutex_cell_box_get", vec![shared], vec_ty, span);
                        Some(self.cell_first(boxed, guarded, span))
                    }
                    ("set", [value]) => {
                        let shared = self.lower_expr(receiver);
                        let value = self.lower_expr(value);
                        let boxed = self.cell_boxed(value, guarded, span);
                        let unit = self.tcx.unit();
                        Some(self.cell_leaf(
                            "__gos_mutex_cell_box_set",
                            vec![shared, boxed],
                            unit,
                            span,
                        ))
                    }
                    ("update", [f]) => {
                        // An unused result goes to the cell whole, without a
                        // copy kept for the caller.
                        let discarded = self.discarded_value == Some(expr.id);
                        let lend = Self::journaled(self.tcx, guarded);
                        let call = LockedCall {
                            leaves: &MUTEX_CELL_WRITE,
                            store: true,
                            discarded,
                            lend,
                        };
                        Some(self.cell_locked_call(receiver, f, guarded, ty, &call))
                    }
                    ("with", [f]) => {
                        let lend = Self::journaled(self.tcx, guarded);
                        let call = LockedCall {
                            leaves: &MUTEX_CELL_READ,
                            store: false,
                            discarded: false,
                            lend,
                        };
                        Some(self.cell_locked_call(receiver, f, guarded, ty, &call))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// The guarded type of a `MutexCell` the boxed leaves carry: any type but an
    /// integer of at most 64 bits, which is the slot's own word.
    fn boxed_mutex_cell_payload(&mut self, ty: Ty) -> Option<Ty> {
        let mut ty = ty;
        while let Some(TyKind::Ref { inner, .. }) = self.tcx.kind(ty) {
            ty = *inner;
        }
        let Some(TyKind::Adt { def, substs }) = self.tcx.kind(ty) else {
            return None;
        };
        if self.tcx.def_name(*def) != Some("sync::MutexCell") {
            return None;
        }
        let guarded = *substs.types().first()?;
        match self.tcx.kind(guarded)? {
            TyKind::Int(width) if !matches!(width, IntTy::I128 | IntTy::U128) => None,
            TyKind::Var(_) | TyKind::Error => None,
            _ => Some(guarded),
        }
    }

    /// Whether the runtime records writes to a value of type `guarded` and
    /// undoes them on a panic: a map.
    pub(super) fn journaled(tcx: &gossamer_types::TyCtxt, guarded: Ty) -> bool {
        matches!(tcx.kind(guarded), Some(TyKind::HashMap { .. }))
    }

    /// Whether `guarded` is a map whose keys and values hold nothing a
    /// goroutine must be told it shares: integer or string keys, and values
    /// of a plain scalar type. Such a map is marked shared without a walk of
    /// its entries, so an update that keeps no journal stays constant-time.
    fn plain_map(tcx: &gossamer_types::TyCtxt, guarded: Ty) -> bool {
        let Some(TyKind::HashMap { key, value, .. }) = tcx.kind(guarded) else {
            return false;
        };
        matches!(tcx.kind(*key), Some(TyKind::Int(_) | TyKind::String))
            && matches!(
                tcx.kind(*value),
                Some(TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char)
            )
    }

    /// A locked call on a boxed value: the lock is taken, `f` runs on the
    /// value, and the lock is released, storing what `f` returned when
    /// `call.store` is set. A `defer` releases the lock, storing nothing,
    /// when `f` panics.
    pub(super) fn cell_locked_call(
        &mut self,
        receiver: &AstExpr,
        f: &AstExpr,
        guarded: Ty,
        ty: Ty,
        call: &LockedCall<'_>,
    ) -> HirExpr {
        let LockedCall {
            leaves,
            store,
            discarded,
            lend,
        } = *call;
        let span = receiver.span;
        let id = self.fresh().0;
        let handle = format!("__cell_handle_{id}");
        let callback = format!("__cell_callback_{id}");
        let held = format!("__cell_held_{id}");
        let current = format!("__cell_current_{id}");
        let answer = format!("__cell_answer_{id}");
        let unit = self.tcx.unit();
        let vec_ty = self.tcx.intern(TyKind::Vec(guarded));
        let receiver_ty = self.ty_of(receiver.id);
        let callback_ty = self.ty_of(f.id);

        let mut stmts = Vec::new();
        let shared = self.lower_expr(receiver);
        stmts.push(self.cell_let(&handle, false, shared, span));
        // A closure literal on a lent map runs in place, its parameter read
        // as the cell's map, so no closure is made; an update answering the
        // map it was given leaves the map where it is instead of storing it.
        let inline = if lend { inline_closure(f) } else { None };
        if inline.is_none() {
            let callback_value = self.lower_expr(f);
            stmts.push(self.cell_let(&callback, false, callback_value, span));
        }
        let still_held = self.cell_bool(true, span);
        stmts.push(self.cell_let(&held, true, still_held, span));

        stmts.push(self.cell_unlock_on_panic(&handle, &held, leaves.unlock, receiver_ty, span));

        let in_place = inline
            .as_ref()
            .is_some_and(|inline| store && discarded && inline.answers_parameter);
        let lock = self.update_lock(leaves, inline.as_ref().filter(|_| in_place), guarded);
        let locked = {
            let shared = self.conv_path(&handle, receiver_ty, span);
            self.cell_leaf(lock, vec![shared], vec_ty, span)
        };
        stmts.push(self.cell_let(&current, false, locked, span));
        let value = {
            let boxed = self.conv_path(&current, vec_ty, span);
            let held = self.cell_first(boxed, guarded, span);
            // A lent value is the cell's value itself, not a copy: either the
            // closure cannot write it, or the runtime records each write to
            // a map and undoes them if the closure panics. Any other value is
            // copied, so a panic cannot leave a half-made change in the cell.
            if lend {
                self.cell_leaf("__gos_mutex_cell_box_lent", vec![held], guarded, span)
            } else {
                held
            }
        };
        let called = match &inline {
            Some(inline) => {
                self.cell_inline_body(inline, &current, (vec_ty, guarded), in_place, span)
            }
            None => HirExpr {
                id: self.fresh(),
                span,
                ty,
                kind: HirExprKind::Call {
                    callee: Box::new(self.conv_path(&callback, callback_ty, span)),
                    args: vec![value],
                },
            },
        };
        if in_place {
            let names = [handle.as_str(), current.as_str(), held.as_str()];
            return self.cell_commit_in_place(
                stmts,
                called,
                names,
                (receiver_ty, vec_ty),
                leaves,
                span,
            );
        }
        // An unused result is boxed straight from the call, so no copy of it
        // is kept.
        let mut called = Some(called);
        if !discarded {
            if let Some(value) = called.take() {
                stmts.push(self.cell_let(&answer, false, value, span));
            }
        }

        let unlocking = {
            let shared = self.conv_path(&handle, receiver_ty, span);
            if store {
                let next = match called.take() {
                    Some(value) => value,
                    None => self.conv_path(&answer, ty, span),
                };
                let boxed = self.cell_boxed(next, guarded, span);
                self.cell_leaf(leaves.store_unlock, vec![shared, boxed], unit, span)
            } else {
                self.cell_leaf(leaves.unlock, vec![shared], unit, span)
            }
        };
        stmts.push(self.cell_expr_stmt(unlocking, span));
        let not_held = self.cell_not_held(&held, span);
        stmts.push(self.cell_expr_stmt(not_held, span));
        if discarded {
            return self.cell_block(stmts, None, unit, span);
        }
        let tail = self.conv_path(&answer, ty, span);
        self.cell_block(stmts, Some(tail), ty, span)
    }

    /// The leaf an update takes its lock through: one that keeps no journal
    /// when the update runs `inline` in place, writes only as its last step
    /// that can panic, and guards a map of plain values; the journaling one
    /// otherwise.
    fn update_lock(
        &self,
        leaves: &CellLeaves,
        inline: Option<&InlineClosure<'_>>,
        guarded: Ty,
    ) -> &'static str {
        match (inline, leaves.write_last_lock) {
            (Some(inline), Some(write_last))
                if writes_last(inline) && Self::plain_map(self.tcx, guarded) =>
            {
                write_last
            }
            _ => leaves.lock,
        }
    }

    /// Whether `expr` is a locked call that stores what its closure returns:
    /// `s.update(f)` on a `MutexCell` of a value wider than a word, or
    /// `l.with_write(f)` on an `RwLock` of a non-integer value.
    pub(super) fn is_locked_store_call(&mut self, expr: &AstExpr) -> bool {
        self.is_mutex_cell_update(expr) || self.is_rwlock_with_write(expr)
    }

    /// Whether `expr` is `s.update(f)` on a `MutexCell` of a value wider than
    /// a word.
    fn is_mutex_cell_update(&mut self, expr: &AstExpr) -> bool {
        let AstExprKind::MethodCall {
            receiver,
            name,
            args,
            ..
        } = &expr.kind
        else {
            return false;
        };
        name.name == "update" && args.len() == 1 && {
            let receiver_ty = self.ty_of(receiver.id);
            self.boxed_mutex_cell_payload(receiver_ty).is_some()
        }
    }

    /// The `defer` that gives the lock back, storing nothing, when the
    /// callback panics: it runs while `held` says the lock is still taken.
    fn cell_unlock_on_panic(
        &mut self,
        handle: &str,
        held: &str,
        unlock_leaf: &'static str,
        receiver_ty: Ty,
        span: Span,
    ) -> HirStmt {
        let unit = self.tcx.unit();
        let bool_ty = self.tcx.bool_ty();
        // Given back here, storing nothing, when `f` panics.
        let unlock = {
            let shared = self.conv_path(handle, receiver_ty, span);
            self.cell_leaf(unlock_leaf, vec![shared], unit, span)
        };
        let unlock_stmt = self.cell_expr_stmt(unlock, span);
        let unlock_block = self.cell_block(vec![unlock_stmt], None, unit, span);
        let condition = self.conv_path(held, bool_ty, span);
        let release = HirExpr {
            id: self.fresh(),
            span,
            ty: unit,
            kind: HirExprKind::If {
                condition: Box::new(condition),
                then_branch: Box::new(unlock_block),
                else_branch: None,
            },
        };
        HirStmt {
            id: self.fresh(),
            span,
            kind: HirStmtKind::Defer(release),
        }
    }

    /// The runtime leaf `leaf(args)`, answering `ty`.
    pub(super) fn cell_leaf(
        &mut self,
        leaf: &str,
        args: Vec<HirExpr>,
        ty: Ty,
        span: Span,
    ) -> HirExpr {
        HirExpr {
            id: self.fresh(),
            span,
            ty,
            kind: HirExprKind::Call {
                callee: Box::new(self.conv_path_of(&[leaf], span)),
                args,
            },
        }
    }

    /// `#[value]`, the one-element vector a value wider than a word is
    /// boxed in.
    pub(super) fn cell_boxed(&mut self, value: HirExpr, guarded: Ty, span: Span) -> HirExpr {
        HirExpr {
            id: self.fresh(),
            span,
            ty: self.tcx.intern(TyKind::Vec(guarded)),
            kind: HirExprKind::Array(HirArrayExpr::List(vec![value])),
        }
    }

    /// `boxed[0]`, the value a one-element vector holds.
    pub(super) fn cell_first(&mut self, boxed: HirExpr, guarded: Ty, span: Span) -> HirExpr {
        let index_ty = self.tcx.int_ty(IntTy::I64);
        let index = HirExpr {
            id: self.fresh(),
            span,
            ty: index_ty,
            kind: HirExprKind::Literal(HirLiteral::Int("0".to_string())),
        };
        HirExpr {
            id: self.fresh(),
            span,
            ty: guarded,
            kind: HirExprKind::Index {
                base: Box::new(boxed),
                index: Box::new(index),
            },
        }
    }

    /// The body of `inline` run in place, its parameter the value the box
    /// bound to `current` holds. The place is the box itself on every tier:
    /// the VM's box is a value of its own, and the native one is the cell's.
    /// An update `in_place` drops the body's tail, the parameter itself.
    fn cell_inline_body(
        &mut self,
        inline: &InlineClosure<'_>,
        current: &str,
        (vec_ty, guarded): (Ty, Ty),
        in_place: bool,
        span: Span,
    ) -> HirExpr {
        let place = {
            let boxed = self.conv_path(current, vec_ty, span);
            self.cell_first(boxed, guarded, span)
        };
        let mut body = self.lower_expr(inline.body);
        substitute(&mut body, inline.name, &place, &mut || self.fresh());
        if in_place && let HirExprKind::Block(block) = &mut body.kind {
            block.tail = None;
            body.ty = self.tcx.unit();
        }
        body
    }

    /// Ends an update that wrote the lock's own map in place: runs `body`,
    /// then keeps what it wrote and gives the lock back, storing nothing.
    /// `names` are the handle, current-box, and held-flag bindings.
    fn cell_commit_in_place(
        &mut self,
        mut stmts: Vec<HirStmt>,
        body: HirExpr,
        names: [&str; 3],
        (receiver_ty, vec_ty): (Ty, Ty),
        leaves: &CellLeaves,
        span: Span,
    ) -> HirExpr {
        let [handle, current, held] = names;
        let unit = self.tcx.unit();
        stmts.push(self.cell_expr_stmt(body, span));
        let shared = self.conv_path(handle, receiver_ty, span);
        let boxed = self.conv_path(current, vec_ty, span);
        let unlocking = self.cell_leaf(leaves.commit_unlock, vec![shared, boxed], unit, span);
        stmts.push(self.cell_expr_stmt(unlocking, span));
        let not_held = self.cell_not_held(held, span);
        stmts.push(self.cell_expr_stmt(not_held, span));
        self.cell_block(stmts, None, unit, span)
    }

    /// `held = false`, once the lock is given back.
    fn cell_not_held(&mut self, held: &str, span: Span) -> HirExpr {
        let bool_ty = self.tcx.bool_ty();
        let place = self.conv_path(held, bool_ty, span);
        let no = self.cell_bool(false, span);
        HirExpr {
            id: self.fresh(),
            span,
            ty: self.tcx.unit(),
            kind: HirExprKind::Assign {
                place: Box::new(place),
                value: Box::new(no),
            },
        }
    }

    fn cell_bool(&mut self, value: bool, span: Span) -> HirExpr {
        HirExpr {
            id: self.fresh(),
            span,
            ty: self.tcx.bool_ty(),
            kind: HirExprKind::Literal(HirLiteral::Bool(value)),
        }
    }

    fn cell_let(&mut self, name: &str, mutable: bool, value: HirExpr, span: Span) -> HirStmt {
        let ty = value.ty;
        HirStmt {
            id: self.fresh(),
            span,
            kind: HirStmtKind::Let {
                pattern: HirPat {
                    id: self.fresh(),
                    span,
                    ty,
                    kind: HirPatKind::Binding {
                        name: Ident::new(name),
                        mutable,
                    },
                },
                ty,
                init: Some(value),
            },
        }
    }

    fn cell_expr_stmt(&mut self, expr: HirExpr, span: Span) -> HirStmt {
        HirStmt {
            id: self.fresh(),
            span,
            kind: HirStmtKind::Expr {
                expr,
                has_semi: true,
            },
        }
    }

    fn cell_block(
        &mut self,
        stmts: Vec<HirStmt>,
        tail: Option<HirExpr>,
        ty: Ty,
        span: Span,
    ) -> HirExpr {
        HirExpr {
            id: self.fresh(),
            span,
            ty,
            kind: HirExprKind::Block(HirBlock {
                id: self.fresh(),
                span,
                stmts,
                tail: tail.map(Box::new),
                ty,
                is_comptime: false,
            }),
        }
    }
}
