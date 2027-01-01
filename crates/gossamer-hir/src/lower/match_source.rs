//! Matching on a place an arm writes while a binding of the pattern is in use.

use std::collections::HashSet;

use gossamer_ast::visitor::{Visitor, walk_expr, walk_pattern};
use gossamer_ast::{
    Expr as AstExpr, ExprKind as AstExprKind, FieldSelector, Ident, MatchArm as AstMatchArm,
    NodeId, Pattern as AstPat, UnaryOp,
};
use gossamer_resolve::{Resolution, Resolutions};
use gossamer_types::{TyCtxt, TyKind, TypeTable};

use crate::tree::{HirExpr, HirExprKind, HirMatchArm, HirPat, HirPatKind, HirStmt, HirStmtKind};

use super::Lowerer;
use super::for_loop::{ClosureUse, written_place};

/// The binding a `match` reads when an arm writes the matched place.
const MATCH_SOURCE: &str = "__match_source";

/// Methods that take a value out of their receiver.
const TAKES_OUT: [&str; 10] = [
    "pop",
    "pop_back",
    "pop_front",
    "pop_first",
    "pop_last",
    "remove",
    "swap_remove",
    "take",
    "recv",
    "try_recv",
];

/// One step from a local binding down to a place.
#[derive(PartialEq, Eq)]
enum Step<'a> {
    Field(&'a str),
    Position(u32),
    /// An element, whichever index it has.
    Element,
}

/// The binding `place` is rooted at and the steps down to it.
fn place_path<'a>(
    resolutions: &Resolutions,
    place: &'a AstExpr,
) -> Option<(NodeId, Vec<Step<'a>>)> {
    let (inner, step) = match &place.kind {
        AstExprKind::Path(_) => {
            return match resolutions.get(place.id) {
                Some(Resolution::Local(binding)) => Some((binding, Vec::new())),
                _ => None,
            };
        }
        AstExprKind::FieldAccess {
            receiver, field, ..
        } => {
            let step = match field {
                FieldSelector::Named(name) => Step::Field(&name.name),
                FieldSelector::Index(position) => Step::Position(*position),
            };
            (receiver, Some(step))
        }
        AstExprKind::Index { base, .. } => (base, Some(Step::Element)),
        AstExprKind::Unary {
            op: UnaryOp::Deref,
            operand,
        } => (operand, None),
        _ => return None,
    };
    let (root, mut steps) = place_path(resolutions, inner)?;
    steps.extend(step);
    Some((root, steps))
}

/// Collects the bindings a pattern introduces.
struct Bound(HashSet<NodeId>);

impl Visitor for Bound {
    fn visit_pattern(&mut self, pattern: &AstPat) {
        self.0.insert(pattern.id);
        walk_pattern(self, pattern);
    }
}

/// Finds an arm that writes the matched place while a binding of its pattern
/// still has a use to come.
struct WriteInUse<'a> {
    resolutions: &'a Resolutions,
    table: &'a TypeTable,
    root: NodeId,
    steps: &'a [Step<'a>],
    bound: HashSet<NodeId>,
    /// How many loops and closures enclose the expression being visited.
    repeats: usize,
    /// The end of the first assignment to the place, whose value is read before
    /// it writes.
    written_from: Option<u32>,
    /// A write that can run before any use: one in a loop, or by a call that
    /// was handed the place.
    anytime: bool,
    /// The start of the last use of a binding, or `u32::MAX` for one in a loop
    /// or a closure.
    last_use: Option<u32>,
}

impl WriteInUse<'_> {
    fn overlaps(&self, place: &AstExpr) -> bool {
        place_path(self.resolutions, place).is_some_and(|(root, steps)| {
            root == self.root && steps.iter().zip(self.steps).all(|(a, b)| a == b)
        })
    }

    fn found(&self) -> bool {
        self.last_use.is_some_and(|last| {
            self.anytime || self.written_from.is_some_and(|written| last >= written)
        })
    }
}

impl Visitor for WriteInUse<'_> {
    fn visit_expr(&mut self, expr: &AstExpr) {
        if written_place(self.table, expr).is_some_and(|place| self.overlaps(place)) {
            if self.repeats == 0 && matches!(expr.kind, AstExprKind::Assign { .. }) {
                let end = expr.span.end;
                self.written_from = Some(self.written_from.map_or(end, |at| at.min(end)));
            } else {
                self.anytime = true;
            }
        }
        if matches!(expr.kind, AstExprKind::Path(_))
            && let Some(Resolution::Local(binding)) = self.resolutions.get(expr.id)
            && self.bound.contains(&binding)
        {
            let at = if self.repeats > 0 {
                u32::MAX
            } else {
                expr.span.start
            };
            self.last_use = Some(self.last_use.map_or(at, |last| last.max(at)));
        }
        let repeats = matches!(
            expr.kind,
            AstExprKind::Loop { .. }
                | AstExprKind::While { .. }
                | AstExprKind::For { .. }
                | AstExprKind::Closure { .. }
        );
        self.repeats += usize::from(repeats);
        walk_expr(self, expr);
        self.repeats -= usize::from(repeats);
    }
}

/// Whether `pattern` binds a value with separate storage, or `None` when it
/// binds a `&mut` to a part of the matched place.
fn binds_storage(tcx: &TyCtxt, pattern: &HirPat) -> Option<bool> {
    let any = |subs: Vec<&HirPat>| {
        subs.into_iter()
            .try_fold(false, |found, sub| Some(binds_storage(tcx, sub)? | found))
    };
    let whole = |pattern: &HirPat| match tcx.kind_of(pattern.ty) {
        TyKind::Ref { .. } => None,
        TyKind::Bool | TyKind::Char | TyKind::Int(_) | TyKind::Float(_) | TyKind::Unit => {
            Some(false)
        }
        _ => Some(true),
    };
    match &pattern.kind {
        HirPatKind::Binding { .. } => whole(pattern),
        HirPatKind::At { sub, .. } => Some(whole(pattern)? | binds_storage(tcx, sub)?),
        HirPatKind::Tuple(subs)
        | HirPatKind::Variant { fields: subs, .. }
        | HirPatKind::Or(subs) => any(subs.iter().collect()),
        HirPatKind::Struct { fields, .. } => {
            // A shorthand field binds its value whole.
            let shorthand = fields.iter().any(|field| field.pattern.is_none());
            let written = any(fields
                .iter()
                .filter_map(|field| field.pattern.as_ref())
                .collect());
            Some(written? | shorthand)
        }
        HirPatKind::Slice {
            prefix,
            rest,
            suffix,
        } => any(prefix.iter().chain(rest.as_deref()).chain(suffix).collect()),
        HirPatKind::Ref { .. } => None,
        HirPatKind::Wildcard
        | HirPatKind::Literal(_)
        | HirPatKind::Rest
        | HirPatKind::Range { .. } => Some(false),
    }
}

impl Lowerer<'_> {
    /// Whether an arm writes the place `scrutinee` reads and then uses what its
    /// pattern bound there. Bindings are parts of the matched place, so such a
    /// match reads a copy.
    pub(super) fn match_outlives_source(
        &self,
        (scrutinee, ty): (&AstExpr, gossamer_types::Ty),
        arms: &[AstMatchArm],
        lowered: &[HirMatchArm],
    ) -> bool {
        // A match on a reference binds parts of the value behind it.
        if matches!(self.tcx.kind_of(ty), TyKind::Ref { .. }) {
            return false;
        }
        let mut storage = false;
        for arm in lowered {
            match binds_storage(self.tcx, &arm.pattern) {
                Some(found) => storage |= found,
                None => return false,
            }
        }
        if !storage {
            return false;
        }
        let mut place = scrutinee;
        // `xs.first()` returns an element of `xs`. `xs.pop()` takes one out, so
        // what it returns is not part of `xs`.
        while let AstExprKind::MethodCall { receiver, name, .. } = &place.kind {
            if TAKES_OUT.contains(&name.name.as_str()) {
                return false;
            }
            place = receiver;
        }
        let Some((root, steps)) = place_path(self.resolutions, place) else {
            return false;
        };
        arms.iter().any(|arm| {
            let mut bound = Bound(HashSet::new());
            bound.visit_pattern(&arm.pattern);
            let mut finder = WriteInUse {
                resolutions: self.resolutions,
                table: self.table,
                root,
                steps: &steps,
                bound: bound.0,
                repeats: 0,
                written_from: None,
                anytime: false,
                last_use: None,
            };
            for part in arm.guard.iter().chain(std::iter::once(&arm.body)) {
                finder.visit_expr(part);
            }
            // A closure writes what it captures from wherever the arm calls it.
            if finder.last_use.is_some() && self.closure_written.contains(&root) {
                let mut uses = ClosureUse {
                    table: self.table,
                    tcx: self.tcx,
                    found: false,
                };
                uses.visit_expr(&arm.body);
                finder.anytime |= uses.found;
            }
            finder.found()
        })
    }

    /// Replaces `scrutinee` with a new variable and returns the `let` that sets
    /// it.
    pub(super) fn bind_match_source(&mut self, scrutinee: &mut HirExpr) -> HirStmt {
        let (ty, span) = (scrutinee.ty, scrutinee.span);
        let read = HirExpr {
            id: self.fresh(),
            span,
            ty,
            kind: HirExprKind::Path {
                segments: vec![Ident::new(MATCH_SOURCE)],
                def: None,
            },
        };
        let value = std::mem::replace(scrutinee, read);
        HirStmt {
            id: self.fresh(),
            span,
            kind: HirStmtKind::Let {
                pattern: HirPat {
                    id: self.fresh(),
                    span,
                    ty,
                    kind: HirPatKind::Binding {
                        name: Ident::new(MATCH_SOURCE),
                        mutable: false,
                    },
                },
                ty,
                init: Some(value),
            },
        }
    }
}
