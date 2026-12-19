//! AST-walk helpers and the per-lint implementations.
//!
//! Each `lint_*` function is a pure pass `(&SourceFile) -> Vec<Finding>`
//! invoked from [`run_lint`]. The walker helpers are private to the
//! crate so the lint pass and `fix.rs` can traverse every expression
//! in an item body without tripping on exotic constructs.

use std::collections::{BTreeMap, BTreeSet};

use gossamer_ast::{
    AssignOp, BinaryOp, Block, EnumDecl, Expr, ExprKind, ImplItem, Item, ItemKind, Literal,
    ModBody, Mutability, NodeId, PathExpr, Pattern, PatternKind, SourceFile, Stmt, StmtKind,
    StructBody, TraitItem, TypePath, UnaryOp, UseDecl, UseListEntry, UseTarget,
};
use gossamer_lex::Span;

use crate::Finding;
use crate::naming;

/// Dispatches on the lint id and returns the findings from that
/// specific pass. Used by [`crate::run`].
pub(crate) fn run_lint(id: &str, sf: &SourceFile, src: &str) -> Vec<Finding> {
    // The front end reports these for every command that compiles the
    // program ([`crate::removed_std_items`]); here they would be reported twice.
    if crate::ALWAYS_DENY.contains(&id) {
        return Vec::new();
    }
    if let Some(found) = crate::one_way::find(id, sf, src) {
        return found
            .into_iter()
            .map(|r| (r.span, r.message, Some(r.help)))
            .collect();
    }
    match id {
        "unused_variable" => lint_unused_variable(sf),
        "unwrap_used" => lint_unwrap_used(sf, src),
        "unused_import" => lint_unused_import(sf),
        "unused_mut_variable" => lint_unused_mut_variable(sf),
        "needless_return" => lint_needless_return(sf),
        "needless_bool" => lint_needless_bool(sf),
        "comparison_to_bool_literal" => lint_bool_cmp(sf),
        "single_match" => lint_single_match(sf),
        "shadowed_binding" => lint_shadowed_binding(sf),
        "unchecked_result" => lint_unchecked_result(sf, src),
        "empty_block" => lint_empty_block(sf),
        "panic_in_main" => lint_panic_in_main(sf, src),
        "redundant_clone" => lint_redundant_clone(sf),
        "double_negation" => lint_double_negation(sf),
        "self_assignment" => lint_self_assignment(sf, src),
        "todo_macro" => lint_todo_macro(sf, src),
        "i64_only_container_family" => lint_i64_only_container_family(sf),
        "no_effect_statement" => lint_no_effect_statement(sf, src),
        "restated_field_default" => crate::type_forms::restated_defaults(sf, src)
            .into_iter()
            .map(|found| {
                (
                    found.report,
                    format!("`{}` restates its declared default", found.field),
                    Some(format!(
                        "the field declares this value as its default; leave `{}` out of the literal",
                        found.field
                    )),
                )
            })
            .collect(),
        "redundant_default_derive" => crate::type_forms::redundant_default_derives(sf, src)
            .into_iter()
            .map(|(span, _)| {
                (
                    span,
                    "`#[derive(Default)]` on a struct whose every field declares a default"
                        .to_string(),
                    Some(
                        "the struct's own defaults already give it `default()`; drop `Default` \
                         from the derive"
                            .to_string(),
                    ),
                )
            })
            .collect(),
        "bool_literal_in_condition" => lint_bool_literal_in_condition(sf),
        "let_and_return" => lint_let_and_return(sf),
        "collapsible_if" => lint_collapsible_if(sf),
        "if_same_then_else" => lint_if_same_then_else(sf, src),
        "needless_else_after_return" => lint_needless_else_after_return(sf),
        "self_compare" => lint_self_compare(sf),
        "identity_op" => lint_identity_op(sf),
        "unit_let" => lint_unit_let(sf),
        "empty_else" => lint_empty_else(sf),
        "match_bool" => lint_match_bool(sf),
        "needless_parens" => lint_needless_parens(sf, src),
        "manual_not_equal" => lint_manual_not_equal(sf),
        "nested_ternary_if" => lint_nested_ternary_if(sf),
        "absurd_range" => lint_absurd_range(sf),
        "string_literal_concat" => lint_string_literal_concat(sf),
        "chained_negation_literals" => lint_chained_negation_literals(sf),
        "if_not_else" => lint_if_not_else(sf),
        "empty_string_concat" => lint_empty_string_concat(sf),
        "println_newline_only" => lint_println_newline_only(sf),
        "match_same_arms" => lint_match_same_arms(sf, src),
        "manual_swap" => lint_manual_swap(sf),
        "consecutive_assignment" => lint_consecutive_assignment(sf, src),
        "large_unreadable_literal" => lint_large_unreadable_literal(sf),
        "redundant_closure" => lint_redundant_closure(sf),
        "empty_if_body" => lint_empty_if_body(sf),
        "bool_to_int_match" => lint_bool_to_int_match(sf),
        "fn_returns_unit_explicit" => lint_fn_returns_unit_explicit(sf),
        "let_with_unit_type" => lint_let_with_unit_type(sf),
        "useless_default_only_match" => lint_useless_default_only_match(sf),
        "unnecessary_parens_in_condition" => lint_unnecessary_parens_in_condition(sf),
        "pattern_matching_unit" => lint_pattern_matching_unit(sf),
        "panic_without_message" => lint_panic_without_message(sf),
        "empty_loop" => lint_empty_loop(sf),
        "fill_loop" => lint_fill_loop(sf),
        "substring_byte_scan" => lint_substring_byte_scan(sf),
        "non_camel_case_types" => naming::lint_naming(sf, naming::Convention::Camel),
        "non_snake_case" => naming::lint_naming(sf, naming::Convention::Snake),
        "non_upper_case_globals" => naming::lint_naming(sf, naming::Convention::Upper),
        _ => Vec::new(),
    }
}

fn each_fn_body<'a>(sf: &'a SourceFile, mut visitor: impl FnMut(&'a Expr)) {
    each_fn_body_in(&sf.items, &mut visitor);
}

fn each_fn_body_in<'a>(items: &'a [Item], visitor: &mut impl FnMut(&'a Expr)) {
    for item in items {
        match &item.kind {
            ItemKind::Fn(decl) => {
                if let Some(body) = &decl.body {
                    visitor(body);
                }
            }
            ItemKind::Impl(decl) => {
                for item in &decl.items {
                    if let ImplItem::Fn(method) = item {
                        if let Some(body) = &method.body {
                            visitor(body);
                        }
                    }
                }
            }
            // Inline `mod name { ... }` bodies (e.g. `mod tests`)
            // carry functions too; skipping them hid their bodies from
            // every lint and false-positived unused_import on `use`
            // declarations referenced only inside the module.
            ItemKind::Mod(decl) => {
                if let ModBody::Inline(inner) = &decl.body {
                    each_fn_body_in(inner, visitor);
                }
            }
            _ => {}
        }
    }
}

pub(crate) fn walk_expr(expr: &Expr, visitor: &mut dyn FnMut(&Expr)) {
    visitor(expr);
    match &expr.kind {
        ExprKind::Block(block) => walk_block(block, visitor),
        ExprKind::Unsafe(block) => walk_block(block, visitor),
        ExprKind::Call { callee, args } => {
            walk_expr(callee, visitor);
            for a in args {
                walk_expr(a, visitor);
            }
        }
        ExprKind::MethodCall { receiver, args, .. } => {
            walk_expr(receiver, visitor);
            for a in args {
                walk_expr(a, visitor);
            }
        }
        ExprKind::FieldAccess { receiver, .. } => walk_expr(receiver, visitor),
        ExprKind::Index { base, index } => {
            walk_expr(base, visitor);
            walk_expr(index, visitor);
        }
        ExprKind::Unary { operand, .. } => walk_expr(operand, visitor),
        ExprKind::Binary { lhs, rhs, .. } => {
            walk_expr(lhs, visitor);
            walk_expr(rhs, visitor);
        }
        ExprKind::Assign { place, value, .. } => {
            walk_expr(place, visitor);
            walk_expr(value, visitor);
        }
        ExprKind::Cast { value, .. } => walk_expr(value, visitor),
        ExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            walk_expr(condition, visitor);
            walk_expr(then_branch, visitor);
            if let Some(e) = else_branch {
                walk_expr(e, visitor);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            walk_expr(scrutinee, visitor);
            for arm in arms {
                if let Some(guard) = arm.guard.as_ref() {
                    walk_expr(guard, visitor);
                }
                walk_expr(&arm.body, visitor);
            }
        }
        ExprKind::Loop { body, .. } => walk_expr(body, visitor),
        ExprKind::While {
            condition, body, ..
        } => {
            walk_expr(condition, visitor);
            walk_expr(body, visitor);
        }
        ExprKind::For { iter, body, .. } => {
            walk_expr(iter, visitor);
            walk_expr(body, visitor);
        }
        ExprKind::Closure { body, .. } => walk_expr(body, visitor),
        ExprKind::Return(Some(inner)) | ExprKind::Try(inner) => {
            walk_expr(inner, visitor);
        }
        ExprKind::Break { value: Some(v), .. } => walk_expr(v, visitor),
        ExprKind::Tuple(elems) | ExprKind::MapLiteral(elems) | ExprKind::SetLiteral(elems) => {
            for e in elems {
                walk_expr(e, visitor);
            }
        }
        ExprKind::Array(array) | ExprKind::FixedArray(array) => match array {
            gossamer_ast::ArrayExpr::List(elems) => {
                for e in elems {
                    walk_expr(e, visitor);
                }
            }
            gossamer_ast::ArrayExpr::Repeat { value, count } => {
                walk_expr(value, visitor);
                walk_expr(count, visitor);
            }
        },
        ExprKind::Struct { fields, base, .. } => {
            for field in fields {
                if let Some(value) = &field.value {
                    walk_expr(value, visitor);
                }
            }
            if let Some(b) = base {
                walk_expr(b, visitor);
            }
        }
        ExprKind::Range { start, end, .. } => {
            if let Some(s) = start {
                walk_expr(s, visitor);
            }
            if let Some(e) = end {
                walk_expr(e, visitor);
            }
        }
        ExprKind::Select(_) => {}
        ExprKind::Path(_)
        | ExprKind::Literal(_)
        | ExprKind::Return(None)
        | ExprKind::Break { value: None, .. }
        | ExprKind::Continue { .. }
        | ExprKind::Error => {}
    }
}

pub(crate) fn walk_block(block: &Block, visitor: &mut dyn FnMut(&Expr)) {
    for stmt in &block.stmts {
        walk_stmt_exprs(stmt, visitor);
    }
    if let Some(tail) = &block.tail {
        walk_expr(tail, visitor);
    }
}

fn walk_stmt_exprs(stmt: &Stmt, visitor: &mut dyn FnMut(&Expr)) {
    match &stmt.kind {
        StmtKind::Let {
            init: Some(init), ..
        } => walk_expr(init, visitor),
        StmtKind::Expr { expr, .. } | StmtKind::Defer(expr) => {
            walk_expr(expr, visitor);
        }
        StmtKind::Item(_) | StmtKind::Let { .. } => {}
    }
}

fn as_block(expr: &Expr) -> Option<&Block> {
    if let ExprKind::Block(block) = &expr.kind {
        Some(block)
    } else {
        None
    }
}

fn ident_name(pattern: &Pattern) -> Option<(&str, Span, Mutability)> {
    if let PatternKind::Ident {
        name, mutability, ..
    } = &pattern.kind
    {
        return Some((name.name.as_str(), pattern.span, *mutability));
    }
    None
}

fn last_path_seg(path: &PathExpr) -> Option<&str> {
    path.segments.last().map(|s| s.name.name.as_str())
}

// ---------------------------------------------------------------------
// Identifier-use tracker
// ---------------------------------------------------------------------

#[derive(Default)]
struct Uses {
    used: BTreeSet<String>,
}

impl Uses {
    fn collect(&mut self, sf: &SourceFile) {
        let mut scan = NameUseScan {
            used: &mut self.used,
        };
        gossamer_ast::visitor::Visitor::visit_source_file(&mut scan, sf);
        // The head of a multi-segment `use` path names an import another
        // `use` introduced, so that import is what makes this one reach
        // anything.
        for decl in &sf.uses {
            if let UseTarget::Module(path) = &decl.target
                && (path.segments.len() > 1 || decl.list.is_some())
                && let Some(head) = path.segments.first()
            {
                self.used.insert(head.name.clone());
            }
        }
    }

    fn contains(&self, name: &str) -> bool {
        self.used.contains(name)
    }
}

/// Collects every leading path segment a file mentions - expression
/// paths, type-position paths (annotations, signatures, fields), and
/// struct-literal shorthand names - so "is this name used" checks see
/// the same surface the resolver does.
struct NameUseScan<'a> {
    used: &'a mut BTreeSet<String>,
}

impl gossamer_ast::visitor::Visitor for NameUseScan<'_> {
    fn visit_path_expr(&mut self, path: &PathExpr) {
        if let Some(seg) = path.segments.first() {
            self.used.insert(seg.name.name.clone());
        }
        gossamer_ast::visitor::walk_path_expr(self, path);
    }

    fn visit_type_path(&mut self, path: &gossamer_ast::TypePath) {
        if let Some(seg) = path.segments.first() {
            self.used.insert(seg.name.name.clone());
        }
        gossamer_ast::visitor::walk_type_path(self, path);
    }

    fn visit_expr(&mut self, expr: &Expr) {
        if let ExprKind::Struct { fields, .. } = &expr.kind {
            for field in fields {
                if field.shorthand || field.value.is_none() {
                    self.used.insert(field.name.name.clone());
                }
            }
        }
        gossamer_ast::visitor::walk_expr(self, expr);
    }
}

// ---------------------------------------------------------------------
// Lints
// ---------------------------------------------------------------------

/// The `let` bindings of a function body's own statements that nothing in
/// the body names, each with whether it binds the handle of a `spawn`.
fn unused_let_bindings(block: &Block) -> Vec<(String, Span, bool)> {
    let mut bindings: Vec<(String, Span, bool)> = Vec::new();
    for stmt in &block.stmts {
        if let StmtKind::Let { pattern, init, .. } = &stmt.kind
            && let Some((name, span, _)) = ident_name(pattern)
            && !name.starts_with('_')
        {
            if init.as_ref().is_some_and(|init| is_lock_guard(init)) {
                continue;
            }
            let spawned = init.as_ref().is_some_and(|init| is_spawn_call(init));
            bindings.push((name.to_string(), span, spawned));
        }
    }
    let mut used: BTreeSet<String> = BTreeSet::new();
    {
        let mut scan = NameUseScan { used: &mut used };
        gossamer_ast::visitor::Visitor::visit_block(&mut scan, block);
    }
    bindings.retain(|(name, _, _)| !used.contains(name));
    bindings
}

/// Whether `expr` takes a lock whose guard a `let` binds: the binding holds
/// the lock to the end of its block, so it is in use without being named.
pub(crate) fn is_lock_guard(expr: &Expr) -> bool {
    matches!(
        &expr.kind,
        ExprKind::MethodCall { name, args, .. } if name.name == "lock" && args.is_empty()
    )
}

/// Whether `expr` is a call of `spawn`, which answers the task's join handle.
pub(crate) fn is_spawn_call(expr: &Expr) -> bool {
    matches!(
        &expr.kind,
        ExprKind::Call { callee, .. }
            if matches!(&callee.kind, ExprKind::Path(path) if last_path_seg(path) == Some("spawn"))
    )
}

fn lint_unused_variable(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        let Some(block) = as_block(body) else {
            return;
        };
        for (name, span, spawned) in unused_let_bindings(block) {
            if !spawned {
                out.push((
                    span,
                    format!("unused variable `{name}`"),
                    Some(format!("prefix with `_` to silence: `_{name}`")),
                ));
            }
        }
    });
    out
}

fn lint_unused_mut_variable(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        let Some(block) = as_block(body) else {
            return;
        };
        for stmt in &block.stmts {
            if let StmtKind::Let { pattern, .. } = &stmt.kind {
                if let Some((name, span, mutability)) = ident_name(pattern) {
                    if matches!(mutability, Mutability::Mutable)
                        && !name.starts_with('_')
                        && !block_reassigns(block, name)
                    {
                        out.push((
                            span,
                            format!("`{name}` is declared `mut` but never reassigned"),
                            Some("remove the `mut` keyword".to_string()),
                        ));
                    }
                }
            }
        }
    });
    out
}

/// `true` when `target` is assigned, borrowed mutably, or used as the
/// receiver of a method call anywhere in `block` - the one definition of
/// "this binding needs its `mut`", shared with the `--fix` rewriter so a
/// suggested edit can never remove a `mut` the lint would keep.
pub(crate) fn block_reassigns(block: &Block, target: &str) -> bool {
    let mut found = false;
    walk_block(block, &mut |expr| {
        if found {
            return;
        }
        // A method call on the binding (`xs.push(v)`,
        // `flags.parse(args)`) or a `&mut` borrow may mutate it;
        // counting them keeps the lint free of false positives on
        // receiver-mutating APIs.
        match &expr.kind {
            ExprKind::Assign { place, .. } if assign_writes_root(place, target) => {
                found = true;
            }
            ExprKind::MethodCall { receiver, .. } if place_root_is(receiver, target) => {
                found = true;
            }
            ExprKind::Unary {
                op: UnaryOp::RefMut,
                operand,
            } if place_root_is(operand, target) => found = true,
            _ => {}
        }
    });
    found
}

/// `true` when an assignment's left-hand side writes through `target`. A
/// tuple there is a destructuring target, so each element is its own place.
pub(crate) fn assign_writes_root(place: &Expr, target: &str) -> bool {
    match &place.kind {
        ExprKind::Tuple(elems) => elems.iter().any(|e| assign_writes_root(e, target)),
        _ => place_root_is(place, target),
    }
}

/// `true` when `expr` is a place rooted at `target`.
pub(crate) fn place_root_is(expr: &Expr, target: &str) -> bool {
    match &expr.kind {
        ExprKind::Path(path) => path.segments.first().is_some_and(|s| s.name.name == target),
        ExprKind::FieldAccess { receiver, .. } => place_root_is(receiver, target),
        ExprKind::Index { base, .. } => place_root_is(base, target),
        ExprKind::Unary {
            op: UnaryOp::Deref,
            operand,
        } => place_root_is(operand, target),
        // `field_of(x, name)` in a reflection loop names a field of `x`.
        ExprKind::Call { callee, args } if args.len() == 2 => {
            matches!(&callee.kind, ExprKind::Path(path)
                if path.segments.len() == 1 && path.segments[0].name.name == "field_of")
                && place_root_is(&args[0], target)
        }
        _ => false,
    }
}

/// The variant names of the enum `name` this file declares, at any module
/// depth.
fn enum_variants_named(items: &[Item], name: &str) -> Option<Vec<String>> {
    items.iter().find_map(|item| match &item.kind {
        ItemKind::Enum(decl) if decl.name.name == name => {
            Some(decl.variants.iter().map(|v| v.name.name.clone()).collect())
        }
        ItemKind::Mod(decl) => match &decl.body {
            gossamer_ast::ModBody::Inline(inner) => enum_variants_named(inner, name),
            gossamer_ast::ModBody::External => None,
        },
        _ => None,
    })
}

fn lint_unused_import(sf: &SourceFile) -> Vec<Finding> {
    let mut uses = Uses::default();
    uses.collect(sf);
    let mut out = Vec::new();
    for decl in &sf.uses {
        check_use(decl, sf, &uses, &mut out);
    }
    out
}

fn check_use(decl: &UseDecl, sf: &SourceFile, uses: &Uses, out: &mut Vec<Finding>) {
    // A glob binds the variants of the enum it names: it is unused when none
    // of them is named. An enum another file declares cannot be judged here.
    if decl.glob {
        let UseTarget::Module(path) = &decl.target else {
            return;
        };
        let Some(enum_name) = path.segments.last().map(|s| s.name.as_str()) else {
            return;
        };
        if let Some(variants) = enum_variants_named(&sf.items, enum_name)
            && !variants.iter().any(|variant| uses.contains(variant))
        {
            out.push((
                decl.span,
                format!("unused import `{enum_name}::*`"),
                Some("remove the `use` declaration".to_string()),
            ));
        }
        return;
    }
    if let Some(list) = &decl.list {
        for entry in list {
            check_entry(entry, decl, uses, out);
        }
        return;
    }
    let name = decl.alias.as_ref().map_or_else(
        || match &decl.target {
            UseTarget::Module(path) => path
                .segments
                .last()
                .map(|s| s.name.clone())
                .unwrap_or_default(),
            UseTarget::Project { module, id } => module
                .as_ref()
                .and_then(|p| p.segments.last().map(|s| s.name.clone()))
                // A bare `use "example.com/intcode"` binds the last path
                // segment of the project id, which is the name call sites
                // spell (`intcode::item`), not the whole id.
                .unwrap_or_else(|| project_id_binding(id)),
        },
        |a| a.name.clone(),
    );
    if !name.is_empty() && !uses.contains(&name) {
        out.push((
            decl.span,
            format!("unused import `{name}`"),
            Some("remove the `use` declaration".to_string()),
        ));
    }
}

/// Name a bare project import binds: the last `/`-separated segment of the
/// project id, matching how call sites spell it.
fn project_id_binding(id: &str) -> String {
    id.rsplit('/').next().unwrap_or(id).to_string()
}

fn check_entry(entry: &UseListEntry, decl: &UseDecl, uses: &Uses, out: &mut Vec<Finding>) {
    // `{self, ..}` binds the module the path names, under its last segment.
    let name = match (&entry.alias, entry.name.name.as_str(), &decl.target) {
        (Some(alias), _, _) => alias.name.clone(),
        (None, "self", UseTarget::Module(path)) => path
            .segments
            .last()
            .map(|s| s.name.clone())
            .unwrap_or_default(),
        (None, name, _) => name.to_string(),
    };
    if !uses.contains(&name) {
        out.push((
            decl.span,
            format!("unused import `{name}`"),
            Some("remove it from the `use` list".to_string()),
        ));
    }
}

fn lint_needless_return(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        let Some(block) = as_block(body) else {
            return;
        };
        if let Some(tail) = &block.tail {
            if matches!(&tail.kind, ExprKind::Return(_)) {
                out.push((
                    tail.span,
                    "needless `return` at end of block".to_string(),
                    Some("drop the `return` and let the tail expression return".to_string()),
                ));
            }
        } else if let Some(last) = block.stmts.last() {
            if let StmtKind::Expr {
                expr,
                has_semi: false,
            } = &last.kind
            {
                if matches!(&expr.kind, ExprKind::Return(_)) {
                    out.push((
                        last.span,
                        "needless `return` at end of block".to_string(),
                        Some("drop the `return` and let the tail expression return".to_string()),
                    ));
                }
            }
        }
    });
    out
}

fn lint_needless_bool(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            if let ExprKind::If {
                then_branch,
                else_branch: Some(else_branch),
                ..
            } = &expr.kind
            {
                if is_bool_block(then_branch, true) && is_bool_block(else_branch, false) {
                    out.push((
                        expr.span,
                        "needless `if` returning a bool literal".to_string(),
                        Some("replace with the condition itself".to_string()),
                    ));
                } else if is_bool_block(then_branch, false) && is_bool_block(else_branch, true) {
                    out.push((
                        expr.span,
                        "needless `if` returning a bool literal".to_string(),
                        Some("replace with `!condition`".to_string()),
                    ));
                }
            }
        });
    });
    out
}

fn is_bool_block(expr: &Expr, target: bool) -> bool {
    if let ExprKind::Block(block) = &expr.kind {
        if block.stmts.is_empty() {
            if let Some(tail) = &block.tail {
                return is_bool_literal(tail, target);
            }
        }
    }
    is_bool_literal(expr, target)
}

fn is_bool_literal(expr: &Expr, target: bool) -> bool {
    matches!(
        &expr.kind,
        ExprKind::Literal(Literal::Bool(b)) if *b == target
    )
}

fn lint_bool_cmp(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            if let ExprKind::Binary { op, lhs, rhs } = &expr.kind {
                if matches!(op, BinaryOp::Eq | BinaryOp::Ne)
                    && (is_any_bool_lit(lhs) || is_any_bool_lit(rhs))
                {
                    out.push((
                        expr.span,
                        "comparing to a bool literal is noisy".to_string(),
                        Some(
                            "drop the comparison and use the value (or `!value`) directly"
                                .to_string(),
                        ),
                    ));
                }
            }
        });
    });
    out
}

fn is_any_bool_lit(expr: &Expr) -> bool {
    matches!(&expr.kind, ExprKind::Literal(Literal::Bool(_)))
}

fn lint_single_match(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            // `match x { P => body, _ => () }` is an `if let` spelled long. A
            // lone arm is exhaustive on its own and has no `else` to drop; a
            // synthesized `_` arm is the failure edge of a let-chain the user
            // already wrote as `if let`.
            if let ExprKind::Match { arms, .. } = &expr.kind
                && let [first, rest] = arms.as_slice()
                && first.guard.is_none()
                && rest.guard.is_none()
                && matches!(rest.pattern.kind, PatternKind::Wildcard)
                && does_nothing(&rest.body)
            {
                out.push((
                    expr.span,
                    "`match` with one arm and a `_` arm that does nothing is clearer as `if let`"
                        .to_string(),
                    Some("rewrite as `if let PATTERN = ...`".to_string()),
                ));
            }
        });
    });
    out
}

/// Whether `body` is `()` or an empty block the user wrote.
fn does_nothing(body: &Expr) -> bool {
    match &body.kind {
        ExprKind::Literal(Literal::Unit) => true,
        ExprKind::Tuple(items) => items.is_empty(),
        ExprKind::Block(block) => {
            !block.synthetic && block.stmts.is_empty() && block.tail.is_none()
        }
        _ => false,
    }
}

/// `let` bindings in a block nested inside another that hide a `let mut`
/// of an enclosing block: the inner `let` declares a new binding where an
/// assignment to the outer one was meant, and the outer keeps its value.
struct NestedShadows<'a> {
    scopes: Vec<Vec<(String, Mutability)>>,
    out: &'a mut Vec<Finding>,
}

impl gossamer_ast::visitor::Visitor for NestedShadows<'_> {
    fn visit_block(&mut self, block: &Block) {
        self.scopes.push(Vec::new());
        gossamer_ast::visitor::walk_block(self, block);
        self.scopes.pop();
    }

    fn visit_stmt(&mut self, stmt: &Stmt) {
        gossamer_ast::visitor::walk_stmt(self, stmt);
        if let StmtKind::Let { pattern, init, .. } = &stmt.kind
            && let Some((name, span, mutability)) = ident_name(pattern)
        {
            let rebind = init.as_ref().is_some_and(|init| derives_from(init, name));
            let enclosing = self.scopes.len().saturating_sub(1);
            let hides_mutable = self.scopes[..enclosing].iter().any(|scope| {
                scope
                    .iter()
                    .any(|(outer, m)| outer == name && matches!(m, Mutability::Mutable))
            });
            if hides_mutable && !rebind && !name.starts_with('_') {
                self.out.push((
                    span,
                    format!(
                        "`{name}` declares a new binding in this block, hiding the mutable `{name}` outside it, which keeps its value"
                    ),
                    Some(format!(
                        "assign the outer binding with `{name} = ..`, or give this one another name"
                    )),
                ));
            }
            if let Some(scope) = self.scopes.last_mut() {
                scope.push((name.to_string(), mutability));
            }
        }
    }
}

/// Whether a `let NAME = init` builds the new binding from the old one:
/// `init` reads `NAME`, or the weak reference a `[weak NAME]` capture list
/// keeps of it, which the parser names `__weak_NAME`.
fn derives_from(init: &Expr, name: &str) -> bool {
    expr_mentions_name(init, name) || expr_mentions_name(init, &format!("__weak_{name}"))
}

fn lint_shadowed_binding(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        let mut nested = NestedShadows {
            scopes: Vec::new(),
            out: &mut out,
        };
        gossamer_ast::visitor::Visitor::visit_expr(&mut nested, body);
    });
    each_fn_body(sf, |body| {
        let Some(block) = as_block(body) else {
            return;
        };
        let mut seen: BTreeMap<String, Span> = BTreeMap::new();
        for stmt in &block.stmts {
            if let StmtKind::Let { pattern, init, .. } = &stmt.kind {
                if let Some((name, span, _)) = ident_name(pattern) {
                    // `let s = f(s)` derives the new binding from the old
                    // one, so the shadow is the point of the statement.
                    let rebind = init.as_ref().is_some_and(|init| derives_from(init, name));
                    if seen.contains_key(name) {
                        if !rebind {
                            out.push((
                                span,
                                format!("`{name}` shadows a prior binding"),
                                Some("rename to clarify which binding is in use".to_string()),
                            ));
                        }
                    } else {
                        seen.insert(name.to_string(), span);
                    }
                }
            }
        }
    });
    out
}

fn lint_unchecked_result(sf: &SourceFile, src: &str) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        let Some(block) = as_block(body) else {
            return;
        };
        for stmt in &block.stmts {
            if let StmtKind::Let {
                pattern,
                init: Some(init),
                ..
            } = &stmt.kind
            {
                if matches!(&pattern.kind, PatternKind::Wildcard) && returns_result(init) {
                    out.push((
                        stmt.span,
                        format!(
                            "`Result` of `{}` discarded with `let _`",
                            quoted_expr(init, src)
                        ),
                        Some("handle the `Err` explicitly or propagate with `?`".to_string()),
                    ));
                }
            }
        }
    });
    out
}

fn returns_result(expr: &Expr) -> bool {
    if let ExprKind::Call { callee, .. } = &expr.kind {
        if let ExprKind::Path(path) = &callee.kind {
            if let Some(name) = last_path_seg(path) {
                return matches!(name, "Ok" | "Err");
            }
        }
    }
    false
}

fn lint_empty_block(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        // An empty function body, an empty match arm, and an empty `while`
        // body each spell "do nothing here" on purpose: a platform's no-op
        // stub, the `_ => {}` of a match that handles only some variants, a
        // drain loop whose condition does the work (`while it.step() {}`).
        let mut deliberate = vec![body.span];
        walk_expr(body, &mut |expr| {
            if let ExprKind::While { body, .. } = &expr.kind {
                deliberate.push(body.span);
            }
            if let ExprKind::Match { arms, .. } = &expr.kind {
                // An `if let`'s failure arm is desugared with its pattern on
                // the `else` body's own span; only an arm whose pattern was
                // written apart from its body is a match the user spelled.
                deliberate.extend(
                    arms.iter()
                        .filter(|arm| arm.pattern.span != arm.body.span)
                        .map(|arm| arm.body.span),
                );
            }
        });
        walk_expr(body, &mut |expr| {
            if let ExprKind::Block(block) = &expr.kind {
                // Parser-synthesized blocks (the implicit empty else
                // arm of an else-less `if let`) have no source
                // spelling - never the user's mistake.
                if !block.synthetic
                    && block.stmts.is_empty()
                    && block.tail.is_none()
                    && !deliberate.contains(&expr.span)
                {
                    out.push((
                        expr.span,
                        "empty block is almost always a mistake".to_string(),
                        Some("remove the block or add an explicit `()` tail".to_string()),
                    ));
                }
            }
        });
    });
    out
}

fn lint_panic_in_main(sf: &SourceFile, src: &str) -> Vec<Finding> {
    let mut out = Vec::new();
    for item in &sf.items {
        if let ItemKind::Fn(decl) = &item.kind {
            if decl.name.name != "main" {
                continue;
            }
            if let Some(body) = &decl.body {
                // A closure body is not main's frame: a panic in one that
                // is `spawn`ed or `go`ne is goroutine-scoped, ends only
                // that goroutine, and reaches the program through its join
                // handle or its cohort. Only a panic main itself runs is
                // the abort this lint is about.
                let closure_spans = closure_body_spans(body);
                let inside_closure = |span: Span| {
                    closure_spans
                        .iter()
                        .any(|range| span.start >= range.0 && span.end <= range.1)
                };
                walk_expr(body, &mut |expr| {
                    if inside_closure(expr.span) {
                        return;
                    }
                    if let ExprKind::Call { callee, .. } = &expr.kind {
                        if let ExprKind::Path(path) = &callee.kind {
                            if last_path_seg(path) == Some("panic") {
                                out.push((
                                    expr.span,
                                    format!(
                                        "`{}` inside `main` aborts without a clean exit code",
                                        quoted_expr(expr, src)
                                    ),
                                    Some(
                                        "return a `Result` or use `std::process::exit`".to_string(),
                                    ),
                                ));
                            }
                        }
                    }
                });
            }
        }
    }
    out
}

/// Flags `.unwrap()` calls because the syntax-only lint pass cannot prove
/// that an `Option` is `Some` or a `Result` is `Ok` at the call site.
fn lint_unwrap_used(sf: &SourceFile, src: &str) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            if let ExprKind::MethodCall { name, args, .. } = &expr.kind
                && name.name == "unwrap"
                && args.is_empty()
            {
                out.push((
                    expr.span,
                    format!(
                        "`{}` can panic when the value is `None` or `Err`",
                        quoted_expr(expr, src)
                    ),
                    Some(
                        "handle the missing value or error with `match`, `if let`, or `?`; \
                         use `.unwrap_or(..)` for a fallback, or `.expect(\"reason\")` for an intentional panic"
                            .to_string(),
                    ),
                ));
            }
        });
    });
    out
}

/// `expr` as a message quotes it: its source spelling, shortened from the
/// front when long, so two findings on one line kind tell their sites apart.
/// `expr` as the source spells it, on one line and cut to its last 60
/// characters. The parser lowers some forms (an f-string becomes internal
/// calls), so the source text, not a reprint of the tree, is what the user
/// recognises; a span outside `src` falls back to the reprint.
pub(crate) fn quoted_expr(expr: &Expr, src: &str) -> String {
    const LONGEST: usize = 60;
    let written = src.get(expr.span.start as usize..expr.span.end as usize);
    let text = match written {
        Some(text) if !text.trim().is_empty() => text.to_string(),
        _ => {
            let mut printer = gossamer_ast::Printer::new();
            printer.print_expr(expr);
            printer.finish()
        }
    };
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= LONGEST {
        return text;
    }
    let tail: String = chars[chars.len() - (LONGEST - 2)..].iter().collect();
    format!("..{tail}")
}

/// Byte ranges of every closure body inside `expr`.
fn closure_body_spans(expr: &Expr) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    walk_expr(expr, &mut |e| {
        if let ExprKind::Closure { body, .. } = &e.kind {
            out.push((body.span.start, body.span.end));
        }
    });
    out
}

fn lint_redundant_clone(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            if let ExprKind::MethodCall {
                name,
                receiver,
                args,
                ..
            } = &expr.kind
            {
                if name.name == "clone"
                    && args.is_empty()
                    && matches!(&receiver.kind, ExprKind::Literal(_))
                {
                    out.push((
                        expr.span,
                        "`.clone()` on a literal is redundant".to_string(),
                        Some("drop the `.clone()`".to_string()),
                    ));
                }
            }
        });
    });
    out
}

fn lint_double_negation(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            if let ExprKind::Unary {
                op: UnaryOp::Not,
                operand,
            } = &expr.kind
            {
                if matches!(
                    &operand.kind,
                    ExprKind::Unary {
                        op: UnaryOp::Not,
                        ..
                    }
                ) {
                    out.push((
                        expr.span,
                        "`!!x` is the same as `x` when `x: bool`".to_string(),
                        Some("drop the double negation".to_string()),
                    ));
                }
            }
        });
    });
    out
}

fn lint_self_assignment(sf: &SourceFile, src: &str) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            if let ExprKind::Assign {
                op: AssignOp::Assign,
                place,
                value,
            } = &expr.kind
            {
                if path_eq(place, value) {
                    out.push((
                        expr.span,
                        format!(
                            "assigning `{}` to itself is a no-op",
                            quoted_expr(place, src)
                        ),
                        Some("remove the statement".to_string()),
                    ));
                }
            }
        });
    });
    out
}

/// An expression statement that computes a value and does nothing with it.
///
/// A newline followed by `-`, `*` or `&` starts a new statement, so a
/// continuation the writer meant as part of the line above becomes a
/// stand-alone expression whose value nothing reads.
fn lint_no_effect_statement(sf: &SourceFile, src: &str) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let (ExprKind::Block(block) | ExprKind::Unsafe(block)) = &expr.kind else {
                return;
            };
            for stmt in &block.stmts {
                let StmtKind::Expr { expr, .. } = &stmt.kind else {
                    continue;
                };
                if is_comparison(expr) {
                    // The type checker refuses a comparison statement (GT0136).
                    continue;
                }
                if computes_without_effect(expr) {
                    out.push((
                        expr.span,
                        format!("the value of `{}` is not used", quoted_expr(expr, src)),
                        Some("bind it, or join it to the line above".to_string()),
                    ));
                }
            }
        });
    });
    out
}

fn is_comparison(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Binary {
            op:
                BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge,
            ..
        } => true,
        ExprKind::Binary {
            op: BinaryOp::And | BinaryOp::Or,
            lhs,
            rhs,
        } => is_comparison(lhs) && is_comparison(rhs),
        _ => false,
    }
}

fn declared_fn_names(items: &[Item]) -> BTreeSet<&str> {
    let mut names = BTreeSet::new();
    collect_fn_names(items, &mut names);
    names
}

fn collect_fn_names<'a>(items: &'a [Item], names: &mut BTreeSet<&'a str>) {
    for item in items {
        match &item.kind {
            ItemKind::Fn(decl) => {
                names.insert(decl.name.name.as_str());
            }
            ItemKind::Impl(decl) => {
                for item in &decl.items {
                    if let ImplItem::Fn(method) = item {
                        names.insert(method.name.name.as_str());
                    }
                }
            }
            ItemKind::Trait(decl) => {
                for item in &decl.items {
                    if let TraitItem::Fn(method) = item {
                        names.insert(method.name.name.as_str());
                    }
                }
            }
            ItemKind::Mod(decl) => {
                if let ModBody::Inline(inner) = &decl.body {
                    collect_fn_names(inner, names);
                }
            }
            _ => {}
        }
    }
}

/// Whether an expression only computes: no call, no assignment, no control
/// flow, so evaluating it for effect does nothing.
fn computes_without_effect(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Path(_) | ExprKind::Literal(_) => true,
        ExprKind::Unary { operand, .. } => computes_without_effect(operand),
        ExprKind::Binary { lhs, rhs, .. } => {
            computes_without_effect(lhs) && computes_without_effect(rhs)
        }
        ExprKind::FieldAccess { receiver, .. } => computes_without_effect(receiver),
        ExprKind::Index { base, index } => {
            computes_without_effect(base) && computes_without_effect(index)
        }
        ExprKind::Cast { value, .. } => computes_without_effect(value),
        _ => false,
    }
}

fn path_eq(a: &Expr, b: &Expr) -> bool {
    match (&a.kind, &b.kind) {
        (ExprKind::Path(p), ExprKind::Path(q)) => {
            p.segments.len() == q.segments.len()
                && p.segments
                    .iter()
                    .zip(&q.segments)
                    .all(|(x, y)| x.name.name == y.name.name)
        }
        _ => false,
    }
}

/// The i64-only re-bind container modules, which duplicate a general
/// container type at a narrower element type.
const I64_ONLY_CONTAINERS: &[(&str, &str)] = &[
    ("queue", "Queue"),
    ("stack", "Stack"),
    ("deque", "Deque"),
    ("heap", "MinHeap"),
    ("ordered_set", "BTreeSet"),
    ("ordered_map", "BTreeMap"),
    ("ordered_vec", "Vec"),
];

/// Importing an i64-only container module where a general container
/// type says the same thing over any element.
///
/// Deliberately not auto-fixable. The two families differ in more than
/// spelling: the re-bind modules return a new container from every
/// mutator, and `peek` answers `0` on an empty container where the type
/// answers `None`. A mechanical rewrite would keep type-checking and
/// quietly change what an empty container means.
fn lint_i64_only_container_family(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    for decl in &sf.uses {
        let UseTarget::Module(path) = &decl.target else {
            continue;
        };
        let names: Vec<&str> = path.segments.iter().map(|s| s.name.as_str()).collect();
        // The module may be named by the path itself, or by a brace-list
        // leaf: `use std::collections::{queue, stack}`.
        let leaves: Vec<&str> = match &decl.list {
            Some(list) => list.iter().map(|entry| entry.name.name.as_str()).collect(),
            None => names.last().copied().into_iter().collect(),
        };
        let prefix_is_collections = names.starts_with(&["std", "collections"]);
        if !prefix_is_collections {
            continue;
        }
        for leaf in leaves {
            let text = format!("std::collections::{leaf}");
            if let Some((_, canonical)) = I64_ONLY_CONTAINERS.iter().find(|(m, _)| *m == leaf) {
                out.push((
                    decl.span,
                    format!("`{text}` holds `i64` only and re-binds on every mutation"),
                    Some(format!(
                        "`{canonical}` holds any element type and mutates in place; \
                         note `peek` answers `None` on empty where this module answers `0`"
                    )),
                ));
            }
        }
    }
    out
}

fn lint_todo_macro(sf: &SourceFile, src: &str) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            // `todo(..)` and `unimplemented(..)` expand where they are
            // written, so what reaches here is the panic they stand for,
            // carrying the span of the call the author wrote.
            let ExprKind::Call { callee, .. } = &expr.kind else {
                return;
            };
            let ExprKind::Path(path) = &callee.kind else {
                return;
            };
            if last_path_seg(path) != Some("panic") {
                return;
            }
            let Some(text) = src.get(expr.span.start as usize..expr.span.end as usize) else {
                return;
            };
            for name in ["todo", "unimplemented"] {
                if text.starts_with(name) && text[name.len()..].trim_start().starts_with('(') {
                    out.push((
                        expr.span,
                        format!("`{name}(...)` is a placeholder, not a shippable expression"),
                        Some("implement the branch before merging".to_string()),
                    ));
                }
            }
        });
    });
    out
}

// ---------------------------------------------------------------------
// Batch 2 lints.
// ---------------------------------------------------------------------

fn lint_bool_literal_in_condition(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let check = |cond: &Expr, kw: &'static str, out: &mut Vec<Finding>| {
                if let ExprKind::Literal(Literal::Bool(b)) = &cond.kind {
                    out.push((
                        cond.span,
                        format!("{kw} condition is the literal `{b}`"),
                        Some(format!("drop the `{kw}` or replace with a real predicate")),
                    ));
                }
            };
            if let ExprKind::If { condition, .. } = &expr.kind {
                check(condition, "if", &mut out);
            }
            if let ExprKind::While { condition, .. } = &expr.kind {
                check(condition, "while", &mut out);
            }
        });
    });
    out
}

/// Whether a `let` is the parser's lowering of `let PAT = e else { .. }`: its
/// initializer is the generated `match`, which carries the written pattern's
/// span, while a written initializer always lies apart from its pattern.
fn is_let_else_desugar(pattern: &Pattern, init: &Expr) -> bool {
    matches!(init.kind, ExprKind::Match { .. }) && init.span == pattern.span
}

fn lint_let_and_return(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let ExprKind::Block(block) = &expr.kind else {
                return;
            };
            let Some(tail) = block.tail.as_deref() else {
                return;
            };
            let ExprKind::Path(path) = &tail.kind else {
                return;
            };
            let Some(last) = block.stmts.last() else {
                return;
            };
            let StmtKind::Let { pattern, init, .. } = &last.kind else {
                return;
            };
            if init
                .as_deref()
                .is_some_and(|init| is_let_else_desugar(pattern, init))
            {
                return;
            }
            let PatternKind::Ident { name, .. } = &pattern.kind else {
                return;
            };
            if path.segments.len() == 1
                && path
                    .segments
                    .first()
                    .is_some_and(|s| s.name.name == name.name)
            {
                out.push((
                    last.span,
                    format!(
                        "`let {0} = ...; {0}` can be collapsed to the expression",
                        name.name
                    ),
                    Some("return the value directly instead of binding it first".to_string()),
                ));
            }
        });
    });
    out
}

fn lint_collapsible_if(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let ExprKind::If {
                then_branch,
                else_branch: None,
                ..
            } = &expr.kind
            else {
                return;
            };
            let ExprKind::Block(block) = &then_branch.kind else {
                return;
            };
            if !block.stmts.is_empty() {
                return;
            }
            let Some(inner) = block.tail.as_deref() else {
                return;
            };
            if let ExprKind::If {
                else_branch: None, ..
            } = &inner.kind
            {
                out.push((
                    expr.span,
                    "collapsible `if` - the outer and inner branches can be combined with `&&`"
                        .to_string(),
                    Some("rewrite as `if outer && inner { ... }`".to_string()),
                ));
            }
        });
    });
    out
}

fn lint_if_same_then_else(sf: &SourceFile, src: &str) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let ExprKind::If {
                then_branch,
                else_branch: Some(else_branch),
                ..
            } = &expr.kind
            else {
                return;
            };
            if spans_equal_text(src, then_branch.span, else_branch.span) {
                out.push((
                    expr.span,
                    "both branches of the `if` have identical bodies".to_string(),
                    Some("drop the `if` and keep the body once".to_string()),
                ));
            }
        });
    });
    out
}

fn spans_equal_text(src: &str, a: Span, b: Span) -> bool {
    let text = |s: Span| src.get(s.start as usize..s.end as usize);
    matches!((text(a), text(b)), (Some(x), Some(y)) if x == y)
}

fn lint_needless_else_after_return(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let ExprKind::If {
                then_branch,
                else_branch: Some(else_branch),
                ..
            } = &expr.kind
            else {
                return;
            };
            // A let-chain's failure edges carry a synthesized `else` when none
            // was written, which has nothing to un-nest.
            let synthetic = matches!(&else_branch.kind, ExprKind::Block(block) if block.synthetic);
            if !synthetic && block_ends_in_return(then_branch) {
                out.push((
                    else_branch.span,
                    "needless `else` after a returning `if`".to_string(),
                    Some(
                        "un-nest the else body - the fallthrough is already unreachable"
                            .to_string(),
                    ),
                ));
            }
        });
    });
    out
}

fn block_ends_in_return(branch: &Expr) -> bool {
    let ExprKind::Block(block) = &branch.kind else {
        return matches!(&branch.kind, ExprKind::Return(_));
    };
    if let Some(tail) = &block.tail {
        if matches!(&tail.kind, ExprKind::Return(_)) {
            return true;
        }
    }
    if let Some(last) = block.stmts.last() {
        if let StmtKind::Expr { expr, .. } = &last.kind {
            if matches!(&expr.kind, ExprKind::Return(_)) {
                return true;
            }
        }
    }
    false
}

fn lint_self_compare(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let ExprKind::Binary { op, lhs, rhs } = &expr.kind else {
                return;
            };
            if !matches!(
                op,
                BinaryOp::Eq
                    | BinaryOp::Ne
                    | BinaryOp::Lt
                    | BinaryOp::Le
                    | BinaryOp::Gt
                    | BinaryOp::Ge
            ) {
                return;
            }
            let (ExprKind::Path(lhs_path), ExprKind::Path(rhs_path)) = (&lhs.kind, &rhs.kind)
            else {
                return;
            };
            if path_text(lhs_path) == path_text(rhs_path) {
                out.push((
                    expr.span,
                    format!(
                        "comparing `{}` to itself - the result is a constant",
                        path_text(lhs_path)
                    ),
                    Some(
                        "use the constant `true` / `false` directly if that is what you meant"
                            .to_string(),
                    ),
                ));
            }
        });
    });
    out
}

/// True when `expr` (or any subexpression) reads the bare binding `name`.
fn expr_mentions_name(expr: &Expr, name: &str) -> bool {
    let mut found = false;
    walk_expr(expr, &mut |e| {
        if let ExprKind::Path(path) = &e.kind
            && path.segments.len() == 1
            && path.segments.first().is_some_and(|s| s.name.name == name)
        {
            found = true;
        }
    });
    found
}

fn path_text(path: &PathExpr) -> String {
    path.segments
        .iter()
        .map(|s| s.name.name.clone())
        .collect::<Vec<_>>()
        .join("::")
}

fn lint_identity_op(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let ExprKind::Binary { op, lhs, rhs } = &expr.kind else {
                return;
            };
            let lhs_zero = is_int_literal(lhs, 0);
            let rhs_zero = is_int_literal(rhs, 0);
            let lhs_one = is_int_literal(lhs, 1);
            let rhs_one = is_int_literal(rhs, 1);
            let hit = match op {
                BinaryOp::Add | BinaryOp::Sub | BinaryOp::WrappingAdd | BinaryOp::WrappingSub => {
                    rhs_zero || (matches!(op, BinaryOp::Add | BinaryOp::WrappingAdd) && lhs_zero)
                }
                BinaryOp::Mul | BinaryOp::Div | BinaryOp::WrappingMul => {
                    rhs_one || (matches!(op, BinaryOp::Mul | BinaryOp::WrappingMul) && lhs_one)
                }
                _ => false,
            };
            if hit {
                out.push((
                    expr.span,
                    "arithmetic identity - the result is the other operand".to_string(),
                    Some("drop the redundant operation".to_string()),
                ));
            }
        });
    });
    out
}

/// The integer type suffixes a literal may carry.
const INT_SUFFIXES: &[&str] = &[
    "i128", "u128", "isize", "usize", "i64", "u64", "i32", "u32", "i16", "u16", "i8", "u8",
];

fn is_int_literal(expr: &Expr, target: i128) -> bool {
    let ExprKind::Literal(Literal::Int(src)) = &expr.kind else {
        return false;
    };
    // Only a type suffix is stripped: a hex literal's own digits are letters.
    let stripped = INT_SUFFIXES
        .iter()
        .find_map(|suffix| src.strip_suffix(suffix))
        .unwrap_or(src);
    let clean: String = stripped.chars().filter(|c| *c != '_').collect();
    if let Ok(n) = clean.parse::<i128>() {
        return n == target;
    }
    if let Some(hex) = clean
        .strip_prefix("0x")
        .or_else(|| clean.strip_prefix("0X"))
    {
        return i128::from_str_radix(hex, 16).ok() == Some(target);
    }
    if let Some(oct) = clean
        .strip_prefix("0o")
        .or_else(|| clean.strip_prefix("0O"))
    {
        return i128::from_str_radix(oct, 8).ok() == Some(target);
    }
    if let Some(bin) = clean
        .strip_prefix("0b")
        .or_else(|| clean.strip_prefix("0B"))
    {
        return i128::from_str_radix(bin, 2).ok() == Some(target);
    }
    false
}

fn lint_unit_let(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        let Some(block) = as_block_ref(body) else {
            return;
        };
        for stmt in &block.stmts {
            let StmtKind::Let {
                init: Some(init), ..
            } = &stmt.kind
            else {
                continue;
            };
            if let ExprKind::Tuple(elems) = &init.kind {
                if elems.is_empty() {
                    out.push((
                        stmt.span,
                        "binding the unit value `()` - probably not intended".to_string(),
                        Some("drop the `let` and keep the expression".to_string()),
                    ));
                }
            }
        }
    });
    out
}

fn as_block_ref(expr: &Expr) -> Option<&Block> {
    if let ExprKind::Block(b) = &expr.kind {
        Some(b)
    } else {
        None
    }
}

/// Whether `arms` are those of a let-chain's shared-`else` dispatch:
/// `Some(value) => value` and then `None => <the written else>`.
fn is_chain_dispatch(arms: &[gossamer_ast::MatchArm]) -> bool {
    let [some, _none] = arms else {
        return false;
    };
    let PatternKind::TupleStruct { elems, .. } = &some.pattern.kind else {
        return false;
    };
    matches!(
        elems.as_slice(),
        [gossamer_ast::Pattern { kind: PatternKind::Ident { name, .. }, .. }]
            if name.name == gossamer_parse::CHAIN_VALUE
    )
}

fn lint_empty_else(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let else_branch = match &expr.kind {
                ExprKind::If {
                    else_branch: Some(else_branch),
                    ..
                } => else_branch,
                // A let-chain that can fail at more than one clause runs its
                // written `else` once, from the `None` arm of the match its
                // clauses answer into.
                ExprKind::Match { arms, .. } if is_chain_dispatch(arms) => &arms[1].body,
                _ => return,
            };
            // A let-chain's failure edges carry a synthesized `else` when
            // none was written, so only a spelled one is the user's.
            if let ExprKind::Block(block) = &else_branch.kind {
                if !block.synthetic && block.stmts.is_empty() && block.tail.is_none() {
                    out.push((
                        else_branch.span,
                        "empty `else` block".to_string(),
                        Some("drop the `else` - an `if` without it is fine".to_string()),
                    ));
                }
            }
        });
    });
    out
}

fn lint_match_bool(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let ExprKind::Match { arms, .. } = &expr.kind else {
                return;
            };
            if arms.len() != 2 {
                return;
            }
            let mut saw_true = false;
            let mut saw_false = false;
            for arm in arms {
                if let PatternKind::Literal(Literal::Bool(b)) = &arm.pattern.kind {
                    if *b {
                        saw_true = true;
                    } else {
                        saw_false = true;
                    }
                }
            }
            if saw_true && saw_false {
                out.push((
                    expr.span,
                    "`match` on a boolean is an `if` in disguise".to_string(),
                    Some("rewrite as `if cond { .. } else { .. }`".to_string()),
                ));
            }
        });
    });
    out
}

fn lint_needless_parens(sf: &SourceFile, src: &str) -> Vec<Finding> {
    let mut out = Vec::new();
    for stmt in &sf.top_level_stmts {
        walk_stmt_exprs(stmt, &mut |expr| {
            check_needless_parens_expr(expr, src, &mut out);
        });
    }
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            check_needless_parens_expr(expr, src, &mut out);
        });
    });
    out
}

fn check_needless_parens_expr(expr: &Expr, src: &str, out: &mut Vec<Finding>) {
    if let ExprKind::Tuple(elems) = &expr.kind
        && elems.len() == 1
    {
        out.push((
            expr.span,
            "`(x,)` is a one-tuple; `(x)` without the comma is a needless pair of parens"
                .to_string(),
            Some("drop the parens or add a trailing comma if you meant a one-tuple".to_string()),
        ));
    }
    if let ExprKind::Closure { params, .. } = &expr.kind {
        for param in params {
            let pattern = &param.pattern;
            if closure_param_has_needless_parens(pattern, src) {
                out.push((
                    pattern.span,
                    "unnecessary parentheses around closure parameter".to_string(),
                    Some("remove the parentheses around this parameter".to_string()),
                ));
            }
        }
    }
}

fn closure_param_has_needless_parens(pattern: &Pattern, src: &str) -> bool {
    matches!(
        pattern.kind,
        PatternKind::Ident { .. } | PatternKind::Wildcard | PatternKind::Ref { .. }
    ) && src
        .get(pattern.span.start as usize..pattern.span.end as usize)
        .is_some_and(|text| {
            let text = text.trim();
            text.starts_with('(') && text.ends_with(')')
        })
}

fn lint_manual_not_equal(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let ExprKind::Unary {
                op: UnaryOp::Not,
                operand,
            } = &expr.kind
            else {
                return;
            };
            let ExprKind::Binary {
                op: BinaryOp::Eq, ..
            } = &operand.kind
            else {
                return;
            };
            out.push((
                expr.span,
                "`!(a == b)` is just `a != b`".to_string(),
                Some("replace `!(... == ...)` with `... != ...`".to_string()),
            ));
        });
    });
    out
}

fn lint_nested_ternary_if(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        // A chain is reported once, at the `if` that opens it, so the
        // `else if` links inside it are not chains of their own.
        let mut continuations = BTreeSet::new();
        walk_expr(body, &mut |expr| {
            if let ExprKind::If {
                else_branch: Some(else_branch),
                ..
            } = &expr.kind
                && let Some(next) = else_if_of(else_branch)
            {
                continuations.insert(next.id.as_u32());
            }
        });
        walk_expr(body, &mut |expr| {
            if continuations.contains(&expr.id.as_u32()) {
                return;
            }
            let Some(conditions) = if_chain_with_final_else(expr) else {
                return;
            };
            if conditions.len() < 3 || !tests_one_discriminant(&conditions) {
                return;
            }
            out.push((
                expr.span,
                "deeply nested `if/else if` chain reads better as `match`".to_string(),
                Some("convert to `match` on the discriminant".to_string()),
            ));
        });
    });
    out
}

/// The `if` an else branch continues the chain with. `else { if .. }` is
/// written as a block holding one tail `if`, and reads as the `else if` it
/// stands for.
fn else_if_of(else_branch: &Expr) -> Option<&Expr> {
    match &else_branch.kind {
        ExprKind::If { .. } => Some(else_branch),
        ExprKind::Block(block) if block.stmts.is_empty() => match block.tail.as_deref() {
            Some(tail) if matches!(tail.kind, ExprKind::If { .. }) => Some(tail),
            _ => None,
        },
        _ => None,
    }
}

/// The conditions of an `if / else if / ... / else` chain in source order,
/// or `None` when `expr` is not an `if` or the chain has no closing `else`.
fn if_chain_with_final_else(expr: &Expr) -> Option<Vec<&Expr>> {
    let mut conditions = Vec::new();
    let mut current = expr;
    loop {
        let ExprKind::If {
            condition,
            else_branch: Some(else_branch),
            ..
        } = &current.kind
        else {
            return None;
        };
        conditions.push(condition.as_ref());
        let Some(next) = else_if_of(else_branch) else {
            return Some(conditions);
        };
        current = next;
    }
}

/// Whether every condition in the chain compares one and the same value
/// against something a `match` arm can spell as a pattern, which is what
/// makes the rewrite mechanical rather than a reshuffle into guards.
fn tests_one_discriminant(conditions: &[&Expr]) -> bool {
    let Some(first) = conditions.first().and_then(|c| equality_discriminant(c)) else {
        return false;
    };
    conditions
        .iter()
        .skip(1)
        .all(|cond| equality_discriminant(cond) == Some(first))
}

/// The value an equality test compares, when the other side is a pattern and
/// the value itself is one a `match` may evaluate once. `a == 1 || a == 2`
/// answers `a`, since or-patterns cover it.
fn equality_discriminant(cond: &Expr) -> Option<&Expr> {
    match &cond.kind {
        ExprKind::Binary {
            op: BinaryOp::Eq,
            lhs,
            rhs,
        } => {
            if is_pattern_value(rhs) && is_repeatable_scrutinee(lhs) {
                Some(lhs)
            } else if is_pattern_value(lhs) && is_repeatable_scrutinee(rhs) {
                Some(rhs)
            } else {
                None
            }
        }
        ExprKind::Binary {
            op: BinaryOp::Or,
            lhs,
            rhs,
        } => {
            let left = equality_discriminant(lhs)?;
            let right = equality_discriminant(rhs)?;
            (left == right).then_some(left)
        }
        _ => None,
    }
}

/// Whether a `match` arm can spell this value as a pattern.
fn is_pattern_value(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Literal(lit) => !matches!(lit, Literal::Float(_) | Literal::Unit),
        // A variant or associated constant, the two path forms a pattern
        // matches by value rather than binding as a fresh name.
        ExprKind::Path(path) => {
            path.segments.len() > 1
                || path.segments.first().is_some_and(|segment| {
                    segment
                        .name
                        .name
                        .chars()
                        .next()
                        .is_some_and(char::is_uppercase)
                })
        }
        ExprKind::Unary {
            op: UnaryOp::Neg,
            operand,
        } => matches!(operand.kind, ExprKind::Literal(Literal::Int(_))),
        _ => false,
    }
}

/// Whether the chain can be rewritten to evaluate this scrutinee once, which
/// rules out anything that may run code or observe a change between arms.
fn is_repeatable_scrutinee(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Literal(_) => false,
        ExprKind::Path(_) => true,
        ExprKind::FieldAccess { receiver, .. } => is_repeatable_scrutinee(receiver),
        ExprKind::Index { base, index } => {
            is_repeatable_scrutinee(base)
                && (is_repeatable_scrutinee(index) || is_pattern_value(index))
        }
        ExprKind::Cast { value, .. } => is_repeatable_scrutinee(value),
        ExprKind::Unary { op, operand } => {
            matches!(op, UnaryOp::Neg | UnaryOp::Not | UnaryOp::Deref)
                && (is_repeatable_scrutinee(operand) || is_pattern_value(operand))
        }
        ExprKind::Binary { op, lhs, rhs } => {
            matches!(
                op,
                BinaryOp::Mul
                    | BinaryOp::Div
                    | BinaryOp::Rem
                    | BinaryOp::Add
                    | BinaryOp::Sub
                    | BinaryOp::WrappingAdd
                    | BinaryOp::WrappingSub
                    | BinaryOp::WrappingMul
                    | BinaryOp::Shl
                    | BinaryOp::Shr
                    | BinaryOp::BitAnd
                    | BinaryOp::BitXor
                    | BinaryOp::BitOr
            ) && (is_repeatable_scrutinee(lhs) || is_pattern_value(lhs))
                && (is_repeatable_scrutinee(rhs) || is_pattern_value(rhs))
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------
// Batch 3 lints.
// ---------------------------------------------------------------------

fn lint_absurd_range(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let ExprKind::Range {
                start: Some(start),
                end: Some(end),
                ..
            } = &expr.kind
            else {
                return;
            };
            let (ExprKind::Literal(Literal::Int(a)), ExprKind::Literal(Literal::Int(b))) =
                (&start.kind, &end.kind)
            else {
                return;
            };
            let (Some(a), Some(b)) = (parse_int(a), parse_int(b)) else {
                return;
            };
            if a > b {
                out.push((
                    expr.span,
                    format!("absurd range: `{a}..{b}` is empty at runtime"),
                    Some("swap the bounds or double-check the intent".to_string()),
                ));
            }
        });
    });
    out
}

fn parse_int(src: &str) -> Option<i128> {
    let stripped = src.trim_end_matches(|c: char| c.is_ascii_alphabetic() || c == '_');
    let clean: String = stripped.chars().filter(|c| *c != '_').collect();
    clean.parse::<i128>().ok()
}

fn lint_string_literal_concat(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let ExprKind::Binary {
                op: BinaryOp::Add,
                lhs,
                rhs,
            } = &expr.kind
            else {
                return;
            };
            if matches!(&lhs.kind, ExprKind::Literal(Literal::String(_)))
                && matches!(&rhs.kind, ExprKind::Literal(Literal::String(_)))
            {
                out.push((
                    expr.span,
                    "concatenating two string literals - merge them at the source level"
                        .to_string(),
                    Some("write the combined literal directly".to_string()),
                ));
            }
        });
    });
    out
}

fn lint_chained_negation_literals(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let ExprKind::Unary {
                op: UnaryOp::Neg,
                operand,
            } = &expr.kind
            else {
                return;
            };
            if matches!(
                &operand.kind,
                ExprKind::Unary {
                    op: UnaryOp::Neg,
                    ..
                }
            ) {
                out.push((
                    expr.span,
                    "`-(-x)` collapses to `x`".to_string(),
                    Some("drop the double negation".to_string()),
                ));
            }
        });
    });
    out
}

fn lint_if_not_else(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        // Flipping a clause of an `else if` chain nests the rest of the chain
        // inside it, so neither the chain's head nor its clauses are flipped.
        // An `if let` reaches the parser's `match`, whose `_` arm holds its
        // `else` and whose other arm holds any `&&` boolean clause.
        let mut chain_clauses = std::collections::HashSet::new();
        walk_expr(body, &mut |expr| {
            if let ExprKind::Match { arms, .. } = &expr.kind
                && arms
                    .iter()
                    .any(|arm| matches!(arm.pattern.kind, PatternKind::Wildcard))
            {
                for arm in arms {
                    mark_chain_clauses(&arm.body, &mut chain_clauses);
                }
                return;
            }
            let ExprKind::If {
                condition,
                else_branch: Some(else_branch),
                ..
            } = &expr.kind
            else {
                return;
            };
            let in_chain = chain_clauses.contains(&expr.id);
            // A let-chain's failure edges carry a synthesized `else` when none
            // was written, and an `if` with no `else` has nothing to flip.
            let synthetic = matches!(&else_branch.kind, ExprKind::Block(block) if block.synthetic);
            if mark_chain_clauses(else_branch, &mut chain_clauses) || in_chain || synthetic {
                return;
            }
            if matches!(
                &condition.kind,
                ExprKind::Unary {
                    op: UnaryOp::Not,
                    ..
                }
            ) {
                out.push((
                    expr.span,
                    "`if !cond { A } else { B }` reads better as `if cond { B } else { A }`"
                        .to_string(),
                    Some("flip the branches and drop the leading `!`".to_string()),
                ));
            }
        });
    });
    out
}

/// Records the `if` an `else` (or an `if let`'s arm) continues into, looking
/// through the block the parser wraps a clause in, and answers whether there
/// was one.
fn mark_chain_clauses(branch: &Expr, clauses: &mut std::collections::HashSet<NodeId>) -> bool {
    match &branch.kind {
        ExprKind::If { .. } | ExprKind::Match { .. } => {
            clauses.insert(branch.id);
            true
        }
        ExprKind::Block(block) if block.stmts.is_empty() => block
            .tail
            .as_deref()
            .is_some_and(|tail| mark_chain_clauses(tail, clauses)),
        _ => false,
    }
}

fn lint_empty_string_concat(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let ExprKind::Binary {
                op: BinaryOp::Add,
                lhs,
                rhs,
            } = &expr.kind
            else {
                return;
            };
            let is_empty =
                |e: &Expr| matches!(&e.kind, ExprKind::Literal(Literal::String(s)) if s.is_empty());
            if is_empty(lhs) || is_empty(rhs) {
                out.push((
                    expr.span,
                    "concatenating an empty string literal does nothing".to_string(),
                    Some("drop the `\"\" +` or `+ \"\"`".to_string()),
                ));
            }
        });
    });
    out
}

fn lint_println_newline_only(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let ExprKind::Call { callee, args } = &expr.kind else {
                return;
            };
            let ExprKind::Path(path) = &callee.kind else {
                return;
            };
            let Some(last) = path.segments.last() else {
                return;
            };
            if !matches!(last.name.name.as_str(), "println" | "print") {
                return;
            }
            let Some(first) = args.first() else { return };
            if let ExprKind::Literal(Literal::String(s)) = &first.kind {
                if s == "\n" || s.is_empty() {
                    out.push((
                        expr.span,
                        "`println(\"\")` / `println(\"\\n\")` is the same as `println(\"\")`"
                            .to_string(),
                        Some(
                            "call `println(\"\")` once with no argument-side whitespace"
                                .to_string(),
                        ),
                    ));
                }
            }
        });
    });
    out
}

fn lint_match_same_arms(sf: &SourceFile, src: &str) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let ExprKind::Match { arms, .. } = &expr.kind else {
                return;
            };
            for i in 0..arms.len() {
                for j in (i + 1)..arms.len() {
                    let a = &arms[i].body;
                    let b = &arms[j].body;
                    // Written arm bodies occupy disjoint source ranges;
                    // parse-time desugars (`while let`, `matches!`) stamp
                    // synthesized arms with a shared span, so overlapping
                    // pairs are not user-written duplicates.
                    let disjoint = a.span.end <= b.span.start || b.span.end <= a.span.start;
                    if a.span.end - a.span.start > 0
                        && disjoint
                        && spans_equal_text(src, a.span, b.span)
                        && bindings_agree(sf, src, &arms[i].pattern, &arms[j].pattern)
                    {
                        out.push((
                            arms[j].body.span,
                            "match arm has the same body as an earlier arm".to_string(),
                            Some(
                                "merge with `|` alternation or extract the shared body".to_string(),
                            ),
                        ));
                        break;
                    }
                }
            }
        });
    });
    out
}

/// Whether two arms bind the same names with the same declared types, so a
/// body spelled alike in both means the same thing and `a | b` can merge them.
/// A binding whose type this file does not declare is unknown and blocks the
/// merge.
fn bindings_agree(sf: &SourceFile, src: &str, a: &Pattern, b: &Pattern) -> bool {
    let (Some(a), Some(b)) = (binding_types(sf, a), binding_types(sf, b)) else {
        return false;
    };
    a.len() == b.len()
        && a.iter().all(|(name, a_ty)| {
            b.get(name)
                .is_some_and(|b_ty| spans_equal_text(src, *a_ty, *b_ty))
        })
}

/// The spans of the declared types of the names `pattern` binds, read off the
/// variant declarations in this file. `None` when a binding's type is not
/// one this file spells.
fn binding_types(sf: &SourceFile, pattern: &Pattern) -> Option<BTreeMap<String, Span>> {
    let mut out = BTreeMap::new();
    match &pattern.kind {
        PatternKind::Wildcard | PatternKind::Literal(_) | PatternKind::Path(_) => {}
        PatternKind::TupleStruct { path, elems } => {
            let body = variant_body(sf, path)?;
            let StructBody::Tuple(fields) = body else {
                return None;
            };
            for (elem, field) in elems.iter().zip(fields) {
                match &elem.kind {
                    PatternKind::Wildcard => {}
                    PatternKind::Ident {
                        name,
                        subpattern: None,
                        ..
                    } => {
                        out.insert(name.name.clone(), field.ty.span);
                    }
                    _ => return None,
                }
            }
        }
        PatternKind::Struct { path, fields, .. } => {
            let StructBody::Named(declared) = variant_body(sf, path)? else {
                return None;
            };
            for field in fields {
                let decl = declared.iter().find(|d| d.name.name == field.name.name)?;
                match field.pattern.as_ref().map(|p| &p.kind) {
                    None => {
                        out.insert(field.name.name.clone(), decl.ty.span);
                    }
                    Some(PatternKind::Wildcard) => {}
                    Some(PatternKind::Ident {
                        name,
                        subpattern: None,
                        ..
                    }) => {
                        out.insert(name.name.clone(), decl.ty.span);
                    }
                    Some(_) => return None,
                }
            }
        }
        _ => return None,
    }
    Some(out)
}

/// The payload of the variant `path` names (`Enum::Variant`), when this file
/// declares that enum.
fn variant_body<'a>(sf: &'a SourceFile, path: &TypePath) -> Option<&'a StructBody> {
    let [.., enum_name, variant] = path.segments.as_slice() else {
        return None;
    };
    let decl = find_enum(&sf.items, &enum_name.name.name)?;
    decl.variants
        .iter()
        .find(|v| v.name.name == variant.name.name)
        .map(|v| &v.body)
}

fn find_enum<'a>(items: &'a [Item], name: &str) -> Option<&'a EnumDecl> {
    items.iter().find_map(|item| match &item.kind {
        ItemKind::Enum(decl) if decl.name.name == name => Some(decl),
        ItemKind::Mod(decl) => match &decl.body {
            ModBody::Inline(inner) => find_enum(inner, name),
            ModBody::External => None,
        },
        _ => None,
    })
}

// ---------------------------------------------------------------------
// Batch 4 lints.
// ---------------------------------------------------------------------

fn lint_manual_swap(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        let Some(block) = as_block_ref(body) else {
            return;
        };
        let stmts = &block.stmts;
        for i in 0..stmts.len().saturating_sub(2) {
            let (s1, s2, s3) = (&stmts[i], &stmts[i + 1], &stmts[i + 2]);
            let StmtKind::Let {
                pattern: tmp_pat,
                init: Some(tmp_init),
                ..
            } = &s1.kind
            else {
                continue;
            };
            let Some((tmp_name, _, _)) = ident_name_of(tmp_pat) else {
                continue;
            };
            let ExprKind::Path(tmp_rhs) = &tmp_init.kind else {
                continue;
            };
            let StmtKind::Expr { expr: assign1, .. } = &s2.kind else {
                continue;
            };
            let StmtKind::Expr { expr: assign2, .. } = &s3.kind else {
                continue;
            };
            let ExprKind::Assign {
                op: AssignOp::Assign,
                place: p1,
                value: v1,
            } = &assign1.kind
            else {
                continue;
            };
            let ExprKind::Assign {
                op: AssignOp::Assign,
                place: p2,
                value: v2,
            } = &assign2.kind
            else {
                continue;
            };
            let (ExprKind::Path(p1), ExprKind::Path(v1), ExprKind::Path(p2), ExprKind::Path(v2)) =
                (&p1.kind, &v1.kind, &p2.kind, &v2.kind)
            else {
                continue;
            };
            if path_text(p1) == path_text(tmp_rhs)
                && path_text(v1) == path_text(p2)
                && path_text(v2) == tmp_name
            {
                out.push((
                    s1.span,
                    "manual swap via a temporary - prefer an explicit `(a, b) = (b, a)` tuple destructuring when it lands, or at least document the intent"
                        .to_string(),
                    Some("three-line temporary swaps are a common refactor residue".to_string()),
                ));
            }
        }
    });
    out
}

fn ident_name_of(pattern: &Pattern) -> Option<(String, Span, Mutability)> {
    if let PatternKind::Ident {
        mutability, name, ..
    } = &pattern.kind
    {
        Some((name.name.clone(), pattern.span, *mutability))
    } else {
        None
    }
}

fn lint_consecutive_assignment(sf: &SourceFile, src: &str) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        let Some(block) = as_block_ref(body) else {
            return;
        };
        let stmts = &block.stmts;
        for i in 0..stmts.len().saturating_sub(1) {
            let (StmtKind::Expr { expr: e1, .. }, StmtKind::Expr { expr: e2, .. }) =
                (&stmts[i].kind, &stmts[i + 1].kind)
            else {
                continue;
            };
            let (
                ExprKind::Assign {
                    op: o1,
                    place: p1,
                    value: v1,
                },
                ExprKind::Assign {
                    op: o2,
                    place: p2,
                    value: v2,
                },
            ) = (&e1.kind, &e2.kind)
            else {
                continue;
            };
            if !matches!(o1, AssignOp::Assign) || !matches!(o2, AssignOp::Assign) {
                continue;
            }
            let (ExprKind::Path(p1_path), ExprKind::Path(p2_path)) = (&p1.kind, &p2.kind) else {
                continue;
            };
            if path_text(p1_path) != path_text(p2_path) {
                continue;
            }
            // Only identical statements are flagged: a second assignment
            // whose value differs may read the place it overwrites.
            if spans_equal_text(src, e1.span, e2.span) {
                out.push((
                    stmts[i + 1].span,
                    format!(
                        "two back-to-back assignments to `{}` - the first one is dead",
                        path_text(p1_path)
                    ),
                    Some("drop the earlier assignment or consolidate the logic".to_string()),
                ));
            }
            let _ = (v1, v2);
        }
    });
    out
}

fn lint_large_unreadable_literal(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let ExprKind::Literal(Literal::Int(src)) = &expr.kind else {
                return;
            };
            if src.contains('_') {
                return;
            }
            if src.starts_with("0x") || src.starts_with("0b") || src.starts_with("0o") {
                return;
            }
            let digits_only = src.trim_end_matches(|c: char| c.is_ascii_alphabetic());
            if digits_only.chars().filter(char::is_ascii_digit).count() >= 5 {
                out.push((
                    expr.span,
                    format!("large integer literal `{src}` is hard to scan without underscores"),
                    Some(format!(
                        "insert `_` as thousands separators, e.g. `{}`",
                        humanize_int_literal(src)
                    )),
                ));
            }
        });
    });
    out
}

fn humanize_int_literal(src: &str) -> String {
    let suffix_start = src
        .find(|c: char| c.is_ascii_alphabetic())
        .unwrap_or(src.len());
    let (digits, suffix) = src.split_at(suffix_start);
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    let rev: Vec<char> = digits.chars().rev().collect();
    for (i, c) in rev.iter().enumerate() {
        if i > 0 && i % 3 == 0 {
            grouped.push('_');
        }
        grouped.push(*c);
    }
    let forward: String = grouped.chars().rev().collect();
    format!("{forward}{suffix}")
}

/// Names introduced by `use` declarations - imported functions
/// (stdlib or `[rust-bindings]`) have call-site-only lowerings, so
/// value-position suggestions must leave them alone.
fn imported_names(sf: &SourceFile) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for decl in &sf.uses {
        let UseTarget::Module(path) = &decl.target else {
            continue;
        };
        let Some(first) = path.segments.first() else {
            continue;
        };
        names.insert(first.name.clone());
        if let Some(list) = &decl.list {
            for entry in list {
                let name = entry
                    .alias
                    .as_ref()
                    .map_or_else(|| entry.name.name.clone(), |a| a.name.clone());
                names.insert(name);
            }
        } else {
            let name = decl.alias.as_ref().map_or_else(
                || {
                    path.segments
                        .last()
                        .map(|s| s.name.clone())
                        .unwrap_or_default()
                },
                |a| a.name.clone(),
            );
            names.insert(name);
        }
    }
    names
}

fn lint_redundant_closure(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    let binding_names = imported_names(sf);
    let declared = declared_fn_names(&sf.items);
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let ExprKind::Closure {
                params,
                body: closure_body,
                ..
            } = &expr.kind
            else {
                return;
            };
            if params.len() != 1 {
                return;
            }
            let ExprKind::Call { callee, args } = &closure_body.kind else {
                return;
            };
            if args.len() != 1 {
                return;
            }
            let ExprKind::Path(arg_path) = &args[0].kind else {
                return;
            };
            if arg_path.segments.len() != 1 {
                return;
            }
            let Some((param_name, _, _)) = ident_name_of(&params[0].pattern) else {
                return;
            };
            if arg_path
                .segments
                .first()
                .is_some_and(|s| s.name.name == param_name)
            {
                // Only a locally defined function is guaranteed to be
                // passable as a value on every tier. Qualified paths
                // (`errors::new`) and use-imported names (which may be
                // `[rust-bindings]` functions) have call-site-only
                // lowerings, so the closure is load-bearing for them, and a
                // call the parser built (an interpolated string's
                // `__concat`) names no function at all.
                let ExprKind::Path(callee_path) = &callee.kind else {
                    return;
                };
                let [callee_name] = callee_path.segments.as_slice() else {
                    return;
                };
                if binding_names.contains(&callee_name.name.name)
                    || !declared.contains(callee_name.name.name.as_str())
                {
                    return;
                }
                out.push((
                    expr.span,
                    "closure `|x| f(x)` can be replaced with `f`".to_string(),
                    Some("pass the function directly".to_string()),
                ));
            }
        });
    });
    out
}

fn lint_empty_if_body(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let ExprKind::If {
                then_branch,
                else_branch,
                ..
            } = &expr.kind
            else {
                return;
            };
            if else_branch.is_none() {
                return;
            }
            let ExprKind::Block(block) = &then_branch.kind else {
                return;
            };
            if block.stmts.is_empty() && block.tail.is_none() {
                out.push((
                    then_branch.span,
                    "empty `then` branch with a non-empty `else` - invert the condition and drop the `else`".to_string(),
                    Some("rewrite as `if !cond { <else body> }`".to_string()),
                ));
            }
        });
    });
    out
}

fn lint_bool_to_int_match(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let ExprKind::Match { arms, .. } = &expr.kind else {
                return;
            };
            if arms.len() != 2 {
                return;
            }
            let (Some(t_arm), Some(f_arm)) = (
                arms.iter()
                    .find(|a| matches!(a.pattern.kind, PatternKind::Literal(Literal::Bool(true)))),
                arms.iter()
                    .find(|a| matches!(a.pattern.kind, PatternKind::Literal(Literal::Bool(false)))),
            ) else {
                return;
            };
            if matches!(t_arm.body.kind, ExprKind::Literal(Literal::Int(_)))
                && matches!(f_arm.body.kind, ExprKind::Literal(Literal::Int(_)))
            {
                out.push((
                    expr.span,
                    "`match b { true => 1, false => 0 }` - use `if b { 1 } else { 0 }` or a numeric cast when the language exposes one".to_string(),
                    Some("a direct `if` is shorter and intent is clearer".to_string()),
                ));
            }
        });
    });
    out
}

fn lint_fn_returns_unit_explicit(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    for item in &sf.items {
        let ItemKind::Fn(func) = &item.kind else {
            continue;
        };
        let Some(ret) = &func.ret else { continue };
        // A body whose tail computes a value says something with `-> ()`:
        // the discard is deliberate. That is the fix GL0055 offers, so the
        // two lints must not pull in opposite directions.
        if func
            .body
            .as_deref()
            .and_then(as_block_ref)
            .is_some_and(|block| block.tail.is_some())
        {
            continue;
        }
        if matches!(ret.kind, gossamer_ast::TypeKind::Unit) {
            out.push((
                ret.span,
                format!(
                    "`fn {}() -> ()` is the same as `fn {}()`",
                    func.name.name, func.name.name
                ),
                Some("drop the explicit `-> ()` return type".to_string()),
            ));
        }
    }
    out
}

fn lint_let_with_unit_type(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        let Some(block) = as_block_ref(body) else {
            return;
        };
        for stmt in &block.stmts {
            let StmtKind::Let { ty: Some(ty), .. } = &stmt.kind else {
                continue;
            };
            if matches!(ty.kind, gossamer_ast::TypeKind::Unit) {
                out.push((
                    stmt.span,
                    "`let _: () = ...` binding carries the unit type explicitly - almost never useful".to_string(),
                    Some("drop the `: ()` annotation".to_string()),
                ));
            }
        }
    });
    out
}

fn lint_useless_default_only_match(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let ExprKind::Match { arms, .. } = &expr.kind else {
                return;
            };
            if arms.len() != 1 {
                return;
            }
            if matches!(arms[0].pattern.kind, PatternKind::Wildcard) && arms[0].guard.is_none() {
                out.push((
                    expr.span,
                    "`match x { _ => expr }` discards `x` - the scrutinee is evaluated but never inspected".to_string(),
                    Some("drop the match and just evaluate `expr` (plus `let _ = x` if the side effect matters)".to_string()),
                ));
            }
        });
    });
    out
}

fn lint_unnecessary_parens_in_condition(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let check = |cond: &Expr, kw: &'static str, out: &mut Vec<Finding>| {
                if let ExprKind::Tuple(elems) = &cond.kind {
                    if elems.len() == 1 {
                        out.push((
                            cond.span,
                            format!("needless parens around `{kw}` condition"),
                            Some(format!("drop the parens: `{kw} cond {{ … }}`")),
                        ));
                    }
                }
            };
            if let ExprKind::If { condition, .. } = &expr.kind {
                check(condition, "if", &mut out);
            }
            if let ExprKind::While { condition, .. } = &expr.kind {
                check(condition, "while", &mut out);
            }
        });
    });
    out
}

fn lint_pattern_matching_unit(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let ExprKind::Match { scrutinee, .. } = &expr.kind else {
                return;
            };
            if let ExprKind::Tuple(elems) = &scrutinee.kind {
                if elems.is_empty() {
                    out.push((
                        expr.span,
                        "matching on the unit value `()` - there is exactly one possible arm"
                            .to_string(),
                        Some("drop the match and run the body directly".to_string()),
                    ));
                }
            }
        });
    });
    out
}

fn lint_panic_without_message(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let ExprKind::Call { callee, args } = &expr.kind else {
                return;
            };
            if !args.is_empty() {
                return;
            }
            let ExprKind::Path(path) = &callee.kind else {
                return;
            };
            let Some(last) = path.segments.last() else {
                return;
            };
            if last.name.name == "panic" {
                out.push((
                    expr.span,
                    "`panic()` without a message - the post-mortem has nothing to go on"
                        .to_string(),
                    Some("pass a brief explanation as the first argument".to_string()),
                ));
            }
        });
    });
    out
}

fn lint_empty_loop(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let ExprKind::Loop {
                body: loop_body, ..
            } = &expr.kind
            else {
                return;
            };
            let ExprKind::Block(block) = &loop_body.kind else {
                return;
            };
            if block.stmts.is_empty() && block.tail.is_none() {
                out.push((
                    expr.span,
                    "empty `loop {}` will busy-wait forever".to_string(),
                    Some(
                        "put a `break`, a `continue`, or replace with a real wait primitive"
                            .to_string(),
                    ),
                ));
            }
        });
    });
    out
}

/// A `for _ in range { xs.push(CONST) }` fill loop: the repeat literal
/// `[v; n]` builds the same vec in one expression.
fn lint_fill_loop(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let ExprKind::For { iter, body, .. } = &expr.kind else {
                return;
            };
            if !matches!(iter.kind, ExprKind::Range { .. }) {
                return;
            }
            let ExprKind::Block(block) = &body.kind else {
                return;
            };
            let only: Option<&Expr> = match (block.stmts.as_slice(), &block.tail) {
                ([one], None) => match &one.kind {
                    StmtKind::Expr { expr, .. } => Some(expr),
                    _ => None,
                },
                ([], Some(tail)) => Some(tail),
                _ => None,
            };
            let Some(only) = only else {
                return;
            };
            let ExprKind::MethodCall { name, args, .. } = &only.kind else {
                return;
            };
            if name.name.as_str() != "push" || args.len() != 1 {
                return;
            }
            if matches!(args[0].kind, ExprKind::Literal(_)) {
                out.push((
                    expr.span,
                    "fill loop pushes the same literal each iteration".to_string(),
                    Some("build the vec in one expression: `let xs = [value; n]`".to_string()),
                ));
            }
        });
    });
    out
}

/// A `s.substring(i, i + 1)` single-byte read: `s.byte_at(i)` reads the
/// same byte offset as an `i64` without allocating a String per step.
fn lint_substring_byte_scan(sf: &SourceFile) -> Vec<Finding> {
    let mut out = Vec::new();
    each_fn_body(sf, |body| {
        walk_expr(body, &mut |expr| {
            let ExprKind::MethodCall { name, args, .. } = &expr.kind else {
                return;
            };
            if name.name.as_str() != "substring" || args.len() != 2 {
                return;
            }
            let ExprKind::Path(lo) = &args[0].kind else {
                return;
            };
            let ExprKind::Binary {
                op: BinaryOp::Add,
                lhs,
                rhs,
            } = &args[1].kind
            else {
                return;
            };
            let (ExprKind::Path(hi), ExprKind::Literal(Literal::Int(one))) = (&lhs.kind, &rhs.kind)
            else {
                return;
            };
            if one != "1" {
                return;
            }
            let same = match (lo.segments.first(), hi.segments.first()) {
                (Some(a), Some(b)) => a.name.name == b.name.name,
                _ => false,
            };
            if same {
                out.push((
                    expr.span,
                    "single-byte substring in a scan".to_string(),
                    Some(
                        "read the byte directly: `s.byte_at(i)` (compare with `b'x'`, \
                         render with `s.byte_at(i) as char`)"
                            .to_string(),
                    ),
                ));
            }
        });
    });
    out
}
