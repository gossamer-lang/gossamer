//! Calls of std methods removed as a second spelling of a field.

use gossamer_ast::visitor::{Visitor, walk_expr};
use gossamer_ast::{Expr, ExprKind, SourceFile};
use gossamer_lex::Span;

use crate::{TyCtxt, TyKind, TypeTable};

/// `(type, method)` pairs removed in favor of the field of the same name.
const FIELD_TWINS: &[(&str, &str)] = &[("http::Request", "path"), ("http::Request", "method")];

/// A call of a method that only reads the field of the same name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedMethodCall {
    /// The whole call.
    pub span: Span,
    /// The `()` after the method name, which the fix deletes.
    pub parens: Span,
    /// The receiver's type.
    pub owner: &'static str,
    /// The method, also the field's name.
    pub method: &'static str,
}

/// Every call in `sf` of a method removed in favor of the field of the same name.
#[must_use]
pub fn find_removed_method_calls(
    sf: &SourceFile,
    table: &TypeTable,
    tcx: &TyCtxt,
) -> Vec<RemovedMethodCall> {
    let mut finder = Finder {
        table,
        tcx,
        out: Vec::new(),
    };
    finder.visit_source_file(sf);
    finder.out
}

struct Finder<'a> {
    table: &'a TypeTable,
    tcx: &'a TyCtxt,
    out: Vec<RemovedMethodCall>,
}

impl Finder<'_> {
    fn receiver_name(&self, receiver: &Expr) -> Option<&str> {
        let mut ty = self.table.get(receiver.id)?;
        while let Some(TyKind::Ref { inner, .. }) = self.tcx.kind(ty) {
            ty = *inner;
        }
        match self.tcx.kind(ty)? {
            TyKind::Adt { def, .. } => self.tcx.def_name(*def),
            _ => None,
        }
    }
}

impl Visitor for Finder<'_> {
    fn visit_expr(&mut self, expr: &Expr) {
        if let ExprKind::MethodCall {
            receiver,
            name,
            name_span,
            args,
            ..
        } = &expr.kind
            && args.is_empty()
            && let Some(owner) = self.receiver_name(receiver)
            && let Some(&(owner, method)) = FIELD_TWINS
                .iter()
                .find(|(ty, method)| *ty == owner && *method == name.name)
        {
            self.out.push(RemovedMethodCall {
                span: expr.span,
                parens: Span {
                    file: expr.span.file,
                    start: name_span.end,
                    end: expr.span.end,
                },
                owner,
                method,
            });
        }
        walk_expr(self, expr);
    }
}
