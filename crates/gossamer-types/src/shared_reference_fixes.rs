//! Which GP0055 rewrites keep a program's meaning.
//!
//! Up to 0.89, `let b = &x` (and the same `&x` in `for`, `if let`,
//! `while let`, or `match`) made `b` see later changes to `x`. Without the
//! `&`, `b` is a copy of `x` at that line. The two agree unless the code
//! changes `x` and also uses `b` after the line; there the fix is left to
//! the author.
//!
//! A change is any assignment rooted at `x`, a `&mut` taken of it, or a call
//! on it of a method that can write its receiver (a built-in mutating method,
//! or one the program declares with `&mut self`), in the scope or in a
//! closure written there. A `static` counts any call at all, since a
//! function may change it.

#![forbid(unsafe_code)]

use std::collections::HashSet;

use gossamer_ast::visitor::{Visitor, walk_expr, walk_item, walk_pattern};
use gossamer_ast::{
    Block, Expr, ExprKind, FnDecl, FnParam, ImplItem, Item, ItemKind, ModBody, Mutability, NodeId,
    Pattern, PatternKind, Receiver, SourceFile, StmtKind, TypeKind, UnaryOp,
};
use gossamer_diagnostics::Diagnostic;
use gossamer_lex::Span;
use gossamer_resolve::{DefId, Resolution, Resolutions};

/// Removes the suggestion from each GP0055 diagnostic whose rewrite would
/// change what the program does, and says why.
pub fn withhold_meaning_changing_fixes(
    sf: &SourceFile,
    resolutions: &Resolutions,
    source: &str,
    diagnostics: &mut [Diagnostic],
) {
    let sites: Vec<(usize, Span)> = diagnostics
        .iter()
        .enumerate()
        .filter(|(_, diag)| diag.code.0 == "GP0055" && !diag.suggestions.is_empty())
        .filter_map(|(index, diag)| {
            let label = diag.labels.iter().find(|label| label.primary)?;
            Some((index, label.location.span))
        })
        .collect();
    if sites.is_empty() {
        return;
    }
    let mut writing_methods = HashSet::new();
    collect_writing_methods(&sf.items, &mut writing_methods);
    let mut finder = Finder {
        resolutions,
        source,
        sites: &sites,
        writing_methods,
        mutable: HashSet::new(),
        unsafe_sites: Vec::new(),
    };
    finder.visit_source_file(sf);
    for (index, root) in finder.unsafe_sites {
        let diag = &mut diagnostics[index];
        diag.suggestions.clear();
        diag.notes.push(format!(
            "not fixed automatically: the code changes `{root}` after this line, and without the \
             `&` this copy would keep the old value. Use `{root}` directly where you need its \
             current value, then remove the `&`"
        ));
    }
}

/// Where a reference's source lives.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Root {
    Local(NodeId),
    Static(DefId),
}

struct Finder<'a> {
    resolutions: &'a Resolutions,
    source: &'a str,
    sites: &'a [(usize, Span)],
    /// Methods the program declares with a `&mut self` receiver.
    writing_methods: HashSet<String>,
    /// Bindings that can change: `let mut`, `mut` parameters, and `&mut`
    /// parameters.
    mutable: HashSet<NodeId>,
    unsafe_sites: Vec<(usize, String)>,
}

impl Finder<'_> {
    /// The GP0055 diagnostic whose `&` directly precedes `expr`.
    fn site_before(&self, expr: &Expr) -> Option<usize> {
        self.sites.iter().find_map(|(index, amp)| {
            let (end, start) = (amp.end as usize, expr.span.start as usize);
            let gap = self.source.get(end..start)?;
            (amp.file == expr.span.file && gap.trim().is_empty()).then_some(*index)
        })
    }

    fn root_of(&self, expr: &Expr) -> Option<(Root, String)> {
        match &expr.kind {
            ExprKind::Path(path) => {
                let name = path.segments.last()?.name.name.clone();
                match self.resolutions.get(expr.id)? {
                    Resolution::Local(id) => Some((Root::Local(id), name)),
                    Resolution::Def { def, .. } => Some((Root::Static(def), name)),
                    _ => None,
                }
            }
            ExprKind::FieldAccess { receiver, .. } | ExprKind::Index { base: receiver, .. } => {
                self.root_of(receiver)
            }
            _ => None,
        }
    }

    fn params(&mut self, decl: &FnDecl) {
        for param in &decl.params {
            if let FnParam::Typed { pattern, ty, .. } = param
                && let PatternKind::Ident { mutability, .. } = &pattern.kind
                && (*mutability == Mutability::Mutable
                    || matches!(
                        ty.kind,
                        TypeKind::Ref {
                            mutability: Mutability::Mutable,
                            ..
                        }
                    ))
            {
                self.mutable.insert(pattern.id);
            }
        }
    }

    /// Records `site` when the names `pattern` binds from `init` can see a
    /// change to its root within `scope`.
    fn check(&mut self, site: usize, init: &Expr, pattern: &Pattern, scope: &[&Expr]) {
        let Some((root, name)) = self.root_of(init) else {
            return;
        };
        if let Root::Local(id) = root
            && !self.mutable.contains(&id)
        {
            return;
        }
        let mut bound = HashSet::new();
        collect_bindings(pattern, &mut bound);
        let mut scan = Scan {
            finder: self,
            root,
            bound: &bound,
            changes: false,
            reads: false,
        };
        for expr in scope {
            scan.visit_expr(expr);
        }
        if scan.changes && scan.reads {
            self.unsafe_sites.push((site, name));
        }
    }

    fn check_block(&mut self, block: &Block) {
        for (at, stmt) in block.stmts.iter().enumerate() {
            let StmtKind::Let {
                pattern,
                init: Some(init),
                ..
            } = &stmt.kind
            else {
                continue;
            };
            let Some(site) = self.site_before(init) else {
                continue;
            };
            let mut scope: Vec<&Expr> = block.stmts[at + 1..]
                .iter()
                .filter_map(|stmt| match &stmt.kind {
                    StmtKind::Expr { expr, .. } => Some(&**expr),
                    StmtKind::Let { init, .. } => init.as_deref(),
                    _ => None,
                })
                .collect();
            scope.extend(block.tail.as_deref());
            self.check(site, init, pattern, &scope);
        }
    }
}

impl Visitor for Finder<'_> {
    fn visit_item(&mut self, item: &Item) {
        match &item.kind {
            ItemKind::Fn(decl) => self.params(decl),
            ItemKind::Impl(decl) => {
                for impl_item in &decl.items {
                    if let ImplItem::Fn(decl) = impl_item {
                        self.params(decl);
                    }
                }
            }
            _ => {}
        }
        walk_item(self, item);
    }

    fn visit_pattern(&mut self, pattern: &Pattern) {
        if let PatternKind::Ident {
            mutability: Mutability::Mutable,
            ..
        } = &pattern.kind
        {
            self.mutable.insert(pattern.id);
        }
        walk_pattern(self, pattern);
    }

    fn visit_block(&mut self, block: &Block) {
        // Patterns are visited first so the bindings a block declares are
        // known to be mutable before its statements are judged.
        gossamer_ast::visitor::walk_block(self, block);
        self.check_block(block);
    }

    fn visit_expr(&mut self, expr: &Expr) {
        walk_expr(self, expr);
        match &expr.kind {
            ExprKind::For {
                pattern,
                iter,
                body,
                ..
            } => {
                if let Some(site) = self.site_before(iter) {
                    self.check(site, iter, pattern, &[body]);
                }
            }
            ExprKind::Match { scrutinee, arms } => {
                if let Some(site) = self.site_before(scrutinee) {
                    for arm in arms {
                        let mut scope: Vec<&Expr> = vec![&arm.body];
                        scope.extend(arm.guard.as_ref());
                        let before = self.unsafe_sites.len();
                        self.check(site, scrutinee, &arm.pattern, &scope);
                        if self.unsafe_sites.len() > before {
                            break;
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// Finds, in one scope, a change to `root` and a read of a name in `bound`.
struct Scan<'f, 'a> {
    finder: &'f Finder<'a>,
    root: Root,
    bound: &'f HashSet<NodeId>,
    changes: bool,
    reads: bool,
}

impl Scan<'_, '_> {
    fn rooted_here(&self, expr: &Expr) -> bool {
        self.finder
            .root_of(expr)
            .is_some_and(|(root, _)| root == self.root)
    }
}

impl Visitor for Scan<'_, '_> {
    fn visit_expr(&mut self, expr: &Expr) {
        match &expr.kind {
            ExprKind::Path(_) => {
                if let Some(Resolution::Local(id)) = self.finder.resolutions.get(expr.id)
                    && self.bound.contains(&id)
                {
                    self.reads = true;
                }
            }
            ExprKind::Assign { place, .. } if self.rooted_here(place) => self.changes = true,
            ExprKind::Unary {
                op: UnaryOp::RefMut,
                operand,
            } if self.rooted_here(operand) => self.changes = true,
            ExprKind::MethodCall { receiver, name, .. }
                if self.rooted_here(receiver)
                    && (crate::is_mutating_method_name(&name.name)
                        || self.finder.writing_methods.contains(&name.name)) =>
            {
                self.changes = true;
            }
            ExprKind::Call { .. } | ExprKind::MethodCall { .. }
                if matches!(self.root, Root::Static(_)) =>
            {
                self.changes = true;
            }
            _ => {}
        }
        walk_expr(self, expr);
    }
}

/// Adds the name of every method in `items` that takes `&mut self`.
fn collect_writing_methods(items: &[Item], out: &mut HashSet<String>) {
    fn add(methods: &[ImplItem], out: &mut HashSet<String>) {
        for item in methods {
            if let ImplItem::Fn(decl) = item
                && matches!(
                    decl.params.first(),
                    Some(FnParam::Receiver(Receiver::RefMut))
                )
            {
                out.insert(decl.name.name.clone());
            }
        }
    }
    for item in items {
        match &item.kind {
            ItemKind::Impl(decl) => add(&decl.items, out),
            ItemKind::Struct(decl) => add(&decl.items, out),
            ItemKind::Enum(decl) => add(&decl.items, out),
            ItemKind::Mod(decl) => {
                if let ModBody::Inline(items) = &decl.body {
                    collect_writing_methods(items, out);
                }
            }
            _ => {}
        }
    }
}

/// The ids of every name `pattern` binds.
fn collect_bindings(pattern: &Pattern, out: &mut HashSet<NodeId>) {
    struct Bindings<'o>(&'o mut HashSet<NodeId>);
    impl Visitor for Bindings<'_> {
        fn visit_pattern(&mut self, pattern: &Pattern) {
            if matches!(pattern.kind, PatternKind::Ident { .. }) {
                self.0.insert(pattern.id);
            }
            walk_pattern(self, pattern);
        }
    }
    Bindings(out).visit_pattern(pattern);
}
