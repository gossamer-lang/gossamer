//! Items declared inside a function body.
//!
//! An item in a block is an ordinary item whose name is seen only in that
//! block, by its other items everywhere and by its statements from the
//! declaration on: it captures nothing of the function around it. Each one moves to the
//! module holding the function under a name no program can write, and every
//! mention in its block follows, so all that reads a module's items (derives,
//! trait impls, static initial values, name lookup on each tier) treats it as
//! one of them.

use std::collections::HashMap;

use gossamer_abi::program_symbol::nested_item_name;
use gossamer_ast::items::{
    EnumDecl, FnDecl, FnParam, GenericParam, Generics, ImplItem, StructBody, TraitBound, TraitItem,
    WhereClause,
};
use gossamer_ast::visitor::{
    VisitorMut, walk_block_mut, walk_expr_mut, walk_item_mut, walk_path_expr_mut, walk_pattern_mut,
    walk_type_path_mut,
};
use gossamer_ast::{
    Block, Expr, ExprKind, Ident, Item, ItemKind, ModBody, Mutability, Pattern, PatternKind,
    SourceFile, Stmt, StmtKind, Visitor,
};
use gossamer_lex::Span;

/// Names by the item each stands for, as its block spells it.
type Renames = HashMap<String, String>;

/// Moves every item declared inside a function body of `sf` to the module
/// the function belongs to.
pub fn hoist_nested_items(sf: &mut SourceFile) {
    if !has_nested_item(sf) {
        return;
    }
    let mut modules = Vec::new();
    hoist_in(&mut sf.items, 0, &mut modules);
    let mut hoister = Hoister::at(0);
    for stmt in &mut sf.top_level_stmts {
        hoister.visit_stmt(stmt);
    }
    sf.items.append(&mut hoister.out);
    modules.append(&mut hoister.modules);
    // An import written in a module travels apart from it, under its path.
    for module in modules {
        for import in &mut sf.uses {
            if module.span.start <= import.span.start && import.span.end <= module.span.end {
                if let Some(segment) = import.module.get_mut(module.depth) {
                    segment.clone_from(&module.name);
                }
            }
        }
    }
}

/// A module moved out of a function body.
struct MovedModule {
    span: Span,
    /// How many modules hold it.
    depth: usize,
    name: String,
}

/// Whether a function body of `sf` declares an item.
pub(crate) fn has_nested_item(sf: &SourceFile) -> bool {
    struct Finder(bool);
    impl Visitor for Finder {
        fn visit_stmt(&mut self, stmt: &Stmt) {
            if matches!(&stmt.kind, StmtKind::Item(item) if moves(item)) {
                self.0 = true;
            }
            if !self.0 {
                gossamer_ast::visitor::walk_stmt(self, stmt);
            }
        }
    }
    let mut finder = Finder(false);
    finder.visit_source_file(sf);
    for stmt in &sf.top_level_stmts {
        finder.visit_stmt(stmt);
    }
    finder.0
}

fn moves(item: &Item) -> bool {
    !matches!(item.kind, ItemKind::AttrItem(_))
}

fn hoist_in(items: &mut Vec<Item>, depth: usize, modules: &mut Vec<MovedModule>) {
    let mut out = Vec::with_capacity(items.len());
    for mut item in items.drain(..) {
        let mut hoister = Hoister::at(depth);
        hoister.visit_item(&mut item);
        out.push(item);
        out.append(&mut hoister.out);
        modules.append(&mut hoister.modules);
    }
    *items = out;
}

/// Takes the items out of each block it walks, innermost block first, so an
/// inner item of the same name is already apart from an outer one.
struct Hoister {
    /// How many modules hold the item being walked.
    depth: usize,
    out: Vec<Item>,
    modules: Vec<MovedModule>,
}

impl Hoister {
    fn at(depth: usize) -> Self {
        Self {
            depth,
            out: Vec::new(),
            modules: Vec::new(),
        }
    }
}

impl VisitorMut for Hoister {
    fn visit_item(&mut self, item: &mut Item) {
        // The items a module's functions declare stay inside that module.
        if let ItemKind::Mod(decl) = &mut item.kind {
            if let ModBody::Inline(inner) = &mut decl.body {
                hoist_in(inner, self.depth + 1, &mut self.modules);
            }
            return;
        }
        walk_item_mut(self, item);
    }

    fn visit_block(&mut self, block: &mut Block) {
        let mut declared = Renames::new();
        for stmt in &block.stmts {
            if let StmtKind::Item(item) = &stmt.kind
                && moves(item)
                && let Some(name) = item_name(&item.kind)
            {
                declared
                    .entry(name.name.clone())
                    .or_insert_with(|| nested_item_name(&name.name, item.span.start));
            }
        }
        if declared.is_empty() {
            walk_block_mut(self, block);
            return;
        }
        // The items of a block have no order, so each sees the others wherever
        // they are written. A statement runs in its turn, so it sees an item
        // from the item's declaration on, as it does a `let`; a `let` of the
        // same name written before the declaration keeps the name.
        let mut items = Renamer { names: declared };
        let mut statements = Renamer {
            names: Renames::new(),
        };
        let mut kept_by_let: Vec<String> = Vec::new();
        for mut stmt in std::mem::take(&mut block.stmts) {
            let from = self.out.len();
            self.visit_stmt(&mut stmt);
            match stmt.kind {
                StmtKind::Item(item) if moves(&item) => {
                    if let Some(name) = item_name(&item.kind)
                        && let Some(renamed) = items.names.get(&name.name)
                    {
                        if !kept_by_let.contains(&name.name) {
                            statements.names.insert(name.name.clone(), renamed.clone());
                        }
                        if matches!(item.kind, ItemKind::Mod(_)) {
                            self.modules.push(MovedModule {
                                span: item.span,
                                depth: self.depth,
                                name: renamed.clone(),
                            });
                        }
                    }
                    self.out.push(*item);
                    for moved in &mut self.out[from..] {
                        items.visit_item(moved);
                    }
                }
                kind => {
                    let mut stmt = Stmt { kind, ..stmt };
                    if let StmtKind::Let { pattern, .. } = &stmt.kind {
                        let mut bound = Vec::new();
                        binding_names(pattern, &mut bound);
                        kept_by_let.extend(bound.into_iter().filter(|name| {
                            items.names.contains_key(name) && !statements.names.contains_key(name)
                        }));
                    }
                    statements.visit_stmt(&mut stmt);
                    block.stmts.push(stmt);
                    for moved in &mut self.out[from..] {
                        statements.visit_item(moved);
                    }
                }
            }
        }
        if let Some(tail) = &mut block.tail {
            let from = self.out.len();
            self.visit_expr(tail);
            statements.visit_expr(tail);
            for moved in &mut self.out[from..] {
                statements.visit_item(moved);
            }
        }
    }
}

fn item_name(kind: &ItemKind) -> Option<&Ident> {
    match kind {
        ItemKind::Fn(decl) => Some(&decl.name),
        ItemKind::Struct(decl) => Some(&decl.name),
        ItemKind::Enum(decl) => Some(&decl.name),
        ItemKind::Trait(decl) => Some(&decl.name),
        ItemKind::TypeAlias(decl) => Some(&decl.name),
        ItemKind::Const(decl) => Some(&decl.name),
        ItemKind::Static(decl) => Some(&decl.name),
        ItemKind::Mod(decl) => Some(&decl.name),
        ItemKind::Impl(_) | ItemKind::AttrItem(_) => None,
    }
}

/// Renames every mention of the items in one block. A local binding of the
/// same name is renamed with its uses, so it hides the item as it did.
struct Renamer {
    names: Renames,
}

impl Renamer {
    fn rename(&self, name: &mut Ident) {
        if let Some(new) = self.names.get(&name.name) {
            name.name.clone_from(new);
        }
    }

    fn bounds(&mut self, bounds: &mut [TraitBound]) {
        for bound in bounds {
            self.visit_type_path(&mut bound.path);
            for binding in &mut bound.bindings {
                self.visit_type(&mut binding.ty);
            }
        }
    }

    fn generics(&mut self, generics: &mut Generics, where_clause: &mut WhereClause) {
        for param in &mut generics.params {
            match param {
                GenericParam::Lifetime { .. } => {}
                GenericParam::Type {
                    bounds, default, ..
                } => {
                    self.bounds(bounds);
                    if let Some(default) = default {
                        self.visit_type(default);
                    }
                }
                GenericParam::Const { ty, default, .. } => {
                    self.visit_type(ty);
                    if let Some(default) = default {
                        self.visit_expr(default);
                    }
                }
            }
        }
        for predicate in &mut where_clause.predicates {
            self.visit_type(&mut predicate.bounded);
            self.bounds(&mut predicate.bounds);
        }
    }

    /// Runs `walk` with the names in `hidden` left as they are, since in what
    /// it walks they mean a parameter rather than the item.
    fn hiding(&mut self, hidden: &[String], walk: impl FnOnce(&mut Self)) {
        let set_aside: Vec<_> = hidden
            .iter()
            .filter_map(|name| self.names.remove_entry(name))
            .collect();
        walk(self);
        self.names.extend(set_aside);
    }

    /// The parameters of `decl` keep their names, which its callers may write.
    fn function(&mut self, decl: &mut FnDecl) {
        let mut hidden = generic_names(&decl.generics);
        for param in &decl.params {
            if let FnParam::Typed { pattern, .. } = param {
                binding_names(pattern, &mut hidden);
            }
        }
        self.hiding(&hidden, |this| {
            this.generics(&mut decl.generics, &mut decl.where_clause);
            for param in &mut decl.params {
                if let FnParam::Typed {
                    pattern,
                    ty,
                    default,
                    ..
                } = param
                {
                    this.visit_pattern(pattern);
                    this.visit_type(ty);
                    if let Some(default) = default {
                        this.visit_expr(default);
                    }
                }
            }
            if let Some(ret) = &mut decl.ret {
                this.visit_type(ret);
            }
            if let Some(body) = &mut decl.body {
                this.visit_expr(body);
            }
        });
    }

    fn body(&mut self, body: &mut StructBody) {
        match body {
            StructBody::Named(fields) => {
                for field in fields {
                    self.visit_type(&mut field.ty);
                    if let Some(default) = &mut field.default {
                        self.visit_expr(default);
                    }
                }
            }
            StructBody::Tuple(fields) => {
                for field in fields {
                    self.visit_type(&mut field.ty);
                }
            }
            StructBody::Unit => {}
        }
    }

    fn impl_items(&mut self, items: &mut [ImplItem]) {
        for item in items {
            match item {
                ImplItem::Fn(decl) => self.function(decl),
                ImplItem::Type { ty, .. } => self.visit_type(ty),
                ImplItem::Const { ty, value, .. } => {
                    self.visit_type(ty);
                    self.visit_expr(value);
                }
            }
        }
    }

    fn enumeration(&mut self, decl: &mut EnumDecl) {
        self.generics(&mut decl.generics, &mut decl.where_clause);
        for variant in &mut decl.variants {
            self.body(&mut variant.body);
            if let Some(value) = &mut variant.discriminant {
                self.visit_expr(value);
            }
        }
        self.bounds(&mut decl.traits);
        self.impl_items(&mut decl.items);
    }

    fn trait_items(&mut self, items: &mut [TraitItem]) {
        for item in items {
            match item {
                TraitItem::Fn(decl) => self.function(decl),
                TraitItem::Type {
                    bounds, default, ..
                } => {
                    self.bounds(bounds);
                    if let Some(ty) = default {
                        self.visit_type(ty);
                    }
                }
                TraitItem::Const { ty, default, .. } => {
                    self.visit_type(ty);
                    if let Some(value) = default {
                        self.visit_expr(value);
                    }
                }
            }
        }
    }
}

impl VisitorMut for Renamer {
    fn visit_item(&mut self, item: &mut Item) {
        match &mut item.kind {
            ItemKind::Fn(decl) => {
                self.rename(&mut decl.name);
                self.function(decl);
            }
            ItemKind::Struct(decl) => {
                self.rename(&mut decl.name);
                let hidden = generic_names(&decl.generics);
                self.hiding(&hidden, |this| {
                    this.generics(&mut decl.generics, &mut decl.where_clause);
                    this.body(&mut decl.body);
                    this.bounds(&mut decl.traits);
                    this.impl_items(&mut decl.items);
                });
            }
            ItemKind::Enum(decl) => {
                self.rename(&mut decl.name);
                let hidden = generic_names(&decl.generics);
                self.hiding(&hidden, |this| this.enumeration(decl));
            }
            ItemKind::Trait(decl) => {
                self.rename(&mut decl.name);
                let hidden = generic_names(&decl.generics);
                self.hiding(&hidden, |this| {
                    this.generics(&mut decl.generics, &mut decl.where_clause);
                    this.bounds(&mut decl.supertraits);
                    this.trait_items(&mut decl.items);
                });
            }
            ItemKind::Impl(decl) => {
                let hidden = generic_names(&decl.generics);
                self.hiding(&hidden, |this| {
                    this.generics(&mut decl.generics, &mut decl.where_clause);
                    if let Some(bound) = &mut decl.trait_ref {
                        this.bounds(std::slice::from_mut(bound));
                    }
                    this.visit_type(&mut decl.self_ty);
                    this.impl_items(&mut decl.items);
                });
            }
            ItemKind::TypeAlias(decl) => {
                self.rename(&mut decl.name);
                let hidden = generic_names(&decl.generics);
                self.hiding(&hidden, |this| this.visit_type(&mut decl.ty));
            }
            ItemKind::Const(decl) => {
                self.rename(&mut decl.name);
                walk_item_mut(self, item);
            }
            ItemKind::Static(decl) => {
                self.rename(&mut decl.name);
                walk_item_mut(self, item);
            }
            // What a module holds sees nothing of the block around it.
            ItemKind::Mod(decl) => self.rename(&mut decl.name),
            ItemKind::AttrItem(_) => {}
        }
    }

    fn visit_expr(&mut self, expr: &mut Expr) {
        match &mut expr.kind {
            ExprKind::Struct { path, .. } => self.visit_path_expr(path),
            ExprKind::MethodCall { generics, .. } => {
                for arg in generics {
                    self.visit_generic_arg(arg);
                }
            }
            _ => {}
        }
        walk_expr_mut(self, expr);
    }

    fn visit_path_expr(&mut self, path: &mut gossamer_ast::PathExpr) {
        if let Some(head) = path.segments.first_mut() {
            self.rename(&mut head.name);
        }
        walk_path_expr_mut(self, path);
    }

    fn visit_type_path(&mut self, path: &mut gossamer_ast::TypePath) {
        if let Some(head) = path.segments.first_mut() {
            self.rename(&mut head.name);
        }
        for segment in &mut path.segments {
            for binding in &mut segment.assoc_bindings {
                self.visit_type(&mut binding.ty);
            }
        }
        walk_type_path_mut(self, path);
    }

    fn visit_pattern(&mut self, pattern: &mut Pattern) {
        let span = pattern.span;
        match &mut pattern.kind {
            PatternKind::Ident { name, .. } => self.rename(name),
            PatternKind::TupleStruct { path, .. } => self.visit_type_path(path),
            PatternKind::Struct { path, fields, .. } => {
                self.visit_type_path(path);
                // A shorthand names the field and its binding at once; only
                // the binding is renamed.
                for field in fields {
                    if field.pattern.is_none() && self.names.contains_key(&field.name.name) {
                        let kind = PatternKind::Ident {
                            mutability: Mutability::Immutable,
                            name: field.name.clone(),
                            subpattern: None,
                        };
                        field.pattern = Some(Pattern::new(field.id, span, kind));
                    }
                }
            }
            _ => {}
        }
        walk_pattern_mut(self, pattern);
    }
}

fn generic_names(generics: &Generics) -> Vec<String> {
    generics
        .params
        .iter()
        .filter_map(|param| match param {
            GenericParam::Type { name, .. } | GenericParam::Const { name, .. } => {
                Some(name.name.clone())
            }
            GenericParam::Lifetime { .. } => None,
        })
        .collect()
}

fn binding_names(pattern: &Pattern, out: &mut Vec<String>) {
    struct Names<'a>(&'a mut Vec<String>);
    impl Visitor for Names<'_> {
        fn visit_pattern(&mut self, pattern: &Pattern) {
            match &pattern.kind {
                PatternKind::Ident { name, .. } => self.0.push(name.name.clone()),
                PatternKind::Struct { fields, .. } => self.0.extend(
                    fields
                        .iter()
                        .filter(|field| field.pattern.is_none())
                        .map(|field| field.name.name.clone()),
                ),
                _ => {}
            }
            gossamer_ast::visitor::walk_pattern(self, pattern);
        }
    }
    Names(out).visit_pattern(pattern);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hoisted(source: &str) -> SourceFile {
        let file = gossamer_lex::SourceMap::new().add_file("test.gos", source.to_string());
        let (mut sf, diagnostics) = crate::parse_source_file(source, file);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        hoist_nested_items(&mut sf);
        sf
    }

    fn printed(source: &str) -> String {
        let sf = hoisted(source);
        format!("{:?}", sf.items)
    }

    #[test]
    fn items_of_a_body_join_the_module_that_holds_the_function() {
        let sf = hoisted(
            "fn f() -> i64 { struct P { x: i64 } impl P { fn g(&self) -> i64 { self.x } } P { x: 1 }.g() }\n\
             mod m { fn h() -> i64 { const K: i64 = 2; K } }\n",
        );
        assert_eq!(sf.items.len(), 4);
        let ItemKind::Mod(module) = &sf.items[3].kind else {
            panic!("the module stays last: {:?}", sf.items[3].kind);
        };
        assert!(matches!(&module.body, ModBody::Inline(items) if items.len() == 2));
        assert!(!has_nested_item(&sf));
    }

    #[test]
    fn a_name_two_blocks_declare_stays_two_items() {
        let sf = hoisted(
            "fn f(b: bool) -> i64 { fn h() -> i64 { 1 } { fn h() -> i64 { 2 } h() } + h() }\n",
        );
        let names: std::collections::HashSet<_> = sf
            .items
            .iter()
            .filter_map(|item| item_name(&item.kind).map(|name| name.name.clone()))
            .collect();
        assert_eq!(names.len(), 3, "{names:?}");
    }

    /// How many times `text` names `name` as the source spells it.
    fn as_written(text: &str, name: &str) -> usize {
        text.matches(&format!("name: \"{name}\"")).count()
    }

    #[test]
    fn a_statement_sees_an_item_from_its_declaration_and_an_item_sees_every_item() {
        let sf = hoisted(
            "const K: i64 = 1\n\
             fn f() -> i64 { let a = K\n const J: i64 = K\n { const K: i64 = 3; K } const K: i64 = 2\n a + J + K }\n",
        );
        let ItemKind::Fn(f) = &sf.items[1].kind else {
            panic!("the function keeps its place: {:?}", sf.items[1].kind);
        };
        assert_eq!(as_written(&format!("{:?}", f.body), "K"), 1, "{:?}", f.body);
        assert_eq!(as_written(&format!("{:?}", &sf.items[2..]), "K"), 0);
    }

    #[test]
    fn a_let_written_before_an_item_of_its_name_keeps_the_name() {
        let sf = hoisted(
            "fn f() -> i64 { let k = 1\n fn k() -> i64 { 2 }\n fn j() -> i64 { k() }\n k + j() }\n",
        );
        let ItemKind::Fn(f) = &sf.items[0].kind else {
            panic!("the function keeps its place: {:?}", sf.items[0].kind);
        };
        assert_eq!(as_written(&format!("{:?}", f.body), "k"), 2, "{:?}", f.body);
        assert_eq!(as_written(&format!("{:?}", &sf.items[1..]), "k"), 0);
    }

    #[test]
    fn parameters_and_field_names_keep_their_spelling() {
        let text = printed(
            "fn f() -> i64 { fn k(k: i64) -> i64 { k } struct P { k: i64 } let P { k } = P { k: k(k: 1) }\n k }\n",
        );
        assert!(text.contains("name: Ident { name: \"k\" }"), "{text}");
    }
}
