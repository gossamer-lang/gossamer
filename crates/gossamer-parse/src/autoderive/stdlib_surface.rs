/// Module names the stdlib rewrite table keys on. A path headed by one of
/// these is stdlib surface only where the file imported that module from
/// `std`, so a project that declares its own `sql` module keeps its own
/// `sql::Stmt`. A head outside this set is not a module key at all
/// (`Http2Config::default`) and passes through unguarded.
const REWRITTEN_STDLIB_MODULES: &[&str] = &[
    "form", "fs", "http", "path", "pem", "sql", "tar", "time", "x509", "zip",
];

/// The rewrite-table key of the stdlib module `segment` names when `parent`
/// holds it. `text::template` and `html::template` share a last name, so each
/// is keyed by both; every other module is keyed by its own name.
fn nested_module_key(parent: Option<&str>, segment: &str) -> String {
    match (parent, segment) {
        (Some("text"), "template") => "text_template".to_string(),
        (Some("html"), "template") => "html_template".to_string(),
        _ => segment.to_string(),
    }
}

/// Stdlib modules this compilation unit reached through `use std::...`, keyed by
/// the name each is spelled by - its own, or the alias an import gave it - and
/// answering the module that name reaches. `use` decls inside `mod` bodies are hoisted to
/// the source file, so a bundle answers for every one of its files.
fn stdlib_modules_in_scope(sf: &SourceFile) -> std::collections::HashMap<String, String> {
    std_modules_bound_by(sf.uses.iter())
}

/// The stdlib modules `uses` bind, keyed by the name each is spelled by.
fn std_modules_bound_by<'a>(
    uses: impl Iterator<Item = &'a gossamer_ast::UseDecl>,
) -> std::collections::HashMap<String, String> {
    use gossamer_ast::UseTarget;

    let mut out: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for decl in uses {
        let UseTarget::Module(path) = &decl.target else {
            continue;
        };
        if path.segments.first().map(|s| s.name.as_str()) != Some("std") {
            continue;
        }
        let n = path.segments.len();
        let parent_of_last = n.checked_sub(2).map(|i| path.segments[i].name.as_str());
        if let Some(entries) = &decl.list {
            for entry in entries {
                let bound = entry
                    .alias
                    .as_ref()
                    .map_or_else(|| entry.name.name.clone(), |alias| alias.name.clone());
                let parent = entry
                    .prefix
                    .last()
                    .or_else(|| path.segments.last())
                    .map(|s| s.name.as_str());
                out.insert(bound, nested_module_key(parent, &entry.name.name));
            }
            // A list's own path is a module the entries were reached through.
            if let Some(last) = path.segments.last() {
                out.insert(last.name.clone(), nested_module_key(parent_of_last, &last.name));
            }
        } else if let Some(last) = path.segments.last() {
            let bound = decl
                .alias
                .as_ref()
                .map_or_else(|| last.name.clone(), |alias| alias.name.clone());
            out.insert(bound, nested_module_key(parent_of_last, &last.name));
        }
    }
    out
}

/// What the `use` declarations in scope bind inside each module of a unit:
/// the stdlib modules by the name each is spelled by, and the bare names that
/// reach an injected wrapper. A module sees the file's own imports and the
/// ones written inside it, as name resolution does, so an import in one
/// module never reaches a path written in another.
struct ImportScopes {
    modules: std::collections::HashMap<Vec<String>, std::collections::HashMap<String, String>>,
    wrappers: std::collections::HashMap<Vec<String>, std::collections::HashMap<String, &'static str>>,
}

impl ImportScopes {
    fn of(sf: &SourceFile) -> Self {
        let mut declared: std::collections::HashMap<Vec<String>, std::collections::HashSet<String>> =
            std::collections::HashMap::new();
        collect_declared_names(&sf.items, &mut Vec::new(), &mut declared);
        // A dependency is its own package: its modules see its imports, never
        // the program's.
        let dependencies: std::collections::HashSet<&str> = sf
            .items
            .iter()
            .filter_map(|item| match &item.kind {
                gossamer_ast::ItemKind::Mod(decl)
                    if item.attrs.outer.iter().any(|attr| attr.is_named("dependency")) =>
                {
                    Some(decl.name.name.as_str())
                }
                _ => None,
            })
            .collect();
        let mut modules = std::collections::HashMap::new();
        let mut wrappers = std::collections::HashMap::new();
        for (module, names) in &declared {
            let root: &[String] = match module.first() {
                Some(first) if dependencies.contains(first.as_str()) => &module[..1],
                _ => &[],
            };
            let mut bound = std_modules_bound_by(uses_in(sf, root));
            let mut bare = wrapper_names_bound_by(uses_in(sf, root), names);
            let mut own = names_bound_locally(uses_in(sf, root));
            if module.as_slice() != root {
                bound.extend(std_modules_bound_by(uses_in(sf, module)));
                bare.extend(wrapper_names_bound_by(uses_in(sf, module), names));
                own.extend(names_bound_locally(uses_in(sf, module)));
            }
            // A name the module binds to something of its own (`use
            // crate::sql`, a `mod sql`) is not the stdlib module.
            own.extend(names.iter().cloned());
            bound.retain(|name, _| !own.contains(name));
            bare.retain(|name, _| !own.contains(name));
            modules.insert(module.clone(), bound);
            wrappers.insert(module.clone(), bare);
        }
        Self { modules, wrappers }
    }

    fn modules_in(&self, module: &[String]) -> &std::collections::HashMap<String, String> {
        static EMPTY: std::sync::OnceLock<std::collections::HashMap<String, String>> =
            std::sync::OnceLock::new();
        self.modules
            .get(module)
            .unwrap_or_else(|| EMPTY.get_or_init(std::collections::HashMap::new))
    }

    fn wrappers_in(&self, module: &[String]) -> &std::collections::HashMap<String, &'static str> {
        static EMPTY: std::sync::OnceLock<std::collections::HashMap<String, &'static str>> =
            std::sync::OnceLock::new();
        self.wrappers
            .get(module)
            .unwrap_or_else(|| EMPTY.get_or_init(std::collections::HashMap::new))
    }
}

/// The names `uses` bind to something outside the stdlib (`use crate::sql`,
/// `use util::add`).
fn names_bound_locally<'a>(
    uses: impl Iterator<Item = &'a gossamer_ast::UseDecl>,
) -> std::collections::HashSet<String> {
    use gossamer_ast::UseTarget;

    let mut out = std::collections::HashSet::new();
    for decl in uses {
        let UseTarget::Module(path) = &decl.target else {
            continue;
        };
        if path.segments.first().map(|s| s.name.as_str()) == Some("std") {
            continue;
        }
        if let Some(entries) = &decl.list {
            for entry in entries {
                let bound = entry.alias.as_ref().unwrap_or(&entry.name);
                out.insert(bound.name.clone());
            }
        } else if let Some(last) = path.segments.last() {
            let bound = decl.alias.as_ref().map_or(&last.name, |alias| &alias.name);
            out.insert(bound.clone());
        }
    }
    out
}

/// The `use` declarations written in `module` itself.
fn uses_in<'a>(
    sf: &'a SourceFile,
    module: &'a [String],
) -> impl Iterator<Item = &'a gossamer_ast::UseDecl> {
    sf.uses.iter().filter(move |decl| decl.module == module)
}

/// The `fn` / `struct` / `enum` names each inline module declares, keyed by
/// the module's path; the file's own level is the empty path.
fn collect_declared_names(
    items: &[gossamer_ast::Item],
    module: &mut Vec<String>,
    out: &mut std::collections::HashMap<Vec<String>, std::collections::HashSet<String>>,
) {
    use gossamer_ast::ItemKind;

    let names = out.entry(module.clone()).or_default();
    for item in items {
        match &item.kind {
            ItemKind::Fn(decl) => {
                names.insert(decl.name.name.clone());
            }
            ItemKind::Struct(decl) => {
                names.insert(decl.name.name.clone());
            }
            ItemKind::Enum(decl) => {
                names.insert(decl.name.name.clone());
            }
            ItemKind::Mod(decl) => {
                names.insert(decl.name.name.clone());
            }
            _ => {}
        }
    }
    for item in items {
        if let ItemKind::Mod(decl) = &item.kind
            && let gossamer_ast::ModBody::Inline(inner) = &decl.body
        {
            module.push(decl.name.name.clone());
            collect_declared_names(inner, module, out);
            module.pop();
        }
    }
}

/// The rewrite-table module key `head` names, or `None` where `head` spells a
/// stdlib module this unit never imported. A path rooted at `std` names the
/// stdlib outright, whatever is in scope.
fn stdlib_module_key(
    scope: &std::collections::HashMap<String, String>,
    head: &str,
    rooted_std: bool,
) -> Option<String> {
    if let Some(module) = scope.get(head) {
        return Some(module.clone());
    }
    if rooted_std || !REWRITTEN_STDLIB_MODULES.contains(&head) {
        return Some(head.to_string());
    }
    None
}

/// Bare names `uses` bring into scope that reach an injected wrapper, mapped
/// to that wrapper's mangled name. An item the module declares itself
/// (`declared`) keeps its own meaning, so a program with its own `shield` is
/// untouched.
fn wrapper_names_bound_by<'a>(
    uses: impl Iterator<Item = &'a gossamer_ast::UseDecl>,
    declared: &std::collections::HashSet<String>,
) -> std::collections::HashMap<String, &'static str> {
    use gossamer_ast::UseTarget;

    let mut out: std::collections::HashMap<String, &'static str> = std::collections::HashMap::new();
    for decl in uses {
        let UseTarget::Module(path) = &decl.target else {
            continue;
        };
        let base: Vec<String> = path.segments.iter().map(|s| s.name.clone()).collect();
        // Only `std` reaches an injected wrapper; `use sql::Stmt` over a
        // project's own `sql` module binds that module's `Stmt`.
        if base.first().map(String::as_str) != Some("std") {
            continue;
        }
        let mut candidates: Vec<(Vec<String>, String)> = Vec::new();
        if let Some(entries) = &decl.list {
            for entry in entries {
                let mut segments = base.clone();
                segments.extend(entry.prefix.iter().map(|s| s.name.clone()));
                segments.push(entry.name.name.clone());
                let bound = entry
                    .alias
                    .as_ref()
                    .map_or_else(|| entry.name.name.clone(), |a| a.name.clone());
                candidates.push((segments, bound));
            }
        } else {
            let bound = decl.alias.as_ref().map_or_else(
                || base.last().cloned().unwrap_or_default(),
                |a| a.name.clone(),
            );
            candidates.push((base.clone(), bound));
        }
        for (segments, bound) in candidates {
            let n = segments.len();
            if n < 2 || declared.contains(bound.as_str()) {
                continue;
            }
            let parent = (n >= 3).then(|| segments[n - 3].as_str());
            if let Some(mangled) = mangled_stdlib_name(
                &nested_module_key(parent, segments[n - 2].as_str()),
                segments[n - 1].as_str(),
            ) {
                out.insert(bound, mangled);
            }
        }
    }
    out
}

/// Collapses a stdlib path in expression position onto the injected wrapper it
/// reaches, when it reaches one.
#[allow(
    clippy::too_many_lines,
    reason = "one table of stdlib path shapes, each collapsing onto its wrapper"
)]
fn collapse_expr(
    path: &mut gossamer_ast::PathExpr,
    scope: &std::collections::HashMap<String, String>,
) {
    let n = path.segments.len();
    if n < 2 {
        return;
    }
    // A path rooted at a module this unit imported from `std` names the
    // stdlib the whole way down: `archive::tar::read` is the stdlib's
    // `read` wherever `archive` came from `std`. A `std::` spelling counts
    // only for a module the unit imported, so an unimported one is
    // reported as written.
    let root = path.segments[0].name.name.as_str();
    let rooted = scope.contains_key(root)
        || (root == "std"
            && path
                .segments
                .get(1)
                .is_some_and(|module| scope.contains_key(module.name.name.as_str())));
    // A longer path rooted anywhere else - `crate::render::path::Path` - goes
    // through the program's own modules, whatever their names.
    if !rooted && n > 2 {
        return;
    }
    let key = |i: usize| {
        let parent = i.checked_sub(1).map(|p| path.segments[p].name.name.as_str());
        let name = path.segments[i].name.name.as_str();
        // `html::template::render` reaches through `html`, so the module is
        // keyed with its parent as an import of it would be.
        if rooted && parent.is_some() && nested_module_key(parent, name) != name {
            return Some(nested_module_key(parent, name));
        }
        stdlib_module_key(scope, name, rooted)
    };
    let head3 = if n >= 3 { key(n - 3) } else { None };
    let head2 = key(n - 2);
    let head3 = head3.as_deref();
    let head2 = head2.as_deref();
    // Enum-variant paths: `sql::Value::Int(..)` /
    // `sql::IsolationLevel::Serializable` collapse to the
    // injected enum + variant, guarded on the `sql` segment so
    // a user's own `Value::Int` is untouched.
    if n >= 3 && head3 == Some("sql") {
        let enum_name = path.segments[n - 2].name.name.as_str();
        if let Some(mangled) = match enum_name {
            "Value" => Some("__gos_sql_Value"),
            "IsolationLevel" => Some("__gos_sql_IsolationLevel"),
            _ => None,
        } {
            let variant = std::mem::replace(
                &mut path.segments[n - 1],
                gossamer_ast::PathSegment::new(""),
            );
            path.segments = vec![gossamer_ast::PathSegment::new(mangled), variant];
            return;
        }
        // Associated free functions: `sql::Select::new(..)`,
        // `sql::Pool::open(..)`, `sql::migrate::up(..)` collapse
        // to their injected free-fn wrappers.
        let assoc = (enum_name, path.segments[n - 1].name.name.as_str());
        if let Some(mangled) = match assoc {
            ("Select", "new") => Some("__gos_sql_select_new"),
            ("Pool", "open") => Some("__gos_sql_pool_open"),
            ("Pool", "open_with") => Some("__gos_sql_pool_open_with"),
            ("migrate", "up") => Some("__gos_sql_migrate_up"),
            _ => None,
        } {
            path.segments = vec![gossamer_ast::PathSegment::new(mangled)];
            return;
        }
    }
    if n >= 3
        && head3 == Some("path")
        && path.segments[n - 2].name.name.as_str() == "Path"
    {
        let method = std::mem::replace(
            &mut path.segments[n - 1],
            gossamer_ast::PathSegment::new(""),
        );
        path.segments = vec![gossamer_ast::PathSegment::new("__gos_path_Path"), method];
        return;
    }
    if n >= 3 && head3 == Some("time") {
        let public_type = path.segments[n - 2].name.name.as_str();
        if let Some(mangled) = match public_type {
            "Location" => Some("__gos_time_Location"),
            "Time" => Some("__gos_time_Time"),
            "CivilResolution" => Some("__gos_time_CivilResolution"),
            _ => None,
        } {
            let member = std::mem::replace(
                &mut path.segments[n - 1],
                gossamer_ast::PathSegment::new(""),
            );
            path.segments = vec![gossamer_ast::PathSegment::new(mangled), member];
            return;
        }
    }
    if n >= 3 && head3 == Some("ffi") {
        let public_type = path.segments[n - 2].name.name.as_str();
        if let Some(mangled) = match public_type {
            "Ptr" => Some("__gos_ffi_Ptr"),
            "Handle" => Some("__gos_ffi_Handle"),
            "Union" => Some("__gos_ffi_Union"),
            "View" => Some("__gos_ffi_View"),
            _ => None,
        } {
            // `ffi::Handle::<T>::from_ptr` names the handle's type on the
            // type segment, which the collapsed path keeps.
            let mut owner = gossamer_ast::PathSegment::new(mangled);
            owner.generics = std::mem::take(&mut path.segments[n - 2].generics);
            let member = std::mem::replace(
                &mut path.segments[n - 1],
                gossamer_ast::PathSegment::new(""),
            );
            path.segments = vec![owner, member];
            return;
        }
    }
    if n >= 3
        && head3 == Some("form")
        && collapse_http_security_path(path)
    {
        return;
    }
    // `fd::Borrowed::from_raw`: a member of any other injected stdlib type
    // (an associated function or a variant) hangs off the mangled type.
    if n >= 3
        && let Some(mangled) = head3.and_then(|module| {
            let owner = path.segments[n - 2].name.name.as_str();
            mangled_stdlib_name(module, owner)
                .filter(|_| owner.starts_with(|c: char| c.is_ascii_uppercase()))
        })
    {
        let mut owner = gossamer_ast::PathSegment::new(mangled);
        owner.generics = std::mem::take(&mut path.segments[n - 2].generics);
        let member = std::mem::replace(
            &mut path.segments[n - 1],
            gossamer_ast::PathSegment::new(""),
        );
        path.segments = vec![owner, member];
        return;
    }
    if let Some(name) = head2
        .and_then(|parent| mangled_stdlib_name(parent, path.segments[n - 1].name.name.as_str()))
    {
        let mut seg = gossamer_ast::PathSegment::new(name);
        seg.generics = std::mem::take(&mut path.segments[n - 1].generics);
        path.segments = vec![seg];
    }
}

/// Collapses a stdlib path in type position onto the injected wrapper it
/// reaches, when it reaches one.
fn collapse_type(
    path: &mut gossamer_ast::ty::TypePath,
    scope: &std::collections::HashMap<String, String>,
) {
    let n = path.segments.len();
    if n < 2 {
        return;
    }
    let root = path.segments[0].name.name.as_str();
    let rooted = scope.contains_key(root)
        || (root == "std"
            && path
                .segments
                .get(1)
                .is_some_and(|module| scope.contains_key(module.name.name.as_str())));
    if !rooted && n > 2 {
        return;
    }
    let grandparent = (n >= 3).then(|| path.segments[n - 3].name.name.as_str());
    let name = path.segments[n - 2].name.name.as_str();
    let parent = if rooted && grandparent.is_some() && nested_module_key(grandparent, name) != name
    {
        Some(nested_module_key(grandparent, name))
    } else {
        stdlib_module_key(scope, name, rooted)
    };
    let parent = parent.as_deref();
    // `sql::Error` is the standard error type at the language
    // level - redirect to `errors::Error`.
    if parent == Some("sql") && path.segments[n - 1].name.name.as_str() == "Error" {
        path.segments = vec![
            gossamer_ast::ty::TypePathSegment::new("errors"),
            gossamer_ast::ty::TypePathSegment::new("Error"),
        ];
        return;
    }
    if let Some(name) = parent
        .and_then(|parent| mangled_stdlib_name(parent, path.segments[n - 1].name.name.as_str()))
    {
        let mut seg = gossamer_ast::ty::TypePathSegment::new(name);
        seg.generics = std::mem::take(&mut path.segments[n - 1].generics);
        path.segments = vec![seg];
    }
}

/// Rewrites a bare expression-position name a `use std::<module>::<item>`
/// bound onto the injected wrapper it reaches, and the type segment of an
/// associated call on an imported injected type.
fn bare_import_expr(
    path: &mut gossamer_ast::PathExpr,
    imported: &std::collections::HashMap<String, &'static str>,
) {
    if path.segments.len() == 1
        && let Some(mangled) = imported.get(path.segments[0].name.name.as_str())
    {
        let mut seg = gossamer_ast::PathSegment::new(*mangled);
        seg.generics = std::mem::take(&mut path.segments[0].generics);
        path.segments = vec![seg];
    }
    // `Ptr::from_address(..)` after `use std::ffi::Ptr`: an associated
    // function of an imported injected type.
    if path.segments.len() == 2
        && let Some(mangled) = imported.get(path.segments[0].name.name.as_str())
    {
        path.segments[0].name.name = (*mangled).to_string();
    }
}

/// The type a struct, tuple-struct, or path pattern names.
fn pattern_type_path(pattern: &mut gossamer_ast::Pattern) -> Option<&mut gossamer_ast::ty::TypePath> {
    match &mut pattern.kind {
        gossamer_ast::PatternKind::Struct { path, .. }
        | gossamer_ast::PatternKind::TupleStruct { path, .. }
        | gossamer_ast::PatternKind::Path(path) => Some(path),
        _ => None,
    }
}

/// Rewrites a pattern's bare type name (`DirInfo { .. }`) or variant owner
/// (`Stdio::Piped`) that a `use std::<module>::<item>` bound onto the
/// injected type it reaches, as [`bare_import_expr`] does for expressions.
fn bare_import_pattern(
    path: &mut gossamer_ast::ty::TypePath,
    imported: &std::collections::HashMap<String, &'static str>,
) {
    match path.segments.len() {
        1 => bare_import_type(path, imported),
        2 => {
            if let Some(mangled) = imported.get(path.segments[0].name.name.as_str()) {
                path.segments[0].name.name = (*mangled).to_string();
            }
        }
        _ => {}
    }
}

/// Rewrites a bare type name a `use std::<module>::<item>` bound onto the
/// injected wrapper it reaches.
fn bare_import_type(
    path: &mut gossamer_ast::ty::TypePath,
    imported: &std::collections::HashMap<String, &'static str>,
) {
    if path.segments.len() == 1
        && let Some(mangled) = imported.get(path.segments[0].name.name.as_str())
    {
        let mut seg = gossamer_ast::ty::TypePathSegment::new(*mangled);
        seg.generics = std::mem::take(&mut path.segments[0].generics);
        path.segments = vec![seg];
    }
}

mod struct_surface {
    use gossamer_ast::VisitorMut;
    use gossamer_ast::expr::{Expr, ExprKind};
    use gossamer_ast::ty::{Type, TypeKind};
    use gossamer_ast::visitor::{walk_expr_mut, walk_item_mut, walk_pattern_mut, walk_type_mut};

    use super::{
        ImportScopes, bare_import_expr, bare_import_pattern, bare_import_type, collapse_expr,
        collapse_item_bounds, collapse_type, inline_module_name, pattern_type_path,
        rewrite_form_file_method,
    };

    /// Rewrites a bare name a `use std::<module>::<item>` bound, which
    /// reaches the same injected wrapper the qualified path does. Without
    /// it the imported spelling type-checks and then finds no such name at
    /// run time.
    pub(super) struct BareImportRewriter<'s> {
        pub(super) scopes: &'s ImportScopes,
        pub(super) module: Vec<String>,
    }

    impl VisitorMut for BareImportRewriter<'_> {
        fn visit_item(&mut self, item: &mut gossamer_ast::Item) {
            let name = inline_module_name(item);
            self.module.extend(name.clone());
            let imported = self.scopes.wrappers_in(&self.module);
            super::for_each_item_bound(item, &mut |path| bare_import_type(path, imported));
            walk_item_mut(self, item);
            if name.is_some() {
                self.module.pop();
            }
        }

        fn visit_expr(&mut self, expr: &mut Expr) {
            walk_expr_mut(self, expr);
            if let ExprKind::Path(path) | ExprKind::Struct { path, .. } = &mut expr.kind {
                bare_import_expr(path, self.scopes.wrappers_in(&self.module));
            }
        }

        fn visit_type(&mut self, ty: &mut Type) {
            walk_type_mut(self, ty);
            if let TypeKind::Path(path) = &mut ty.kind {
                bare_import_type(path, self.scopes.wrappers_in(&self.module));
            }
        }

        fn visit_pattern(&mut self, pattern: &mut gossamer_ast::Pattern) {
            walk_pattern_mut(self, pattern);
            if let Some(path) = pattern_type_path(pattern) {
                bare_import_pattern(path, self.scopes.wrappers_in(&self.module));
            }
        }
    }

    pub(super) struct Rewriter<'s> {
        pub(super) scopes: &'s ImportScopes,
        pub(super) module: Vec<String>,
        /// Type nodes respelled onto `errors::Error`, which the program
        /// reaches through the import the toolchain adds for it.
        pub(super) respelled_errors: Vec<gossamer_ast::NodeId>,
    }
    impl VisitorMut for Rewriter<'_> {
        fn visit_item(&mut self, item: &mut gossamer_ast::Item) {
            let name = inline_module_name(item);
            self.module.extend(name.clone());
            collapse_item_bounds(item, self.scopes.modules_in(&self.module));
            walk_item_mut(self, item);
            if name.is_some() {
                self.module.pop();
            }
        }

        fn visit_expr(&mut self, expr: &mut Expr) {
            walk_expr_mut(self, expr);
            // `r.form_file(name)` is a request/multipart convenience that
            // composes the injected multipart parser, so it lowers to the
            // free wrapper `__gos_http_request_form_file(r, name)` rather
            // than a runtime method.
            if let ExprKind::MethodCall { name, args, .. } = &expr.kind
                && name.name.as_str() == "form_file"
                && args.len() == 1
            {
                rewrite_form_file_method(expr);
                return;
            }
            let scope = self.scopes.modules_in(&self.module);
            match &mut expr.kind {
                ExprKind::Call { callee, .. } => {
                    if let ExprKind::Path(path) = &mut callee.kind {
                        collapse_expr(path, scope);
                    }
                }
                ExprKind::Path(path) => collapse_expr(path, scope),
                ExprKind::Struct { path, .. } => collapse_expr(path, scope),
                _ => {}
            }
        }
        fn visit_type(&mut self, ty: &mut Type) {
            walk_type_mut(self, ty);
            if let TypeKind::Path(tp) = &mut ty.kind {
                let was_errors = tp.segments.first().is_some_and(|s| s.name.name == "errors");
                collapse_type(tp, self.scopes.modules_in(&self.module));
                if !was_errors && tp.segments.first().is_some_and(|s| s.name.name == "errors") {
                    self.respelled_errors.push(ty.id);
                }
            }
        }
        fn visit_pattern(&mut self, pattern: &mut gossamer_ast::Pattern) {
            walk_pattern_mut(self, pattern);
            if let Some(path) = pattern_type_path(pattern) {
                collapse_type(path, self.scopes.modules_in(&self.module));
            }
        }
    }
}

use struct_surface::{BareImportRewriter, Rewriter};

/// Redirects the user-facing stdlib struct surface
/// (`encoding::pem::decode(..)`, the `pem::Block { .. }` literal,
/// `pem::Block` type annotations) onto the injected real-struct
/// wrappers. Mirrors `rewrite_serde_generic_calls` but covers
/// multi-segment module paths in call, struct-literal, and type
/// positions.
pub fn rewrite_stdlib_struct_surface(sf: &mut SourceFile) {
    let scopes = ImportScopes::of(sf);
    let mut rewriter = Rewriter {
        scopes: &scopes,
        module: Vec::new(),
        respelled_errors: Vec::new(),
    };
    rewriter.visit_source_file(sf);
    sf.desugared_paths.append(&mut rewriter.respelled_errors);
    if scopes.wrappers.values().any(|bare| !bare.is_empty()) {
        BareImportRewriter {
            scopes: &scopes,
            module: Vec::new(),
        }
        .visit_source_file(sf);
    }
}

/// Spells the trait every `impl` implements as the injected stdlib declares
/// it (`impl sql::Driver for T` names `__gos_sql_Driver`), for a pass that
/// matches an impl to its trait by name before the full rewrite runs.
pub(crate) fn resolve_impl_trait_refs(sf: &mut SourceFile) {
    fn walk(items: &mut [gossamer_ast::Item], module: &mut Vec<String>, scopes: &ImportScopes) {
        for item in items {
            match &mut item.kind {
                gossamer_ast::ItemKind::Impl(decl) => {
                    if let Some(bound) = &mut decl.trait_ref {
                        collapse_type(&mut bound.path, scopes.modules_in(module));
                        bare_import_type(&mut bound.path, scopes.wrappers_in(module));
                    }
                }
                gossamer_ast::ItemKind::Mod(decl) => {
                    if let gossamer_ast::ModBody::Inline(inner) = &mut decl.body {
                        module.push(decl.name.name.clone());
                        walk(inner, module, scopes);
                        module.pop();
                    }
                }
                _ => {}
            }
        }
    }
    let scopes = ImportScopes::of(sf);
    walk(&mut sf.items, &mut Vec::new(), &scopes);
}

/// Defines a walk that calls `f` on every trait path an item names outside
/// type position: the trait an `impl` implements or a struct or enum lists, a
/// trait's supertraits and associated-type bounds, and the bounds of every
/// generic parameter and `where` clause of the item and its functions. One
/// definition gives the shared and the mutable walk.
macro_rules! item_bound_walk {
    ($name:ident, $($mut_:ident)?) => {
        fn $name(
            item: &$($mut_)? gossamer_ast::Item,
            f: &mut dyn FnMut(&$($mut_)? gossamer_ast::Path),
        ) {
            fn bounds_of(
                generics: &$($mut_)? gossamer_ast::Generics,
                where_clause: &$($mut_)? gossamer_ast::WhereClause,
                f: &mut dyn FnMut(&$($mut_)? gossamer_ast::Path),
            ) {
                for param in &$($mut_)? generics.params {
                    if let gossamer_ast::GenericParam::Type { bounds, .. } = param {
                        for bound in bounds {
                            f(&$($mut_)? bound.path);
                        }
                    }
                }
                for predicate in &$($mut_)? where_clause.predicates {
                    for bound in &$($mut_)? predicate.bounds {
                        f(&$($mut_)? bound.path);
                    }
                }
            }
            fn members(
                items: &$($mut_)? [gossamer_ast::ImplItem],
                f: &mut dyn FnMut(&$($mut_)? gossamer_ast::Path),
            ) {
                for member in items {
                    if let gossamer_ast::ImplItem::Fn(decl) = member {
                        bounds_of(&$($mut_)? decl.generics, &$($mut_)? decl.where_clause, f);
                    }
                }
            }
            fn listed(
                traits: &$($mut_)? [gossamer_ast::TraitBound],
                f: &mut dyn FnMut(&$($mut_)? gossamer_ast::Path),
            ) {
                for bound in traits {
                    f(&$($mut_)? bound.path);
                }
            }
            match &$($mut_)? item.kind {
                gossamer_ast::ItemKind::Impl(decl) => {
                    if let Some(bound) = &$($mut_)? decl.trait_ref {
                        f(&$($mut_)? bound.path);
                    }
                    bounds_of(&$($mut_)? decl.generics, &$($mut_)? decl.where_clause, f);
                    members(&$($mut_)? decl.items, f);
                }
                gossamer_ast::ItemKind::Fn(decl) => {
                    bounds_of(&$($mut_)? decl.generics, &$($mut_)? decl.where_clause, f);
                }
                gossamer_ast::ItemKind::Struct(decl) => {
                    bounds_of(&$($mut_)? decl.generics, &$($mut_)? decl.where_clause, f);
                    listed(&$($mut_)? decl.traits, f);
                    members(&$($mut_)? decl.items, f);
                }
                gossamer_ast::ItemKind::Enum(decl) => {
                    bounds_of(&$($mut_)? decl.generics, &$($mut_)? decl.where_clause, f);
                    listed(&$($mut_)? decl.traits, f);
                    members(&$($mut_)? decl.items, f);
                }
                gossamer_ast::ItemKind::Trait(decl) => {
                    bounds_of(&$($mut_)? decl.generics, &$($mut_)? decl.where_clause, f);
                    listed(&$($mut_)? decl.supertraits, f);
                    for member in &$($mut_)? decl.items {
                        match member {
                            gossamer_ast::TraitItem::Fn(decl) => {
                                bounds_of(&$($mut_)? decl.generics, &$($mut_)? decl.where_clause, f);
                            }
                            gossamer_ast::TraitItem::Type { bounds, .. } => listed(bounds, f),
                            gossamer_ast::TraitItem::Const { .. } => {}
                        }
                    }
                }
                _ => {}
            }
        }
    };
}

item_bound_walk!(for_each_item_bound, mut);
item_bound_walk!(each_item_bound,);

/// Collapses the stdlib traits an item names outside type position
/// (`impl os::fd::Descriptor for T`, `fn f<D: os::fd::Descriptor>`,
/// `struct Pool<D: sql::Driver>`).
fn collapse_item_bounds(
    item: &mut gossamer_ast::Item,
    scope: &std::collections::HashMap<String, String>,
) {
    for_each_item_bound(item, &mut |path| collapse_type(path, scope));
}

/// The name each trait path `item` names outside type position becomes once
/// [`collapse_item_bounds`] rewrites it: its first segment after collapsing.
fn item_bound_names(
    item: &gossamer_ast::Item,
    scope: &std::collections::HashMap<String, String>,
) -> Vec<String> {
    let mut out = Vec::new();
    each_item_bound(item, &mut |path| {
        let mut path = path.clone();
        collapse_type(&mut path, scope);
        out.extend(path.segments.first().map(|segment| segment.name.name.clone()));
    });
    out
}

/// The name of the inline module `item` declares, if it declares one.
fn inline_module_name(item: &gossamer_ast::Item) -> Option<String> {
    match &item.kind {
        gossamer_ast::ItemKind::Mod(decl)
            if matches!(decl.body, gossamer_ast::ModBody::Inline(_)) =>
        {
            Some(decl.name.name.clone())
        }
        _ => None,
    }
}

mod wrapper_names {
    use gossamer_ast::Visitor;
    use gossamer_ast::expr::{Expr, ExprKind};
    use gossamer_ast::ty::{Type, TypeKind, TypePath};
    use gossamer_ast::visitor::{
        walk_expr, walk_item, walk_path_expr, walk_pattern, walk_type, walk_type_path,
    };

    use super::{
        ImportScopes, bare_import_expr, bare_import_pattern, bare_import_type, collapse_expr,
        collapse_type, inline_module_name, pattern_type_path,
    };

    /// Collects the injected wrapper names a unit's paths become, module by
    /// module, for [`super::stdlib_wrapper_names`].
    pub(super) struct Names {
        pub(super) scopes: ImportScopes,
        pub(super) module: Vec<String>,
        pub(super) found: std::collections::HashSet<String>,
    }

    impl Names {
        fn note(&mut self, name: &str) {
            if name.starts_with("__gos_") && !self.found.contains(name) {
                self.found.insert(name.to_string());
            }
        }

        /// Whether the rewrite can change a path whose first segment is
        /// `first` and that has `len` segments.
        fn may_rewrite(&self, len: usize, first: &str) -> bool {
            len >= 2 || self.scopes.wrappers_in(&self.module).contains_key(first)
        }
    }

    impl Visitor for Names {
        fn visit_item(&mut self, item: &gossamer_ast::Item) {
            let name = inline_module_name(item);
            self.module.extend(name.clone());
            for bound in super::item_bound_names(item, self.scopes.modules_in(&self.module)) {
                self.note(&bound);
            }
            walk_item(self, item);
            if name.is_some() {
                self.module.pop();
            }
        }

        fn visit_expr(&mut self, expr: &Expr) {
            match &expr.kind {
                // `r.form_file(name)` becomes a call of the multipart wrapper
                // with the receiver and argument; the turbofish is dropped.
                ExprKind::MethodCall {
                    receiver,
                    name,
                    args,
                    ..
                } if name.name.as_str() == "form_file" && args.len() == 1 => {
                    self.visit_expr(receiver);
                    for arg in args {
                        self.visit_expr(arg);
                    }
                    self.note("__gos_http_request_form_file");
                }
                ExprKind::Path(path)
                    if self.may_rewrite(path.segments.len(), &path.segments[0].name.name) =>
                {
                    let mut path = path.clone();
                    collapse_expr(&mut path, self.scopes.modules_in(&self.module));
                    bare_import_expr(&mut path, self.scopes.wrappers_in(&self.module));
                    self.visit_path_expr(&path);
                }
                ExprKind::Struct {
                    path, fields, base, ..
                } if self.may_rewrite(path.segments.len(), &path.segments[0].name.name) => {
                    let mut path = path.clone();
                    collapse_expr(&mut path, self.scopes.modules_in(&self.module));
                    bare_import_expr(&mut path, self.scopes.wrappers_in(&self.module));
                    self.visit_path_expr(&path);
                    for field in fields {
                        if let Some(value) = &field.value {
                            self.visit_expr(value);
                        }
                    }
                    if let Some(base) = base {
                        self.visit_expr(base);
                    }
                }
                _ => walk_expr(self, expr),
            }
        }

        fn visit_type(&mut self, ty: &Type) {
            match &ty.kind {
                TypeKind::Path(path)
                    if self.may_rewrite(path.segments.len(), &path.segments[0].name.name) =>
                {
                    let mut path = path.clone();
                    collapse_type(&mut path, self.scopes.modules_in(&self.module));
                    bare_import_type(&mut path, self.scopes.wrappers_in(&self.module));
                    self.visit_type_path(&path);
                }
                _ => walk_type(self, ty),
            }
        }

        fn visit_pattern(&mut self, pattern: &gossamer_ast::Pattern) {
            let mut rewritten = pattern.clone();
            if let Some(path) = pattern_type_path(&mut rewritten)
                && self.may_rewrite(path.segments.len(), &path.segments[0].name.name)
            {
                collapse_type(path, self.scopes.modules_in(&self.module));
                bare_import_pattern(path, self.scopes.wrappers_in(&self.module));
                let path = path.clone();
                self.visit_type_path(&path);
            }
            walk_pattern(self, pattern);
        }

        fn visit_path_expr(&mut self, path: &gossamer_ast::PathExpr) {
            for segment in &path.segments {
                self.note(&segment.name.name);
            }
            walk_path_expr(self, path);
        }

        fn visit_type_path(&mut self, path: &TypePath) {
            for segment in &path.segments {
                self.note(&segment.name.name);
            }
            walk_type_path(self, path);
        }
    }

}

/// The injected wrapper names `sf` spells once
/// [`rewrite_stdlib_struct_surface`] has rewritten it, found without
/// rewriting it: each path the rewrite would change is rewritten alone, by
/// the same functions, and every other path is read as written.
fn stdlib_wrapper_names(sf: &SourceFile) -> std::collections::HashSet<String> {
    use gossamer_ast::Visitor;

    let mut names = wrapper_names::Names {
        scopes: ImportScopes::of(sf),
        module: Vec::new(),
        found: std::collections::HashSet::new(),
    };
    names.visit_source_file(sf);
    names.found
}

/// Desugars `xs.sort_by_key(f)` / `xs.sort_by_key_desc(f)` method calls into
/// `xs.sort_by(|a, b| { let ka = f(a); let kb = f(b); cmp })`, where `cmp`
/// orders by the key with `<`. Because the key is compared with the `<`
/// operator (which works on scalars, strings, and tuples on every tier),
/// multi-key sorting via a tuple key - `xs.sort_by_key(|e| (e.a, e.b))` -
/// works without pinning the key to `i64`. Source-to-source, so it compiles
/// bit-identically on all tiers.
use gossamer_ast::VisitorMut as _;
use gossamer_ast::expr::Expr as SbkExpr;
use gossamer_ast::expr::ExprKind as SbkExprKind;
use gossamer_ast::pattern::Pattern as SbkPattern;
use gossamer_ast::stmt::Stmt as SbkStmt;
use gossamer_lex::Span as SbkSpan;

// The comparator captures the key, and a `__gos_` name is a global that is
// never captured, so the key binding takes a local's prefix.
const SBK_KEY: &str = "__sbk_key";
const SBK_A: &str = "__gos_sbk_a";
const SBK_B: &str = "__gos_sbk_b";
const SBK_KA: &str = "__gos_sbk_ka";
const SBK_KB: &str = "__gos_sbk_kb";

/// AST builder for the `sort_by_key` desugar. Holds a fresh-id counter -
/// the checker records inferred types per `NodeId`, so every synthesized
/// node needs a unique id rather than `DUMMY`.
struct SbkBuilder {
    next: u32,
}

impl SbkBuilder {
    fn id(&mut self) -> NodeId {
        let id = NodeId::from_raw(self.next);
        self.next += 1;
        id
    }
    fn expr(&mut self, span: SbkSpan, kind: SbkExprKind) -> SbkExpr {
        SbkExpr {
            id: self.id(),
            span,
            kind,
        }
    }
    fn path(&mut self, name: &str, span: SbkSpan) -> SbkExpr {
        self.expr(
            span,
            SbkExprKind::Path(gossamer_ast::expr::PathExpr {
                segments: vec![gossamer_ast::expr::PathSegment::new(name)],
            }),
        )
    }
    fn int_lit(&mut self, n: i64, span: SbkSpan) -> SbkExpr {
        self.expr(
            span,
            SbkExprKind::Literal(gossamer_ast::expr::Literal::Int(n.to_string())),
        )
    }
    fn ident_pat(&mut self, name: &str, span: SbkSpan) -> SbkPattern {
        SbkPattern {
            id: self.id(),
            span,
            kind: gossamer_ast::pattern::PatternKind::Ident {
                mutability: gossamer_ast::common::Mutability::Immutable,
                name: gossamer_ast::Ident::new(name),
                subpattern: None,
            },
        }
    }
    fn let_stmt(&mut self, name: &str, init: SbkExpr, span: SbkSpan) -> SbkStmt {
        let pattern = self.ident_pat(name, span);
        SbkStmt::new(
            self.id(),
            span,
            gossamer_ast::stmt::StmtKind::Let {
                pattern,
                ty: None,
                init: Some(Box::new(init)),
            },
        )
    }
    fn block(&mut self, stmts: Vec<SbkStmt>, tail: SbkExpr, span: SbkSpan) -> SbkExpr {
        self.expr(
            span,
            SbkExprKind::Block(gossamer_ast::expr::Block {
                stmts,
                tail: Some(Box::new(tail)),
                synthetic: true,
                kind: gossamer_ast::BlockKind::Plain,
            }),
        )
    }
    /// `path(left) < path(right)`.
    fn cmp_paths(&mut self, left: &str, right: &str, span: SbkSpan) -> SbkExpr {
        let left_e = self.path(left, span);
        let right_e = self.path(right, span);
        self.expr(
            span,
            SbkExprKind::Binary {
                op: gossamer_ast::common::BinaryOp::Lt,
                lhs: Box::new(left_e),
                rhs: Box::new(right_e),
            },
        )
    }
    fn key_call(&mut self, arg_name: &str, span: SbkSpan) -> SbkExpr {
        let callee = self.path(SBK_KEY, span);
        let arg = self.path(arg_name, span);
        self.expr(
            span,
            SbkExprKind::Call {
                callee: Box::new(callee),
                args: vec![arg],
            },
        )
    }
    /// Deep-clones `body` with fresh node ids, renaming references to the key
    /// closure's parameter `param` to `to`. Inlining the key body (rather than
    /// capturing the key closure and calling it) sidesteps a native-tier
    /// quirk where a comparator that captures another closure and returns an
    /// aggregate key misbehaves when invoked through the sort callback ABI.
    fn clone_inline(&mut self, body: &SbkExpr, param: &str, to: &str) -> SbkExpr {
        let mut cloned = body.clone();
        SbkRenum { d: self, param, to }.visit_expr(&mut cloned);
        cloned
    }
    /// A key value read from the element named `to`: the body with a plain
    /// parameter renamed, or, for a pattern, `{ let <pattern> = to; body }`.
    fn inline_key(&mut self, body: &SbkExpr, param: &SbkKeyParam, to: &str) -> SbkExpr {
        match param {
            SbkKeyParam::Name(name) => self.clone_inline(body, name, to),
            SbkKeyParam::Pattern(pattern) => {
                let span = body.span;
                let mut pattern = pattern.clone();
                let mut value = body.clone();
                let mut renum = SbkRenum {
                    d: self,
                    param: "",
                    to: "",
                };
                renum.visit_pattern(&mut pattern);
                renum.visit_expr(&mut value);
                let element = self.path(to, span);
                let bind = SbkStmt::new(
                    self.id(),
                    span,
                    gossamer_ast::stmt::StmtKind::Let {
                        pattern,
                        ty: None,
                        init: Some(Box::new(element)),
                    },
                );
                self.block(vec![bind], value, span)
            }
        }
    }
    /// Builds the `|a, b| { let ka = ...; let kb = ...; cmp }` comparator that
    /// orders elements by their key with `<` (flipped for `desc`).
    fn comparator(
        &mut self,
        first_key: SbkStmt,
        second_key: SbkStmt,
        desc: bool,
        span: SbkSpan,
    ) -> SbkExpr {
        use gossamer_ast::expr::ClosureParam;
        let lt_forward = self.cmp_paths(SBK_KA, SBK_KB, span);
        let lt_backward = self.cmp_paths(SBK_KB, SBK_KA, span);
        let (first, second) = if desc {
            (lt_backward, lt_forward)
        } else {
            (lt_forward, lt_backward)
        };
        let one = self.int_lit(1, span);
        let zero = self.int_lit(0, span);
        let neg = self.int_lit(-1, span);
        let then_one = self.block(vec![], one, span);
        let then_zero = self.block(vec![], zero, span);
        let then_neg = self.block(vec![], neg, span);
        let inner_if = self.expr(
            span,
            SbkExprKind::If {
                condition: Box::new(second),
                then_branch: Box::new(then_one),
                else_branch: Some(Box::new(then_zero)),
            },
        );
        let if_chain = self.expr(
            span,
            SbkExprKind::If {
                condition: Box::new(first),
                then_branch: Box::new(then_neg),
                else_branch: Some(Box::new(inner_if)),
            },
        );
        let cmp_body = self.block(vec![first_key, second_key], if_chain, span);
        let pat_a = self.ident_pat(SBK_A, span);
        let pat_b = self.ident_pat(SBK_B, span);
        self.expr(
            span,
            SbkExprKind::Closure {
                params: vec![
                    ClosureParam {
                        pattern: pat_a,
                        ty: None,
                    },
                    ClosureParam {
                        pattern: pat_b,
                        ty: None,
                    },
                ],
                ret: None,
                body: Box::new(cmp_body),
            },
        )
    }
    /// Builds the `|a, b| { ... }` comparator from an inline-able key `body`,
    /// comparing element-wise so a tuple key with `Reverse(x)` members can mix
    /// ascending and descending. For each element (or the whole key when it is
    /// not a tuple literal): if it is `Reverse(inner)` the element is ordered
    /// descending; `desc` flips every element. Each element value is inlined
    /// (the key param substituted for `a` / `b`) and ordered with `<`, which
    /// works on scalars, strings, and tuples on every tier.
    fn element_wise_comparator(
        &mut self,
        body: &SbkExpr,
        param: &SbkKeyParam,
        desc: bool,
        span: SbkSpan,
    ) -> SbkExpr {
        use gossamer_ast::expr::ClosureParam;
        // Decompose a tuple-literal key into its elements; any other key is a
        // single element.
        let elems: Vec<SbkExpr> = match &body.kind {
            SbkExprKind::Tuple(es) => es.clone(),
            _ => vec![body.clone()],
        };
        let zero = self.int_lit(0, span);
        let mut chain = self.block(vec![], zero, span);
        for (i, elem) in elems.iter().enumerate().rev() {
            let (inner, reversed) = sbk_strip_reverse(elem);
            let flip = reversed ^ desc;
            let a_name = format!("__gos_sbk_a{i}");
            let b_name = format!("__gos_sbk_b{i}");
            let a_val = self.inline_key(inner, param, SBK_A);
            let b_val = self.inline_key(inner, param, SBK_B);
            let let_a = self.let_stmt(&a_name, a_val, span);
            let let_b = self.let_stmt(&b_name, b_val, span);
            // The "this element is less" direction: `a < b` ascending, or
            // `b < a` when this element is reversed.
            let (less, greater) = if flip {
                (
                    self.cmp_paths(&b_name, &a_name, span),
                    self.cmp_paths(&a_name, &b_name, span),
                )
            } else {
                (
                    self.cmp_paths(&a_name, &b_name, span),
                    self.cmp_paths(&b_name, &a_name, span),
                )
            };
            let neg = self.int_lit(-1, span);
            let one = self.int_lit(1, span);
            let then_neg = self.block(vec![], neg, span);
            let then_one = self.block(vec![], one, span);
            let greater_if = self.expr(
                span,
                SbkExprKind::If {
                    condition: Box::new(greater),
                    then_branch: Box::new(then_one),
                    else_branch: Some(Box::new(chain)),
                },
            );
            let less_if = self.expr(
                span,
                SbkExprKind::If {
                    condition: Box::new(less),
                    then_branch: Box::new(then_neg),
                    else_branch: Some(Box::new(greater_if)),
                },
            );
            chain = self.block(vec![let_a, let_b], less_if, span);
        }
        let pat_a = self.ident_pat(SBK_A, span);
        let pat_b = self.ident_pat(SBK_B, span);
        self.expr(
            span,
            SbkExprKind::Closure {
                params: vec![
                    ClosureParam {
                        pattern: pat_a,
                        ty: None,
                    },
                    ClosureParam {
                        pattern: pat_b,
                        ty: None,
                    },
                ],
                ret: None,
                body: Box::new(chain),
            },
        )
    }
    fn rewrite(&mut self, e: &mut SbkExpr, desc: bool) {
        let span = e.span;
        let SbkExprKind::MethodCall {
            receiver,
            name: written,
            name_span: written_span,
            mut args,
            ..
        } = std::mem::replace(&mut e.kind, SbkExprKind::Tuple(Vec::new()))
        else {
            return;
        };
        let key_fn = args.pop().expect("checked len == 1");
        // Inline a closure-literal key (`|e| body`, `|(_, n)| body`) through its
        // single parameter; non-closure keys (a fn name / variable) bind and
        // call.
        let inline_param = sbk_inline_param(&key_fn);
        let (outer_stmts, comparator) = if let Some(param) = inline_param {
            let body = match &key_fn.kind {
                SbkExprKind::Closure { body, .. } => body.clone(),
                _ => unreachable!("inline_param implies a closure"),
            };
            // Build a Reverse-aware element-wise comparator straight from the
            // key body: a tuple key compares lexicographically, with each
            // `Reverse(x)` element ordered descending (and the whole key
            // reversed for `sort_by_key_desc`).
            (
                Vec::new(),
                self.element_wise_comparator(&body, &param, desc, span),
            )
        } else {
            let let_key = self.let_stmt(SBK_KEY, key_fn, span);
            let call_a = self.key_call(SBK_A, span);
            let call_b = self.key_call(SBK_B, span);
            let first_key = self.let_stmt(SBK_KA, call_a, span);
            let second_key = self.let_stmt(SBK_KB, call_b, span);
            (
                vec![let_key],
                self.comparator(first_key, second_key, desc, span),
            )
        };
        let sort_call = self.expr(
            span,
            SbkExprKind::MethodCall {
                receiver,
                name: gossamer_ast::Ident::new("sort_by"),
                // The name the source wrote, so a diagnostic about this call
                // reports the spelling the reader can find in the file.
                name_span: written_span,
                desugared_from: Some(written),
                generics: Vec::new(),
                args: vec![comparator],
            },
        );
        e.kind = SbkExprKind::Block(gossamer_ast::expr::Block {
            stmts: outer_stmts,
            tail: Some(Box::new(sort_call)),
            synthetic: true,
            kind: gossamer_ast::BlockKind::Plain,
        });
    }
}

impl gossamer_ast::VisitorMut for SbkBuilder {
    fn visit_expr(&mut self, e: &mut SbkExpr) {
        gossamer_ast::visitor::walk_expr_mut(self, e);
        let SbkExprKind::MethodCall { name, args, .. } = &e.kind else {
            return;
        };
        let desc = match name.name.as_str() {
            "sort_by_key" => false,
            "sort_by_key_desc" => true,
            _ => return,
        };
        if args.len() == 1 {
            self.rewrite(e, desc);
        }
    }
}

/// Renumbers a cloned key body's node ids and renames its parameter.
struct SbkRenum<'a> {
    d: &'a mut SbkBuilder,
    param: &'a str,
    to: &'a str,
}

impl gossamer_ast::VisitorMut for SbkRenum<'_> {
    fn visit_expr(&mut self, e: &mut SbkExpr) {
        e.id = self.d.id();
        if let SbkExprKind::Path(p) = &mut e.kind
            && p.segments.len() == 1
            && p.segments[0].name.name == self.param
        {
            p.segments[0].name = gossamer_ast::Ident::new(self.to);
        }
        gossamer_ast::visitor::walk_expr_mut(self, e);
    }
    fn visit_pattern(&mut self, p: &mut SbkPattern) {
        p.id = self.d.id();
        gossamer_ast::visitor::walk_pattern_mut(self, p);
    }
    fn visit_stmt(&mut self, s: &mut SbkStmt) {
        s.id = self.d.id();
        gossamer_ast::visitor::walk_stmt_mut(self, s);
    }
}

/// If `e` is a `Reverse(inner)` call (the sort-key descending marker), returns
/// `(inner, true)`; otherwise `(e, false)`. `Reverse` is recognized only here,
/// inside a `sort_by_key` key, where it is stripped before the body is inlined -
/// so it never needs to be a real constructible type.
fn sbk_strip_reverse(e: &SbkExpr) -> (&SbkExpr, bool) {
    if let SbkExprKind::Call { callee, args } = &e.kind
        && args.len() == 1
        && let SbkExprKind::Path(p) = &callee.kind
        && p.segments.len() == 1
        && p.segments[0].name.name == "Reverse"
    {
        return (&args[0], true);
    }
    (e, false)
}

/// The one parameter of a closure-literal key the desugar inlines.
enum SbkKeyParam {
    /// A plain name, substituted where the body reads it.
    Name(String),
    /// A destructuring pattern (`|(_, n)|`), bound around each inlined value.
    Pattern(SbkPattern),
}

/// The single parameter of a closure-literal key, or `None`.
fn sbk_inline_param(key_fn: &SbkExpr) -> Option<SbkKeyParam> {
    let SbkExprKind::Closure { params, .. } = &key_fn.kind else {
        return None;
    };
    let [param] = params.as_slice() else {
        return None;
    };
    Some(match &param.pattern.kind {
        gossamer_ast::pattern::PatternKind::Ident {
            name,
            mutability: gossamer_ast::Mutability::Immutable,
            subpattern: None,
        } => SbkKeyParam::Name(name.name.as_str().to_owned()),
        _ => SbkKeyParam::Pattern(param.pattern.clone()),
    })
}

/// Desugars `xs.sort_by_key(f)` / `xs.sort_by_key_desc(f)` into
/// `xs.sort_by(|a, b| { let ka = f(a); let kb = f(b); cmp })`, ordering by the
/// key with `<`. Because keys are compared with the `<` operator (which works
/// on scalars, strings, and tuples on every tier), multi-key sorting via a
/// tuple key works without pinning the key to `i64`. A closure-literal key is
/// inlined (its param substituted); other keys are bound and called.
/// Source-to-source, so it compiles bit-identically on all tiers.
pub fn desugar_sort_by_key(sf: &mut SourceFile) {
    use gossamer_ast::VisitorMut;
    let mut builder = SbkBuilder {
        next: sf.next_node_id,
    };
    builder.visit_source_file(sf);
    sf.next_node_id = builder.next;
}

/// Fills in the type argument for a bare `from_json(...)` call when the
/// surrounding `let` annotation makes it unambiguous, so the turbofish is
/// optional: `let u: User = from_json(&t)?` is rewritten to carry
/// `from_json::<User>`, and `let u: Result<User, E> = from_json(&t)` to the
/// same. Runs before `rewrite_serde_generic_calls`, which then mangles the
/// now-explicit turbofish like any other. Only `from_json` is inferred (its
/// type is the binding's; `to_json`'s type lives in its argument).
pub fn infer_serde_turbofish(sf: &mut SourceFile) {
    use gossamer_ast::expr::ExprKind;
    use gossamer_ast::stmt::{Stmt, StmtKind};
    use gossamer_ast::visitor::walk_stmt_mut;
    use gossamer_ast::{Type, VisitorMut};

    fn result_ok_type(ty: &Type) -> Option<&Type> {
        let TypeKind::Path(tp) = &ty.kind else {
            return None;
        };
        let seg = tp.segments.last()?;
        if seg.name.name != "Result" {
            return None;
        }
        match seg.generics.first()? {
            GenericArg::Type(t) => Some(t),
            GenericArg::Const(_) => None,
        }
    }

    struct Inferrer {
        types: SerdeTypes,
        module: Vec<String>,
    }
    impl VisitorMut for Inferrer {
        fn visit_item(&mut self, item: &mut gossamer_ast::Item) {
            let name = inline_module_name(item);
            self.module.extend(name.clone());
            gossamer_ast::visitor::walk_item_mut(self, item);
            if name.is_some() {
                self.module.pop();
            }
        }

        fn visit_stmt(&mut self, stmt: &mut Stmt) {
            walk_stmt_mut(self, stmt);
            let StmtKind::Let {
                ty: Some(ty),
                init: Some(init),
                ..
            } = &mut stmt.kind
            else {
                return;
            };
            // `from_json(..)?` exposes the binding type directly; bare
            // `from_json(..)` exposes it through the `Result` ok-arm.
            let (call, target): (&mut gossamer_ast::expr::Expr, Type) = match &mut init.kind {
                ExprKind::Try(inner) => (inner.as_mut(), ty.clone()),
                ExprKind::Call { .. } => match result_ok_type(ty) {
                    Some(t) => {
                        let t = t.clone();
                        (init.as_mut(), t)
                    }
                    None => return,
                },
                _ => return,
            };
            let ExprKind::Call { callee, .. } = &mut call.kind else {
                return;
            };
            let ExprKind::Path(path) = &mut callee.kind else {
                return;
            };
            // `from_json(..)`, or a decode through any of the modules' paths.
            if self.types.names_own_module(&path.segments, &self.module) {
                return;
            }
            let Some((op, last)) = serde_call_op(&path.segments) else {
                return;
            };
            let infers = match op {
                None => path.segments[last].name.name == "from_json",
                Some(op) => matches!(op, "from_json" | "from_value" | "from_yaml" | "from_toml"),
            };
            let seg = &mut path.segments[last];
            if !infers || !seg.generics.is_empty() {
                return;
            }
            seg.generics.push(GenericArg::Type(target));
        }
    }
    let mut inferrer = Inferrer {
        types: SerdeTypes::of(sf),
        module: Vec::new(),
    };
    inferrer.visit_source_file(sf);
}

/// How a serde turbofish's target is coded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SerdeTarget {
    /// A non-generic struct or enum: the codec its synthesized stubs carry.
    Named(String),
    /// Any other type (`Vec<T>`, `Page<Item>`, `String`): a stub declared at
    /// the call, whose signature spells the type as the call wrote it.
    Site,
    /// A generic struct or enum named without its arguments.
    GenericBare,
}

/// What the program declares that a serde target can name.
pub(crate) struct SerdeTypes {
    symbols: std::collections::HashMap<String, String>,
    /// The codec symbol of every user struct and enum.
    user: std::collections::HashSet<String>,
    /// Those of them with type parameters.
    generic: std::collections::HashSet<String>,
    /// Those without type parameters whose fields reach one with them
    /// (`posts: Page<Post>`), directly or through another such type: the
    /// synthesized codecs cannot spell them, so a call codes them at its site.
    site_coded: std::collections::HashSet<String>,
    /// Every type alias's name.
    aliases: std::collections::HashSet<String>,
    /// The `::`-joined path of every inline module the program declares.
    modules: std::collections::HashSet<String>,
}

impl SerdeTypes {
    pub(crate) fn of(sf: &SourceFile) -> Self {
        let mut user = std::collections::HashSet::new();
        let mut generic = std::collections::HashSet::new();
        let mut modules = std::collections::HashSet::new();
        let symbols = serde_symbol_index(sf);
        // The types each non-generic struct or enum's fields name, by symbol.
        let mut reaches: Vec<(String, std::collections::HashSet<String>)> = Vec::new();
        for (module, item) in flatten_items_with_modules(&sf.items) {
            if let Some(name) = inline_module_name(item) {
                modules.insert(TyId::new(&module, &name).path);
                continue;
            }
            let (name, params, field_tys): (_, _, Vec<&gossamer_ast::Type>) = match &item.kind {
                ItemKind::Struct(decl) => (
                    &decl.name.name,
                    decl.generics.params.len(),
                    match &decl.body {
                        gossamer_ast::StructBody::Named(fields) => {
                            fields.iter().map(|f| &f.ty).collect()
                        }
                        gossamer_ast::StructBody::Tuple(fields) => {
                            fields.iter().map(|f| &f.ty).collect()
                        }
                        gossamer_ast::StructBody::Unit => Vec::new(),
                    },
                ),
                ItemKind::Enum(decl) => (
                    &decl.name.name,
                    decl.generics.params.len(),
                    decl.variants
                        .iter()
                        .flat_map(|v| match &v.body {
                            gossamer_ast::StructBody::Named(fields) => {
                                fields.iter().map(|f| &f.ty).collect::<Vec<_>>()
                            }
                            gossamer_ast::StructBody::Tuple(fields) => {
                                fields.iter().map(|f| &f.ty).collect::<Vec<_>>()
                            }
                            gossamer_ast::StructBody::Unit => Vec::new(),
                        })
                        .collect(),
                ),
                _ => continue,
            };
            let symbol = TyId::new(&module, name).symbol;
            if params > 0 {
                generic.insert(symbol.clone());
            } else {
                let named = field_tys
                    .iter()
                    .flat_map(|ty| type_paths(ty))
                    .map(|path| serde_symbol_for(&symbols, &module, &path.join("::")))
                    .collect();
                reaches.push((symbol.clone(), named));
            }
            user.insert(symbol);
        }
        let mut site_coded: std::collections::HashSet<String> = std::collections::HashSet::new();
        loop {
            let before = site_coded.len();
            for (symbol, named) in &reaches {
                if named
                    .iter()
                    .any(|n| generic.contains(n) || site_coded.contains(n))
                {
                    site_coded.insert(symbol.clone());
                }
            }
            if site_coded.len() == before {
                break;
            }
        }
        Self {
            symbols,
            user,
            generic,
            site_coded,
            aliases: alias_targets(&sf.items).into_keys().collect(),
            modules,
        }
    }

    /// Whether `path`, written in `module`, starts at a module the program
    /// declares there, so it names the program's own function rather than
    /// a standard-library one.
    pub(crate) fn names_own_module(
        &self,
        path: &[gossamer_ast::PathSegment],
        module: &[String],
    ) -> bool {
        let [head, _, ..] = path else {
            return false;
        };
        let mut scope = module.join("::");
        if !scope.is_empty() {
            scope.push_str("::");
        }
        scope.push_str(&head.name.name);
        self.modules.contains(&scope)
    }

    /// How the target `ty`, written in `module`, is coded.
    pub(crate) fn target(&self, ty: &gossamer_ast::Type, module: &str) -> SerdeTarget {
        let TypeKind::Path(tp) = &ty.kind else {
            return SerdeTarget::Site;
        };
        if tp.segments.iter().any(|segment| !segment.generics.is_empty()) {
            return SerdeTarget::Site;
        }
        let written: Vec<&str> = tp
            .segments
            .iter()
            .map(|segment| segment.name.name.as_str())
            .filter(|segment| !matches!(*segment, "crate" | "self" | "super" | "root"))
            .collect();
        let Some(last) = written.last() else {
            return SerdeTarget::Site;
        };
        let symbol = serde_symbol_for(&self.symbols, module, &written.join("::"));
        if !self.user.contains(&symbol) || self.aliases.contains(*last) && self.generic.contains(&symbol) {
            return SerdeTarget::Site;
        }
        if self.generic.contains(&symbol) {
            return SerdeTarget::GenericBare;
        }
        if self.site_coded.contains(&symbol) {
            return SerdeTarget::Site;
        }
        SerdeTarget::Named(symbol)
    }
}

/// The serde operation a call path names, and the index of its last
/// segment: `from_json` on its own, or a format module's spelling through
/// any of the module's paths (`json::decode`, `encoding::json::decode`,
/// `std::encoding::json::decode`). `None` for any other path.
fn serde_call_op(segments: &[gossamer_ast::PathSegment]) -> Option<(Option<&'static str>, usize)> {
    let names: Vec<&str> = segments.iter().map(|s| s.name.name.as_str()).collect();
    match names.as_slice() {
        [_] => Some((None, 0)),
        [head, tail] | ["encoding" | "std", head, tail] | ["std", "encoding", head, tail] => {
            crate::autoderive::qualified_serde_op(head, tail).map(|op| (Some(op), names.len() - 1))
        }
        _ => None,
    }
}

/// The type parameters `item` declares, with every one its methods declare
/// for an `impl`: a serde call inside names none of them.
fn item_type_params(item: &Item) -> Vec<String> {
    let names = |generics: &gossamer_ast::Generics| -> Vec<String> {
        generics
            .params
            .iter()
            .filter_map(|param| match param {
                gossamer_ast::GenericParam::Type { name, .. } => Some(name.name.clone()),
                _ => None,
            })
            .collect()
    };
    match &item.kind {
        ItemKind::Fn(decl) => names(&decl.generics),
        ItemKind::Impl(decl) => {
            let mut all = names(&decl.generics);
            for member in &decl.items {
                if let gossamer_ast::ImplItem::Fn(method) = member {
                    all.extend(names(&method.generics));
                }
            }
            all
        }
        _ => Vec::new(),
    }
}

/// Every path `ty` names, its own and its arguments', as written segments.
fn type_paths(ty: &gossamer_ast::Type) -> Vec<Vec<String>> {
    use gossamer_ast::Visitor;
    struct Paths(Vec<Vec<String>>);
    impl Visitor for Paths {
        fn visit_type_path(&mut self, path: &gossamer_ast::TypePath) {
            self.0.push(path.segments.iter().map(|s| s.name.name.clone()).collect());
            gossamer_ast::visitor::walk_type_path(self, path);
        }
    }
    let mut paths = Paths(Vec::new());
    paths.visit_type(ty);
    paths.0
}

/// The first type parameter of `scope` that `ty` names, alone or inside.
fn mentioned_type_param(ty: &gossamer_ast::Type, scope: &[&str]) -> Option<String> {
    type_paths(ty)
        .into_iter()
        .find_map(|path| match path.as_slice() {
            [only] if scope.contains(&only.as_str()) => Some(only.clone()),
            _ => None,
        })
}

/// `ty`'s spelling when it is one path, as the symbol index keys it.
fn written_path(ty: &gossamer_ast::Type) -> Option<String> {
    let TypeKind::Path(tp) = &ty.kind else {
        return None;
    };
    let written: Vec<&str> = tp
        .segments
        .iter()
        .map(|segment| segment.name.name.as_str())
        .filter(|segment| !matches!(*segment, "crate" | "self" | "super" | "root"))
        .collect();
    (!written.is_empty()).then(|| written.join("::"))
}

/// The placeholder a stub's signature names its target type with.
const STUB_TARGET: &str = "__GOS_SERDE_TARGET";

/// Gives every node of a parsed stub the call's span and a fresh id, and
/// puts the call's target type where the stub names its placeholder.
struct StubPlacer {
    span: Span,
    ty: Option<gossamer_ast::Type>,
}
impl gossamer_ast::visitor::VisitorMut for StubPlacer {
    fn visit_item(&mut self, item: &mut Item) {
        item.id = NodeId::DUMMY;
        item.span = self.span;
        gossamer_ast::visitor::walk_item_mut(self, item);
    }
    fn visit_stmt(&mut self, stmt: &mut gossamer_ast::Stmt) {
        stmt.id = NodeId::DUMMY;
        stmt.span = self.span;
        gossamer_ast::visitor::walk_stmt_mut(self, stmt);
    }
    fn visit_expr(&mut self, expr: &mut gossamer_ast::Expr) {
        expr.id = NodeId::DUMMY;
        expr.span = self.span;
        gossamer_ast::visitor::walk_expr_mut(self, expr);
    }
    fn visit_pattern(&mut self, pattern: &mut gossamer_ast::Pattern) {
        pattern.id = NodeId::DUMMY;
        pattern.span = self.span;
        gossamer_ast::visitor::walk_pattern_mut(self, pattern);
    }
    fn visit_type(&mut self, ty: &mut gossamer_ast::Type) {
        if let TypeKind::Path(tp) = &ty.kind
            && tp.segments.len() == 1
            && tp.segments[0].name.name == STUB_TARGET
            && let Some(target) = self.ty.take()
        {
            *ty = target;
            return;
        }
        ty.id = NodeId::DUMMY;
        ty.span = self.span;
        gossamer_ast::visitor::walk_type_mut(self, ty);
    }
}

/// The stub a serde call to a [`SerdeTarget::Site`] target calls, declared
/// beside the call: its signature names `ty` as the call wrote it, and the
/// HIR serde pass writes its body. Every node is the call's.
fn serde_site_stub(op: &str, name: &str, ty: gossamer_ast::Type, span: Span) -> Option<Item> {
    use gossamer_ast::visitor::VisitorMut;

    let signature = match op {
        "to_json" | "to_toml" | "to_yaml" => format!(
            "fn {name}(value: {STUB_TARGET}, sort: bool = false) -> Result<String, errors::Error>"
        ),
        "from_value" => {
            format!("fn {name}(value: json::Value) -> Result<{STUB_TARGET}, errors::Error>")
        }
        "from_toml" => format!("fn {name}(text: String) -> Result<{STUB_TARGET}, errors::Error>"),
        _ => format!(
            "fn {name}(text: String, duplicate_keys: i64 = 0) -> Result<{STUB_TARGET}, errors::Error>"
        ),
    };
    let source = format!("{signature} {{\n    panic(\"{op} is generated after checking\")\n}}\n");
    let (parsed, diags) = crate::parse_source_file(&source, span.file);
    if !diags.is_empty() {
        return None;
    }
    let mut item = parsed.items.into_iter().next()?;

    let mut place = StubPlacer { span, ty: Some(ty) };
    place.visit_item(&mut item);
    place.ty.is_none().then_some(item)
}

/// Rewrites every serde turbofish call (`from_json::<T>(s)`,
/// `json::decode::<T>(s)`, `json::from_value::<T>(v)`, ...) to the stub that
/// codes its target: the synthesized one of a named struct or enum, or one
/// declared beside the call for any other type.
pub fn rewrite_serde_generic_calls(sf: &mut SourceFile) {
    use gossamer_ast::VisitorMut;
    use gossamer_ast::expr::{Expr, ExprKind};
    use gossamer_ast::visitor::walk_expr_mut;

    struct Rewriter<'a> {
        types: &'a SerdeTypes,
        module: Vec<String>,
        /// The type parameters in scope, which no stub can name.
        params: Vec<Vec<String>>,
        sites: Vec<(Vec<String>, Item)>,
    }
    impl VisitorMut for Rewriter<'_> {
        fn visit_item(&mut self, item: &mut gossamer_ast::Item) {
            let name = inline_module_name(item);
            self.module.extend(name.clone());
            self.params.push(item_type_params(item));
            gossamer_ast::visitor::walk_item_mut(self, item);
            self.params.pop();
            if name.is_some() {
                self.module.pop();
            }
        }

        fn visit_expr(&mut self, expr: &mut Expr) {
            // Rewrite inner expressions first so nested serde calls
            // (e.g. an argument that is itself `to_json::<U>(x)`) are
            // handled before the enclosing call.
            walk_expr_mut(self, expr);
            let span = expr.span;
            let ExprKind::Call { callee, .. } = &mut expr.kind else {
                return;
            };
            let ExprKind::Path(path) = &mut callee.kind else {
                return;
            };
            // Bare `from_json::<T>(s)` or a format module's spelling
            // (`json::decode::<T>`, `yaml::from_yaml::<T>`) name the same
            // operation. The path is only rewritten once the call is known to
            // carry the one type argument that names its target.
            if self.types.names_own_module(&path.segments, &self.module) {
                return;
            }
            let Some((qualified_op, seg_idx)) = serde_call_op(&path.segments) else {
                return;
            };
            let seg = &path.segments[seg_idx];
            let op = qualified_op.unwrap_or(seg.name.name.as_str()).to_string();
            if !matches!(
                op.as_str(),
                "to_json" | "from_json" | "to_toml" | "from_toml" | "to_yaml" | "from_yaml"
                    | "from_value"
            ) || seg.generics.len() != 1
            {
                return;
            }
            let GenericArg::Type(ty) = &seg.generics[0] else {
                return;
            };
            let scope: Vec<&str> = self.params.iter().flatten().map(String::as_str).collect();
            if mentioned_type_param(ty, &scope).is_some() {
                return;
            }
            let module = self.module.join("::");
            let target = match self.types.target(ty, &module) {
                SerdeTarget::Named(symbol) if op != "from_value" => SerdeTarget::Named(symbol),
                SerdeTarget::GenericBare => return,
                _ => SerdeTarget::Site,
            };
            path.segments.drain(..seg_idx);
            let seg = &mut path.segments[0];
            if let SerdeTarget::Named(symbol) = target {
                seg.name.name = serde_fn(&op, &symbol);
                seg.generics.clear();
                return;
            }
            let GenericArg::Type(ty) = seg.generics.remove(0) else {
                return;
            };
            let name = format!("__gos_serde_{op}_site_{}", self.sites.len());
            let Some(stub) = serde_site_stub(&op, &name, ty, span) else {
                return;
            };
            seg.name.name = name;
            self.sites.push((self.module.clone(), stub));
        }
    }

    let types = SerdeTypes::of(sf);
    let mut rewriter = Rewriter {
        types: &types,
        module: Vec::new(),
        params: Vec::new(),
        sites: Vec::new(),
    };
    rewriter.visit_source_file(sf);
    for (module, stub) in rewriter.sites {
        if let Some(items) = module_items_mut(&mut sf.items, &module) {
            items.push(stub);
        }
    }
}


/// The codec symbol of the type a turbofish written in `module` names:
/// for a single name, the type the module imports or declares under it; for
/// a path, one through a module the writing module imports or declares under
/// its first segment; then the path as written; then a bare name only one
/// module declares.
pub(crate) fn serde_symbol_for(
    symbols: &std::collections::HashMap<String, String>,
    module: &str,
    written: &str,
) -> String {
    let written: Vec<&str> = written
        .split("::")
        .filter(|segment| !matches!(*segment, "crate" | "self" | "super" | "root"))
        .collect();
    let bare = written.last().copied().unwrap_or_default();
    let here = TyId::new(module, bare).path;
    let local = match written.as_slice() {
        [_] => symbols.get(&format!("{IMPORTED}{here}")).or_else(|| symbols.get(&here)),
        [head, rest @ ..] => symbols
            .get(&format!("{IMPORTED_MODULE}{}", TyId::new(module, head).path))
            .and_then(|home| symbols.get(&TyId::new(home, &rest.join("::")).path))
            .or_else(|| symbols.get(&TyId::new(module, &written.join("::")).path)),
        [] => None,
    };
    local
        .or_else(|| symbols.get(&written.join("::")))
        .or_else(|| symbols.get(bare))
        .map_or_else(|| bare.to_string(), Clone::clone)
}

/// Maps every spelling a turbofish may use for a user type onto the symbol
/// its synthesized serde functions carry. A bare name maps only when a
/// single module declares it; an ambiguous one is left out so the written
/// path (or an import) decides.
fn serde_symbol_index(sf: &SourceFile) -> std::collections::HashMap<String, String> {
    use std::collections::HashMap;

    let mut by_bare: HashMap<&str, Vec<String>> = HashMap::new();
    let mut out: HashMap<String, String> = HashMap::new();
    let mut modules: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (module, item) in flatten_items_with_modules(&sf.items) {
        if let Some(name) = inline_module_name(item) {
            modules.insert(TyId::new(&module, &name).path);
            continue;
        }
        let name = match &item.kind {
            ItemKind::Struct(decl) => &decl.name.name,
            ItemKind::Enum(decl) => &decl.name.name,
            _ => continue,
        };
        let ty = TyId::new(&module, name);
        out.insert(ty.path.clone(), ty.symbol.clone());
        by_bare.entry(name).or_default().push(ty.symbol);
    }
    for (bare, symbols) in by_bare {
        if let [only] = symbols.as_slice() {
            out.insert(bare.to_string(), only.clone());
        }
    }
    // A turbofish may spell a type through an alias. A transparent alias is
    // the type it names, and an opaque one serializes as its representation -
    // the rule its fields already follow - so both resolve to the target's
    // symbol. The chain bound keeps a cyclic alias from spinning here; the
    // checker is what reports the cycle (GT0024).
    let aliases = alias_targets(&sf.items);
    for name in aliases.keys() {
        let mut cursor = name.clone();
        for _ in 0..MAX_ALIAS_DEPTH {
            let Some(gossamer_ast::ty::TypeKind::Path(target)) =
                aliases.get(&cursor).map(|ty| &ty.kind)
            else {
                break;
            };
            let Some(leaf) = target.segments.last().map(|seg| seg.name.name.clone()) else {
                break;
            };
            // The whole path decides: another module may declare the same
            // last name.
            let path = target
                .segments
                .iter()
                .map(|seg| seg.name.name.as_str())
                .filter(|segment| !matches!(*segment, "crate" | "self" | "super" | "root"))
                .collect::<Vec<_>>()
                .join("::");
            if let Some(symbol) = out.get(&path).or_else(|| out.get(&leaf)).cloned() {
                out.entry(name.clone()).or_insert(symbol);
                break;
            }
            cursor = leaf;
        }
    }
    // A `use a::Point` (or `use a::{Point as P}`) makes the imported name
    // stand for that module's type at the turbofishes of the module that
    // wrote it, and a `use wings::{paginate}` makes `paginate` stand for that
    // module at the head of a path. Its path resolves from that module
    // outward, which covers `self`, `super`, and a dependency package's
    // `crate`.
    let mut imported = Vec::new();
    for decl in &sf.uses {
        let scope = decl.module.join("::");
        for (bound, target) in imported_type_paths(decl) {
            let found = (0..=decl.module.len()).rev().find_map(|depth| {
                let prefix = decl.module[..depth].join("::");
                out.get(&TyId::new(&prefix, &target).path)
            });
            if let Some(symbol) = found {
                imported.push((format!("{IMPORTED}{}", TyId::new(&scope, &bound).path), symbol.clone()));
                continue;
            }
            let home = (0..=decl.module.len()).rev().find_map(|depth| {
                let path = TyId::new(&decl.module[..depth].join("::"), &target).path;
                modules.contains(&path).then_some(path)
            });
            if let Some(home) = home {
                imported.push((format!("{IMPORTED_MODULE}{}", TyId::new(&scope, &bound).path), home));
            }
        }
    }
    out.extend(imported);
    out
}

// Keys an import under the module that wrote it, apart from type paths.
const IMPORTED: &str = "use:";

// Keys an imported module under the module that wrote the import; the value
// is the module's path, not a symbol.
const IMPORTED_MODULE: &str = "use-mod:";

/// `(bound name, `::`-joined target path)` for each name a `use` brings in.
fn imported_type_paths(decl: &gossamer_ast::UseDecl) -> Vec<(String, String)> {
    let gossamer_ast::UseTarget::Module(path) = &decl.target else {
        return Vec::new();
    };
    let base: Vec<&str> = path
        .segments
        .iter()
        .map(|segment| segment.name.as_str())
        .filter(|segment| !matches!(*segment, "crate" | "self" | "super" | "root"))
        .collect();
    let Some(entries) = &decl.list else {
        let bound = decl
            .alias
            .as_ref()
            .map(|a| a.name.clone())
            .or_else(|| base.last().map(|s| (*s).to_string()));
        return bound
            .map(|bound| vec![(bound, base.join("::"))])
            .unwrap_or_default();
    };
    entries
        .iter()
        .map(|entry| {
            let mut full = base.clone();
            full.extend(entry.prefix.iter().map(|s| s.name.as_str()));
            full.push(entry.name.name.as_str());
            let bound = entry
                .alias
                .as_ref()
                .map_or_else(|| entry.name.name.clone(), |a| a.name.clone());
            (bound, full.join("::"))
        })
        .collect()
}

/// Adds `use std::json` and `use std::errors` to the parsed source
/// if it has synthesized impl blocks that depend on them. Idempotent
/// - checks for existing imports before inserting.
pub fn inject_synthetic_uses(sf: &mut SourceFile, file: FileId) {
    // `arena { ... }` and `cohort { }` desugar to `runtime::` calls;
    // make the module available without requiring an explicit import.
    if uses_runtime_regions(sf) && !already_imports(&sf.uses, &["std", "runtime"]) {
        sf.uses.push(UseDecl::synthetic(
            Span::new(file, 0, 0),
            UseTarget::Module(ModulePath::from_names(["std", "runtime"])),
        ));
    }
    let counts_bits = sf.items.iter().any(|item| {
        matches!(&item.kind, ItemKind::Impl(decl)
            if decl.items.iter().any(crate::autoderive::primitive_surface::counts_bits))
    });
    if counts_bits {
        sf.uses.push(UseDecl {
            alias: Some(Ident::new(crate::autoderive::primitive_surface::BITS_ALIAS)),
            ..UseDecl::synthetic(
                Span::new(file, 0, 0),
                UseTarget::Module(ModulePath::from_names(["std", "math", "bits"])),
            )
        });
    }
    // A serde call's own stub sits in the call's module, so every module is
    // searched.
    let has_synth = flatten_items_with_modules(&sf.items).into_iter().any(|(_, item)| {
        matches!(&item.kind, ItemKind::Fn(decl) if decl.name.name.starts_with("__gos_"))
    });
    if !has_synth {
        return;
    }
    let dummy_span = Span::new(file, 0, 0);
    for segs in [
        // Canonical path (matches the manifest and docs); the bare
        // `std::json` spelling is an accepted alias but injecting it
        // alongside a user's `use std::encoding::json` made the two
        // look like rival modules.
        &["std", "encoding", "json"][..],
        &["std", "errors"][..],
        &["std", "encoding", "toml"][..],
        &["std", "encoding", "yaml"][..],
    ] {
        if !already_imports(&sf.uses, segs) {
            sf.uses.push(UseDecl::synthetic(
                dummy_span,
                UseTarget::Module(ModulePath::from_names(segs.iter().copied())),
            ));
        }
    }
    // The `__gos_term_*` wrappers restore the terminal through
    // `runtime::at_exit` and report `ffi::last_os_error`.
    let has_term = sf.items.iter().any(|item| {
        matches!(&item.kind, ItemKind::Fn(decl) if decl.name.name.starts_with("__gos_term_"))
    });
    if has_term {
        for segs in [&["std", "runtime"][..], &["std", "ffi"][..]] {
            if !already_imports(&sf.uses, segs) {
                sf.uses.push(UseDecl::synthetic(
                    dummy_span,
                    UseTarget::Module(ModulePath::from_names(segs.iter().copied())),
                ));
            }
        }
    }
    // `process::Stdio::File` carries an `fs::File`.
    let has_command = sf.items.iter().any(|item| {
        matches!(&item.kind, ItemKind::Fn(decl) if decl.name.name == "__gos_process_spawn_piped")
    });
    if has_command && !already_imports(&sf.uses, &["std", "fs"]) {
        sf.uses.push(UseDecl::synthetic(
            dummy_span,
            UseTarget::Module(ModulePath::from_names(["std", "fs"])),
        ));
    }
    // The `__gos_http_*` request/response-security wrappers compose http,
    // crypto, encoding, bytes, strings, and net::url primitives by their
    // qualified paths, so those modules must be in scope.
    let has_http_sec = sf.items.iter().any(|item| {
        matches!(&item.kind, ItemKind::Fn(decl) if decl.name.name.starts_with("__gos_http_"))
    });
    if has_http_sec {
        for segs in [
            &["std", "http"][..],
            &["std", "strings"][..],
            &["std", "crypto"][..],
            &["std", "encoding"][..],
            &["std", "bytes"][..],
            &["std", "net", "url"][..],
        ] {
            if !already_imports(&sf.uses, segs) {
                sf.uses.push(UseDecl::synthetic(
                    dummy_span,
                    UseTarget::Module(ModulePath::from_names(segs.iter().copied())),
                ));
            }
        }
    }
}

/// True when any expression in the file calls a `runtime::` entry that
/// a block desugar emits: the `arena { ... }` region pair, or the
/// `cohort { }` push / join / pop trio.
fn uses_runtime_regions(sf: &SourceFile) -> bool {
    use gossamer_ast::Visitor;
    use gossamer_ast::expr::{Expr, ExprKind};
    struct Finder {
        found: bool,
    }
    impl Visitor for Finder {
        fn visit_expr(&mut self, expr: &Expr) {
            if self.found {
                return;
            }
            if let ExprKind::Path(p) = &expr.kind
                && p.segments.len() == 2
                && p.segments[0].name.name == "runtime"
                && matches!(
                    p.segments[1].name.name.as_str(),
                    "arena_push"
                        | "arena_pop"
                        | "cohort_push"
                        | "cohort_join"
                        | "cohort_pop"
                        | "cohort_cancelled"
                        | "cohort_cancel"
                )
            {
                self.found = true;
                return;
            }
            gossamer_ast::visitor::walk_expr(self, expr);
        }
    }
    let mut f = Finder { found: false };
    for item in &sf.items {
        gossamer_ast::visitor::walk_item(&mut f, item);
        if f.found {
            return true;
        }
    }
    false
}

fn already_imports(uses: &[UseDecl], segs: &[&str]) -> bool {
    // A use binds its LAST segment (or alias / brace-list entries):
    // `use std::encoding::json` and the synthesized `use std::json`
    // both bind `json`, and injecting the second produces a duplicate
    // -import diagnostic on perfectly valid user code. Compare the
    // bound name, not the full path.
    let bound = segs.last().copied().unwrap_or_default();
    // The injected import sits at the unit root, where the generated code
    // that needs it is reached from; one hoisted out of a `mod` body binds
    // the name inside that module only.
    uses.iter().filter(|u| u.module.is_empty()).any(|u| {
        if let Some(alias) = &u.alias {
            return alias.name == bound;
        }
        if let Some(list) = &u.list {
            return list.iter().any(|e| {
                e.alias
                    .as_ref()
                    .map_or(e.name.name == bound, |a| a.name == bound)
            });
        }
        match &u.target {
            UseTarget::Module(p) => p.segments.last().is_some_and(|s| s.name == bound),
            UseTarget::Project { id, module } => match module {
                Some(p) => p.segments.last().is_some_and(|s| s.name == bound),
                None => id == bound,
            },
        }
    })
}

fn synth_is_empty(synth: &str) -> bool {
    !synth.contains("__gos_serde_")
}
