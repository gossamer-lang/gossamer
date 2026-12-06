//! Writes to a `mut` binding that a `match` copied out of a `&mut` value.
//!
//! Matching on a `&mut` binds each list-shaped part as a `&mut` into the
//! value and each number, `bool`, or `char` as a copy. `Link(next, mut v) =>
//! v += 10` therefore changes the copy and leaves the value as it was. The
//! same holds for `if let` and `while let`, which parse to a `match`.

#![forbid(unsafe_code)]

use std::collections::HashMap;

use gossamer_ast::visitor::{Visitor, walk_expr, walk_pattern};
use gossamer_ast::{Expr, ExprKind, Mutability, NodeId, Pattern, PatternKind, SourceFile};
use gossamer_lex::Span;
use gossamer_resolve::{Resolution, Resolutions};

use crate::Mutbl;
use crate::context::TyCtxt;
use crate::table::TypeTable;
use crate::ty::TyKind;

/// The lint name `#[lint(..)]` attributes use for these findings.
pub const MATCH_COPY_WRITE_LINT: &str = "write_to_match_copy";

/// One assignment to a copy a `match` took out of a `&mut` value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchCopyWrite {
    /// The assignment.
    pub span: Span,
    /// The binding assigned.
    pub binding: String,
}

/// Every assignment in `sf` to a `mut` binding that a `match` over a `&mut`
/// value bound as a copy.
#[must_use]
pub fn find_match_copy_writes(
    sf: &SourceFile,
    resolutions: &Resolutions,
    table: &TypeTable,
    tcx: &TyCtxt,
) -> Vec<MatchCopyWrite> {
    let mut finder = Finder {
        resolutions,
        table,
        tcx,
        found: Vec::new(),
    };
    finder.visit_source_file(sf);
    finder.found
}

struct Finder<'a> {
    resolutions: &'a Resolutions,
    table: &'a TypeTable,
    tcx: &'a TyCtxt,
    found: Vec<MatchCopyWrite>,
}

impl Finder<'_> {
    fn is_mut_reference(&self, node: NodeId) -> bool {
        self.table.get(node).is_some_and(|ty| {
            matches!(
                self.tcx.kind_of(ty),
                TyKind::Ref {
                    mutability: Mutbl::Mut,
                    ..
                }
            )
        })
    }
}

impl Visitor for Finder<'_> {
    fn visit_expr(&mut self, expr: &Expr) {
        if let ExprKind::Match { scrutinee, arms } = &expr.kind
            && self.is_mut_reference(scrutinee.id)
        {
            for arm in arms {
                let mut copies = Copies {
                    finder: self,
                    bound: HashMap::new(),
                };
                copies.visit_pattern(&arm.pattern);
                let bound = copies.bound;
                if bound.is_empty() {
                    continue;
                }
                let mut writes = Writes {
                    resolutions: self.resolutions,
                    bound: &bound,
                    found: &mut self.found,
                };
                if let Some(guard) = &arm.guard {
                    writes.visit_expr(guard);
                }
                writes.visit_expr(&arm.body);
            }
        }
        walk_expr(self, expr);
    }
}

/// The `mut` bindings of one pattern that hold a copy, not a reference.
struct Copies<'f, 'a> {
    finder: &'f Finder<'a>,
    bound: HashMap<NodeId, String>,
}

impl Visitor for Copies<'_, '_> {
    fn visit_pattern(&mut self, pattern: &Pattern) {
        if let PatternKind::Ident {
            name,
            mutability: Mutability::Mutable,
            ..
        } = &pattern.kind
            && !self.finder.is_mut_reference(pattern.id)
        {
            self.bound.insert(pattern.id, name.name.clone());
        }
        walk_pattern(self, pattern);
    }
}

/// Assignments whose place is rooted at one of `bound`.
struct Writes<'w> {
    resolutions: &'w Resolutions,
    bound: &'w HashMap<NodeId, String>,
    found: &'w mut Vec<MatchCopyWrite>,
}

impl Visitor for Writes<'_> {
    fn visit_expr(&mut self, expr: &Expr) {
        if let ExprKind::Assign { place, .. } = &expr.kind {
            let mut root = &**place;
            while let ExprKind::FieldAccess { receiver, .. }
            | ExprKind::Index { base: receiver, .. } = &root.kind
            {
                root = receiver;
            }
            if let ExprKind::Path(_) = &root.kind
                && let Some(Resolution::Local(id)) = self.resolutions.get(root.id)
                && let Some(name) = self.bound.get(&id)
            {
                self.found.push(MatchCopyWrite {
                    span: expr.span,
                    binding: name.clone(),
                });
            }
        }
        walk_expr(self, expr);
    }
}
