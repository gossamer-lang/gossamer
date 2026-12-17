//! A `sync::RwLock<T>` whose value is not an integer.
//!
//! The lock's slot is one word on every tier. An integer of at most 64 bits is
//! that word; any other value is boxed in a one-element `Vec<T>`, and the calls
//! on such a lock become the `__gos_rwlock_box_*` leaves:
//!
//! - `RwLock::new(v)` is `__gos_rwlock_box_new(#[v])`;
//! - `l.read()` is `__gos_rwlock_box_get(l)[0]`, and `l.write(v)` is
//!   `__gos_rwlock_box_set(l, #[v])`;
//! - `l.with_read(f)` takes the shared lock, runs `f` on the value, and
//!   releases the lock; `l.with_write(f)` takes the exclusive lock, runs `f`,
//!   stores what `f` returns, and releases the lock. A `defer` releases the
//!   lock when `f` panics, storing nothing.
//!
//! The qualified forms `RwLock::with_read(l, f)` and the rest are the same
//! calls with the lock written first.

use gossamer_ast::{Expr as AstExpr, ExprKind as AstExprKind, Mutability, PatternKind};
use gossamer_types::{IntTy, Ty, TyKind};

use super::Lowerer;
use super::mutex_cell::{CellLeaves, LockedCall};
use crate::tree::HirExpr;

const RWLOCK_READ: CellLeaves = CellLeaves {
    lock: "__gos_rwlock_box_read_lock",
    unlock: "__gos_rwlock_box_read_unlock",
    store_unlock: "__gos_rwlock_box_read_unlock",
    commit_unlock: "__gos_rwlock_box_read_unlock",
    write_last_lock: None,
};

const RWLOCK_WRITE: CellLeaves = CellLeaves {
    lock: "__gos_rwlock_box_write_lock",
    unlock: "__gos_rwlock_box_write_unlock",
    store_unlock: "__gos_rwlock_box_store_unlock",
    commit_unlock: "__gos_rwlock_box_commit_unlock",
    write_last_lock: Some("__gos_rwlock_box_write_lock_write_last"),
};

impl Lowerer<'_> {
    /// The lowered call on an `RwLock` of a non-integer value, or `None` for
    /// any other expression.
    pub(super) fn lower_rwlock_payload(&mut self, expr: &AstExpr) -> Option<HirExpr> {
        let span = expr.span;
        match &expr.kind {
            AstExprKind::Call { callee, args } => {
                let AstExprKind::Path(path) = &callee.kind else {
                    return None;
                };
                let names: Vec<&str> = path
                    .segments
                    .iter()
                    .map(|segment| segment.name.name.as_str())
                    .collect();
                let [.., "RwLock", method] = names.as_slice() else {
                    return None;
                };
                if *method == "new" {
                    let [value] = args.as_slice() else {
                        return None;
                    };
                    let ty = self.ty_of(expr.id);
                    let guarded = self.boxed_rwlock_payload(ty)?;
                    let value = self.lower_expr(value);
                    let boxed = self.cell_boxed(value, guarded, span);
                    return Some(self.cell_leaf("__gos_rwlock_box_new", vec![boxed], ty, span));
                }
                let (lock, rest) = args.split_first()?;
                self.lower_rwlock_method(expr, lock, method, rest)
            }
            AstExprKind::MethodCall {
                receiver,
                name,
                args,
                ..
            } => self.lower_rwlock_method(expr, receiver, name.name.as_str(), args),
            _ => None,
        }
    }

    fn lower_rwlock_method(
        &mut self,
        expr: &AstExpr,
        lock: &AstExpr,
        method: &str,
        args: &[AstExpr],
    ) -> Option<HirExpr> {
        let span = expr.span;
        let lock_ty = self.ty_of(lock.id);
        let guarded = self.boxed_rwlock_payload(lock_ty)?;
        let ty = self.ty_of(expr.id);
        match (method, args) {
            ("read", []) => {
                let shared = self.lower_expr(lock);
                let vec_ty = self.tcx.intern(TyKind::Vec(guarded));
                let boxed = self.cell_leaf("__gos_rwlock_box_get", vec![shared], vec_ty, span);
                Some(self.cell_first(boxed, guarded, span))
            }
            ("write", [value]) => {
                let shared = self.lower_expr(lock);
                let value = self.lower_expr(value);
                let boxed = self.cell_boxed(value, guarded, span);
                let unit = self.tcx.unit();
                Some(self.cell_leaf("__gos_rwlock_box_set", vec![shared, boxed], unit, span))
            }
            ("with_read", [f]) => {
                // Readers run at the same time, so a reader gets the value
                // itself only when its closure cannot write it.
                let call = LockedCall {
                    leaves: &RWLOCK_READ,
                    store: false,
                    discarded: false,
                    lend: closure_reads_only(f),
                };
                Some(self.cell_locked_call(lock, f, guarded, ty, &call))
            }
            ("with_write", [f]) => {
                let call = LockedCall {
                    leaves: &RWLOCK_WRITE,
                    store: true,
                    discarded: self.discarded_value == Some(expr.id),
                    lend: Self::journaled(self.tcx, guarded),
                };
                Some(self.cell_locked_call(lock, f, guarded, ty, &call))
            }
            _ => None,
        }
    }

    /// Whether `expr` is `l.with_write(f)`, or `RwLock::with_write(l, f)`, on
    /// an `RwLock` of a non-integer value.
    pub(super) fn is_rwlock_with_write(&mut self, expr: &AstExpr) -> bool {
        let lock = match &expr.kind {
            AstExprKind::MethodCall {
                receiver,
                name,
                args,
                ..
            } if name.name == "with_write" && args.len() == 1 => receiver.as_ref(),
            AstExprKind::Call { callee, args } => {
                let AstExprKind::Path(path) = &callee.kind else {
                    return false;
                };
                let qualified = matches!(
                    path.segments.as_slice(),
                    [.., owner, method]
                        if owner.name.name == "RwLock" && method.name.name == "with_write"
                );
                match args.as_slice() {
                    [lock, _] if qualified => lock,
                    _ => return false,
                }
            }
            _ => return false,
        };
        let lock_ty = self.ty_of(lock.id);
        self.boxed_rwlock_payload(lock_ty).is_some()
    }

    /// The value type of an `RwLock` the boxed leaves carry: any type but an
    /// integer of at most 64 bits, which the lock's word holds directly.
    fn boxed_rwlock_payload(&mut self, ty: Ty) -> Option<Ty> {
        let mut ty = ty;
        while let Some(TyKind::Ref { inner, .. }) = self.tcx.kind(ty) {
            ty = *inner;
        }
        let Some(TyKind::Adt { def, substs }) = self.tcx.kind(ty) else {
            return None;
        };
        if self.tcx.def_name(*def) != Some("sync::RwLock") {
            return None;
        }
        let guarded = *substs.types().first()?;
        match self.tcx.kind(guarded)? {
            TyKind::Int(width) if !matches!(width, IntTy::I128 | IntTy::U128) => None,
            TyKind::Var(_) | TyKind::Error => None,
            _ => Some(guarded),
        }
    }
}

/// Whether `f` is a closure whose one parameter is not `mut`, so it cannot
/// write the value it is given.
fn closure_reads_only(f: &AstExpr) -> bool {
    let AstExprKind::Closure { params, .. } = &f.kind else {
        return false;
    };
    matches!(
        params.as_slice(),
        [param] if matches!(
            &param.pattern.kind,
            PatternKind::Ident { mutability: Mutability::Immutable, subpattern: None, .. }
                | PatternKind::Wildcard
        )
    )
}
