//! Rewrites a standard-library trait's method called by its path,
//! `http::Handler::serve(h, r)`, into the method call it names,
//! `h.serve(r)`, after resolution and before type checking. A user trait's
//! method called by path resolves to its declaration; a std trait's has none
//! in the checked source, so it dispatches through the receiver as the
//! method call does, on every tier.

#![forbid(unsafe_code)]

use std::collections::HashSet;

use gossamer_ast::visitor::{VisitorMut, walk_expr_mut};
use gossamer_ast::{Expr, ExprKind, ItemKind, SourceFile};

/// Rewrites every call of a std trait's method by path in `sf`.
pub fn rewrite_std_trait_method_paths(sf: &mut SourceFile) {
    let mut local_modules = HashSet::new();
    collect_module_names(&sf.items, &mut local_modules);
    let mut pass = Rewrite {
        local_modules: &local_modules,
    };
    pass.visit_source_file(sf);
}

fn collect_module_names(items: &[gossamer_ast::Item], out: &mut HashSet<String>) {
    for item in items {
        if let ItemKind::Mod(decl) = &item.kind {
            out.insert(decl.name.name.clone());
            if let gossamer_ast::ModBody::Inline(inner) = &decl.body {
                collect_module_names(inner, out);
            }
        }
    }
}

struct Rewrite<'a> {
    local_modules: &'a HashSet<String>,
}

impl Rewrite<'_> {
    /// Whether `segments`, without the method, name a std trait: a trait the
    /// standard library declares, reached through its module's name, which no
    /// module of the program shadows.
    fn names_std_trait(&self, segments: &[String]) -> bool {
        let Some((trait_name, module)) = segments.split_last() else {
            return false;
        };
        let Some(head) = module.first() else {
            return false;
        };
        crate::checker::STDLIB_TRAIT_NAMES.contains(&trait_name.as_str())
            && !self.local_modules.contains(head)
            && gossamer_resolve::STDLIB_MODULES
                .binary_search(&head.as_str())
                .is_ok()
    }
}

impl VisitorMut for Rewrite<'_> {
    fn visit_expr(&mut self, expr: &mut Expr) {
        walk_expr_mut(self, expr);
        let ExprKind::Call { callee, args } = &mut expr.kind else {
            return;
        };
        let ExprKind::Path(path) = &callee.kind else {
            return;
        };
        if args.is_empty() || path.segments.len() < 3 {
            return;
        }
        let names: Vec<String> = path.segments.iter().map(|s| s.name.name.clone()).collect();
        if !self.names_std_trait(&names[..names.len() - 1]) {
            return;
        }
        let method = path.segments[path.segments.len() - 1].clone();
        let name_span = callee.span;
        let mut rest = std::mem::take(args);
        let receiver = rest.remove(0);
        expr.kind = ExprKind::MethodCall {
            receiver: Box::new(receiver),
            name: method.name,
            name_span,
            desugared_from: None,
            generics: method.generics,
            args: rest,
        };
    }
}
