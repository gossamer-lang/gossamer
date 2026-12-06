//! Spellings the language standardizes on one form of: each finding names
//! the second spelling and carries the standard one as its rewrite.

use std::collections::HashSet;

use gossamer_ast::visitor::{Visitor, walk_expr, walk_stmt, walk_type};
use gossamer_ast::{
    BinaryOp, Expr, ExprKind, ItemKind, Literal, PatternKind, SourceFile, Stmt, StmtKind, UseTarget,
};
use gossamer_lex::Span;

/// `iter::` adapters and terminals that are the method of the same name on
/// their first argument: `iter::map(xs, f)` is `xs.map(f)`.
const ITER_METHOD_TWINS: &[&str] = &[
    "all",
    "any",
    "chain",
    "chunk_by",
    "chunks",
    "count",
    "count_by",
    "dedup",
    "enumerate",
    "filter",
    "filter_map",
    "find",
    "find_map",
    "flat_map",
    "flatten",
    "fold",
    "for_each",
    "map",
    "max",
    "max_by",
    "max_by_key",
    "min",
    "min_by",
    "min_by_key",
    "pairwise",
    "partition",
    "position",
    "product",
    "product_by",
    "reduce",
    "rev",
    "scan",
    "skip",
    "skip_while",
    "step_by",
    "sum",
    "sum_by",
    "take",
    "take_while",
    "unzip",
    "windows",
    "zip",
];

/// The collection types whose methods may be written `Type::method(value, ..)`.
const COLLECTION_TYPES: &[&str] = &[
    "Vec", "Map", "Set", "BTreeMap", "BTreeSet", "Deque", "Queue", "Stack", "MaxHeap", "MinHeap",
    "String",
];

/// Width past which a merged import is written one entry per line.
const IMPORT_LINE_WIDTH: usize = 100;

/// One second spelling and the standard one that replaces it.
pub(crate) struct Respelling {
    pub(crate) span: Span,
    pub(crate) message: String,
    pub(crate) help: String,
    pub(crate) replacement: Option<String>,
}

/// The findings of the one-way lint `id` in `sf`, or `None` for an id this
/// module does not own.
pub(crate) fn find(id: &str, sf: &SourceFile, src: &str) -> Option<Vec<Respelling>> {
    let kind = match id {
        "iter_function" => Kind::IterFunction,
        "min_max_function" => Kind::MinMaxFunction,
        "json_alias" => Kind::JsonAlias,
        "empty_collection_new" => Kind::EmptyCollectionNew,
        "qualified_method_call" => Kind::QualifiedMethodCall,
        "counter_insert" => Kind::CounterInsert,
        "field_shorthand" => Kind::FieldShorthand,
        "str_type" => Kind::StrType,
        "split_imports" => return Some(split_imports(sf, src)),
        "removed_std_item" => Kind::RemovedStdItem,
        _ => return None,
    };
    let mut finder = Finder {
        kind,
        src,
        std_paths: std_path_bindings(sf),
        bindings: StdBindings::of(sf),
        declared: declared_names(sf),
        reported: Vec::new(),
        out: Vec::new(),
    };
    finder.visit_source_file(sf);
    Some(finder.out)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    IterFunction,
    MinMaxFunction,
    JsonAlias,
    EmptyCollectionNew,
    QualifiedMethodCall,
    CounterInsert,
    FieldShorthand,
    StrType,
    RemovedStdItem,
}

/// The local names a file's imports bind to the std modules these lints
/// recognise.
struct StdBindings {
    iter: HashSet<String>,
    math: HashSet<String>,
    json: HashSet<String>,
    toml: HashSet<String>,
    yaml: HashSet<String>,
}

impl StdBindings {
    fn of(sf: &SourceFile) -> Self {
        let mut bindings = Self {
            iter: HashSet::new(),
            math: HashSet::new(),
            json: HashSet::new(),
            toml: HashSet::new(),
            yaml: HashSet::new(),
        };
        for decl in &sf.uses {
            let UseTarget::Module(path) = &decl.target else {
                continue;
            };
            let base: Vec<&str> = path.segments.iter().map(|s| s.name.as_str()).collect();
            let mut bind = |full: Vec<&str>, bound: &str| match full.as_slice() {
                ["std", "iter"] => {
                    bindings.iter.insert(bound.to_string());
                }
                ["std", "math"] => {
                    bindings.math.insert(bound.to_string());
                }
                ["std", "encoding", "json"] => {
                    bindings.json.insert(bound.to_string());
                }
                ["std", "encoding", "toml"] => {
                    bindings.toml.insert(bound.to_string());
                }
                ["std", "encoding", "yaml"] => {
                    bindings.yaml.insert(bound.to_string());
                }
                _ => {}
            };
            match &decl.list {
                Some(entries) => {
                    for entry in entries {
                        let mut full = base.clone();
                        full.extend(entry.prefix.iter().map(|s| s.name.as_str()));
                        full.push(entry.name.name.as_str());
                        let bound = entry.alias.as_ref().unwrap_or(&entry.name);
                        bind(full, bound.name.as_str());
                    }
                }
                None => {
                    if let Some(last) = decl
                        .alias
                        .as_ref()
                        .map(|a| a.name.as_str())
                        .or(base.last().copied())
                    {
                        bind(base.clone(), last);
                    }
                }
            }
        }
        bindings
    }
}

/// The names the file declares itself (functions, types, and `let`
/// bindings anywhere), which a std spelling of the same name defers to.
fn declared_names(sf: &SourceFile) -> HashSet<String> {
    struct Names(HashSet<String>);
    impl Visitor for Names {
        fn visit_item(&mut self, item: &gossamer_ast::Item) {
            match &item.kind {
                ItemKind::Fn(decl) => {
                    self.0.insert(decl.name.name.clone());
                }
                ItemKind::Struct(decl) => {
                    self.0.insert(decl.name.name.clone());
                }
                ItemKind::Enum(decl) => {
                    self.0.insert(decl.name.name.clone());
                }
                _ => {}
            }
            gossamer_ast::visitor::walk_item(self, item);
        }
        fn visit_pattern(&mut self, pattern: &gossamer_ast::Pattern) {
            if let PatternKind::Ident { name, .. } = &pattern.kind {
                self.0.insert(name.name.clone());
            }
            gossamer_ast::visitor::walk_pattern(self, pattern);
        }
    }
    let mut names = Names(HashSet::new());
    names.visit_source_file(sf);
    names.0
}

struct Finder<'a> {
    kind: Kind,
    src: &'a str,
    /// Each name the file's `use std::..` imports bind, with the std path it
    /// names.
    std_paths: Vec<(String, String)>,
    bindings: StdBindings,
    declared: HashSet<String>,
    /// Spans already reported, whose insides a rewrite of the whole covers.
    reported: Vec<Span>,
    out: Vec<Respelling>,
}

fn text(src: &str, span: Span) -> &str {
    src.get(span.start as usize..span.end as usize)
        .unwrap_or("")
}

/// Whether `expr` can take a method call written straight after it.
fn is_postfix_operand(expr: &Expr) -> bool {
    matches!(
        &expr.kind,
        ExprKind::Path(_)
            | ExprKind::Call { .. }
            | ExprKind::MethodCall { .. }
            | ExprKind::FieldAccess { .. }
            | ExprKind::Index { .. }
            | ExprKind::Array(_)
            | ExprKind::Struct { .. }
            | ExprKind::Tuple(_)
            | ExprKind::Literal(Literal::Int(_) | Literal::Float(_) | Literal::String(_))
    )
}

impl Finder<'_> {
    fn covered(&self, span: Span) -> bool {
        self.reported.iter().any(|outer| {
            outer.file == span.file && outer.start <= span.start && span.end <= outer.end
        })
    }

    fn report(&mut self, span: Span, message: String, help: String, replacement: Option<String>) {
        if self.covered(span) {
            return;
        }
        self.reported.push(span);
        self.out.push(Respelling {
            span,
            message,
            help,
            replacement,
        });
    }

    /// `expr` written as the receiver of a method call: its standard
    /// spelling when it has one, else its own text, parenthesised where a
    /// method call cannot follow it directly.
    fn receiver(&self, expr: &Expr) -> String {
        if !self.src.is_empty()
            && let Some(rewritten) = self.iter_rewrite(expr)
        {
            return rewritten;
        }
        if let Some(rewritten) = self.removed_rewrite(expr) {
            return rewritten;
        }
        let own = self.expr_text(expr);
        if is_postfix_operand(expr) {
            own
        } else {
            format!("({own})")
        }
    }

    fn args_text(&self, args: &[Expr]) -> String {
        args.iter()
            .map(|arg| {
                self.removed_rewrite(arg)
                    .unwrap_or_else(|| self.expr_text(arg))
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// `expr` as the source spells it, or as the printer renders it when the
    /// pass runs without the source text.
    fn expr_text(&self, expr: &Expr) -> String {
        if self.src.is_empty() {
            let mut printer = gossamer_ast::Printer::new();
            printer.print_expr(expr);
            printer.finish()
        } else {
            text(self.src, expr.span).to_string()
        }
    }

    /// The `iter::` function a path names, when it names one through the
    /// file's own import of `std::iter` (or the full `std::iter::` path).
    fn iter_function<'p>(&self, path: &'p gossamer_ast::PathExpr) -> Option<&'p str> {
        match path.segments.as_slice() {
            [module, name] if self.bindings.iter.contains(module.name.name.as_str()) => {
                Some(name.name.name.as_str())
            }
            [std, module, name] if std.name.name == "std" && module.name.name == "iter" => {
                Some(name.name.name.as_str())
            }
            _ => None,
        }
    }

    /// The method-chain spelling of an `iter::` call or a `|>` pipe into
    /// one, or `None` when `expr` is neither.
    fn iter_rewrite(&self, expr: &Expr) -> Option<String> {
        match &expr.kind {
            ExprKind::Call { callee, args } => {
                let ExprKind::Path(path) = &callee.kind else {
                    return None;
                };
                let name = self.iter_function(path)?;
                if path.segments.iter().any(|s| !s.generics.is_empty()) {
                    return None;
                }
                match (name, args.as_slice()) {
                    ("range", [lo, hi]) => Some(format!(
                        "({}..{}).collect()",
                        text(self.src, lo.span),
                        text(self.src, hi.span)
                    )),
                    ("range_inclusive", [lo, hi]) => Some(format!(
                        "({}..={}).collect()",
                        text(self.src, lo.span),
                        text(self.src, hi.span)
                    )),
                    (name, [data, rest @ ..]) if ITER_METHOD_TWINS.contains(&name) => Some(
                        format!("{}.{name}({})", self.receiver(data), self.args_text(rest)),
                    ),
                    _ => None,
                }
            }
            ExprKind::Binary {
                op: BinaryOp::PipeGt,
                lhs,
                rhs,
            } => self.pipe_rewrite(lhs, rhs),
            _ => None,
        }
    }

    /// `lhs |> iter::name` and `lhs |> |v| iter::name(v, ..)` as
    /// `lhs.name(..)`.
    fn pipe_rewrite(&self, lhs: &Expr, rhs: &Expr) -> Option<String> {
        match &rhs.kind {
            ExprKind::Path(path) => {
                let name = self.iter_function(path)?;
                ITER_METHOD_TWINS
                    .contains(&name)
                    .then(|| format!("{}.{name}()", self.receiver(lhs)))
            }
            ExprKind::Closure { params, body, .. } => {
                let [param] = params.as_slice() else {
                    return None;
                };
                let PatternKind::Ident { name: bound, .. } = &param.pattern.kind else {
                    return None;
                };
                let ExprKind::Call { callee, args } = &body.kind else {
                    return None;
                };
                let ExprKind::Path(path) = &callee.kind else {
                    return None;
                };
                let name = self.iter_function(path)?;
                let [data, rest @ ..] = args.as_slice() else {
                    return None;
                };
                let names_bound = |expr: &Expr| {
                    matches!(&expr.kind, ExprKind::Path(p)
                        if p.segments.len() == 1 && p.segments[0].name.name == bound.name)
                };
                if !names_bound(data)
                    || !ITER_METHOD_TWINS.contains(&name)
                    || rest.iter().any(|arg| mentions(arg, &bound.name))
                {
                    return None;
                }
                Some(format!(
                    "{}.{name}({})",
                    self.receiver(lhs),
                    self.args_text(rest)
                ))
            }
            _ => None,
        }
    }

    fn check_iter(&mut self, expr: &Expr) {
        if let Some(rewritten) = self.iter_rewrite(expr) {
            self.report(
                expr.span,
                "this `iter::` call is the method of the same name on its data".to_string(),
                format!("write it as a method call: `{rewritten}`"),
                Some(rewritten),
            );
        }
    }

    fn check_min_max(&mut self, expr: &Expr) {
        let ExprKind::Call { callee, args } = &expr.kind else {
            return;
        };
        let ExprKind::Path(path) = &callee.kind else {
            return;
        };
        let name = match path.segments.as_slice() {
            [module, name] if self.bindings.math.contains(module.name.name.as_str()) => {
                name.name.name.as_str()
            }
            [name] if !self.declared.contains(name.name.name.as_str()) => name.name.name.as_str(),
            _ => return,
        };
        let rewritten = match (name, args.as_slice()) {
            ("max" | "min", [items]) if path.segments.len() == 1 => {
                format!("{}.{name}()", self.receiver(items))
            }
            ("max" | "min", [a, b]) => {
                format!("{}.{name}({})", self.receiver(a), text(self.src, b.span))
            }
            ("clamp", [value, lo, hi]) if path.segments.len() == 1 => format!(
                "{}.clamp({}, {})",
                self.receiver(value),
                text(self.src, lo.span),
                text(self.src, hi.span)
            ),
            _ => return,
        };
        self.report(
            expr.span,
            format!("`{name}` is a method of the value it bounds"),
            format!("write `{rewritten}`, which works on every number type"),
            Some(rewritten),
        );
    }

    fn check_json(&mut self, expr: &Expr) {
        let ExprKind::Call { callee, args } = &expr.kind else {
            return;
        };
        let ExprKind::Path(path) = &callee.kind else {
            return;
        };
        let [segment] = path.segments.as_slice() else {
            return;
        };
        let name = segment.name.name.as_str();
        let (format, standard) = match name {
            "to_json" => ("json", "encode"),
            "from_json" => ("json", "decode"),
            "to_toml" => ("toml", "encode"),
            "from_toml" => ("toml", "decode"),
            "to_yaml" => ("yaml", "encode"),
            "from_yaml" => ("yaml", "decode"),
            _ => return,
        };
        if self.declared.contains(name) {
            return;
        }
        // The turbofish, as written, follows the name.
        let callee_text = text(self.src, callee.span);
        let turbofish = callee_text.strip_prefix(name).unwrap_or("");
        let bound = match format {
            "json" => &self.bindings.json,
            "toml" => &self.bindings.toml,
            _ => &self.bindings.yaml,
        };
        let module = bound.iter().min().cloned();
        let replacement = module
            .as_ref()
            .map(|module| format!("{module}::{standard}{turbofish}({})", self.args_text(args)));
        let help = match &module {
            Some(module) => format!("write `{module}::{standard}{turbofish}(..)`"),
            None => format!(
                "add `use std::encoding::{format}` and write `{format}::{standard}{turbofish}(..)`"
            ),
        };
        self.report(
            expr.span,
            format!("`{name}` is another name for `{format}::{standard}`"),
            help,
            replacement,
        );
    }

    fn check_empty_new(&mut self, expr: &Expr) {
        let ExprKind::Call { callee, args } = &expr.kind else {
            return;
        };
        let ExprKind::Path(path) = &callee.kind else {
            return;
        };
        let [owner, method] = path.segments.as_slice() else {
            return;
        };
        if !args.is_empty()
            || method.name.name != "new"
            || !owner.generics.is_empty()
            || !method.generics.is_empty()
            || self.declared.contains(owner.name.name.as_str())
        {
            return;
        }
        let literal = match owner.name.name.as_str() {
            "Vec" => "#[]",
            "Map" => "{}",
            "Set" => "#{}",
            _ => return,
        };
        // `{}` is also an empty block, which is what the parser reads at a
        // block's tail or as a statement; there `Map::new()` is the spelling.
        if literal == "{}" && !empty_braces_read_as_map(self.src, expr.span) {
            return;
        }
        self.report(
            expr.span,
            format!("an empty `{}` has a literal", owner.name.name),
            format!("write `{literal}`"),
            Some(literal.to_string()),
        );
    }

    fn check_qualified(&mut self, expr: &Expr) {
        let ExprKind::Call { callee, args } = &expr.kind else {
            return;
        };
        let ExprKind::Path(path) = &callee.kind else {
            return;
        };
        let [owner, method] = path.segments.as_slice() else {
            return;
        };
        let (owner_name, method_name) = (owner.name.name.as_str(), method.name.name.as_str());
        let Some((receiver, rest)) = args.split_first() else {
            return;
        };
        if !COLLECTION_TYPES.contains(&owner_name)
            || self.declared.contains(owner_name)
            || !owner.generics.is_empty()
            || method_name.starts_with("new")
            || method_name.starts_with("with")
            || method_name.starts_with("from")
            || method_name == "default"
        {
            return;
        }
        let turbofish = if method.generics.is_empty() {
            String::new()
        } else {
            let callee_text = text(self.src, callee.span);
            callee_text
                .find("::<")
                .map(|at| callee_text[at..].to_string())
                .unwrap_or_default()
        };
        let rewritten = format!(
            "{}.{method_name}{turbofish}({})",
            self.receiver(receiver),
            self.args_text(rest)
        );
        self.report(
            expr.span,
            format!(
                "`{owner_name}::{method_name}(value, ..)` is the method `value.{method_name}(..)`"
            ),
            format!("write `{rewritten}`"),
            Some(rewritten),
        );
    }

    /// `m.insert(k, m.get_or(k, 0) + by)` written as a statement.
    fn check_counter_insert(&mut self, stmt: &Stmt) {
        if let StmtKind::Expr { expr, .. } = &stmt.kind {
            self.check_counter_expr(expr);
        }
    }

    /// The tail of a function that answers nothing discards its value as a
    /// statement does.
    fn check_counter_tail(&mut self, decl: &gossamer_ast::FnDecl) {
        if decl.ret.is_some() {
            return;
        }
        if let Some(body) = &decl.body
            && let ExprKind::Block(block) = &body.kind
            && let Some(tail) = &block.tail
        {
            self.check_counter_expr(tail);
        }
    }

    fn check_counter_expr(&mut self, expr: &Expr) {
        let ExprKind::MethodCall {
            receiver,
            name,
            args,
            ..
        } = &expr.kind
        else {
            return;
        };
        let [key, value] = args.as_slice() else {
            return;
        };
        let ExprKind::Binary {
            op: BinaryOp::Add,
            lhs,
            rhs: by,
        } = &value.kind
        else {
            return;
        };
        let ExprKind::MethodCall {
            receiver: read_map,
            name: read,
            args: read_args,
            ..
        } = &lhs.kind
        else {
            return;
        };
        let [
            read_key,
            Expr {
                kind: ExprKind::Literal(Literal::Int(zero)),
                ..
            },
        ] = read_args.as_slice()
        else {
            return;
        };
        let same = |a: &Expr, b: &Expr| {
            is_place(a) && is_place(b) && text(self.src, a.span) == text(self.src, b.span)
        };
        if name.name != "insert"
            || read.name != "get_or"
            || zero != "0"
            || !same(receiver, read_map)
            || !same(key, read_key)
        {
            return;
        }
        let map = text(self.src, receiver.span);
        let key = text(self.src, key.span);
        let rewritten = match &by.kind {
            ExprKind::Literal(Literal::Int(one)) if one == "1" => format!("{map}.inc({key})"),
            _ => format!("{map}.inc({key}, {})", text(self.src, by.span)),
        };
        self.report(
            expr.span,
            "this `insert` of the count read with `get_or` plus an amount is a counter".to_string(),
            format!("write `{rewritten}`, which reads and writes the entry once"),
            Some(rewritten),
        );
    }

    fn check_field_shorthand(&mut self, expr: &Expr) {
        let ExprKind::Struct { fields, .. } = &expr.kind else {
            return;
        };
        for field in fields {
            let Some(value) = &field.value else {
                continue;
            };
            let ExprKind::Path(path) = &value.kind else {
                continue;
            };
            let [segment] = path.segments.as_slice() else {
                continue;
            };
            if field.shorthand
                || !segment.generics.is_empty()
                || segment.name.name != field.name.name
            {
                continue;
            }
            // The field's own name and its `:` lie just before the value.
            let before = &self.src[..value.span.start as usize];
            let Some(colon) = before.trim_end().strip_suffix(':') else {
                continue;
            };
            let Some(head) = colon.trim_end().strip_suffix(field.name.name.as_str()) else {
                continue;
            };
            let start = u32::try_from(head.len()).unwrap_or(value.span.start);
            let span = Span::new(value.span.file, start, value.span.end);
            let name = field.name.name.clone();
            self.report(
                span,
                format!("`{name}: {name}` fills the field from the binding of its name"),
                format!("write `{name}`"),
                Some(name.clone()),
            );
        }
    }
}

/// Whether `expr` names a place: a binding, or a field or element of one.
fn is_place(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Path(_) | ExprKind::Literal(_) => true,
        ExprKind::FieldAccess { receiver, .. } => is_place(receiver),
        ExprKind::Index { base, index } => is_place(base) && is_place(index),
        _ => false,
    }
}

/// Whether `expr` reads the binding `name` anywhere.
fn mentions(expr: &Expr, name: &str) -> bool {
    struct Mentions<'n> {
        name: &'n str,
        found: bool,
    }
    impl Visitor for Mentions<'_> {
        fn visit_expr(&mut self, expr: &Expr) {
            if let ExprKind::Path(path) = &expr.kind
                && path.segments.len() == 1
                && path.segments[0].name.name == self.name
            {
                self.found = true;
            }
            walk_expr(self, expr);
        }
    }
    let mut visitor = Mentions { name, found: false };
    visitor.visit_expr(expr);
    visitor.found
}

impl Visitor for Finder<'_> {
    fn visit_item(&mut self, item: &gossamer_ast::Item) {
        if self.kind == Kind::CounterInsert {
            match &item.kind {
                gossamer_ast::ItemKind::Fn(decl) => self.check_counter_tail(decl),
                gossamer_ast::ItemKind::Impl(decl) => {
                    for member in &decl.items {
                        if let gossamer_ast::ImplItem::Fn(method) = member {
                            self.check_counter_tail(method);
                        }
                    }
                }
                _ => {}
            }
        }
        gossamer_ast::visitor::walk_item(self, item);
    }

    fn visit_stmt(&mut self, stmt: &Stmt) {
        if self.kind == Kind::CounterInsert {
            self.check_counter_insert(stmt);
        }
        walk_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &Expr) {
        match self.kind {
            Kind::IterFunction => self.check_iter(expr),
            Kind::MinMaxFunction => self.check_min_max(expr),
            Kind::JsonAlias => self.check_json(expr),
            Kind::EmptyCollectionNew => self.check_empty_new(expr),
            Kind::QualifiedMethodCall => self.check_qualified(expr),
            Kind::FieldShorthand => self.check_field_shorthand(expr),
            Kind::RemovedStdItem => self.check_removed(expr),
            Kind::CounterInsert | Kind::StrType => {}
        }
        walk_expr(self, expr);
    }

    fn visit_type(&mut self, ty: &gossamer_ast::Type) {
        match self.kind {
            Kind::RemovedStdItem => self.check_removed_type(ty),
            Kind::StrType => self.check_str_type(ty),
            _ => {}
        }
        walk_type(self, ty);
    }
}

/// Each name a file's `use std::..` declarations bind, with the full std path
/// it names: `use std::{strings, option::map as omap}` binds `strings` to
/// `std::strings` and `omap` to `std::option::map`.
fn std_path_bindings(sf: &SourceFile) -> Vec<(String, String)> {
    let mut out = vec![("std".to_string(), "std".to_string())];
    for decl in &sf.uses {
        let UseTarget::Module(path) = &decl.target else {
            continue;
        };
        let base: Vec<&str> = path.segments.iter().map(|s| s.name.as_str()).collect();
        if base.first() != Some(&"std") {
            continue;
        }
        if let Some(entries) = &decl.list {
            for entry in entries {
                let mut full = base.clone();
                full.extend(entry.prefix.iter().map(|s| s.name.as_str()));
                full.push(entry.name.name.as_str());
                let bound = entry.alias.as_ref().unwrap_or(&entry.name);
                out.push((bound.name.clone(), full.join("::")));
            }
        } else {
            let bound = decl
                .alias
                .as_ref()
                .map(|a| a.name.clone())
                .or_else(|| base.last().map(|last| (*last).to_string()));
            if let Some(bound) = bound {
                out.push((bound, base.join("::")));
            }
        }
    }
    out
}

impl Finder<'_> {
    /// The full std path `path` names through the file's imports, or `None`
    /// for a path that does not start at a std import.
    fn std_path(&self, path: &gossamer_ast::PathExpr) -> Option<String> {
        let names: Vec<&str> = path.segments.iter().map(|s| s.name.name.as_str()).collect();
        self.std_names_path(&names)
    }

    /// The full std path the written segments `names` name through the
    /// file's imports, or `None` when they do not start at a std import.
    fn std_names_path(&self, names: &[&str]) -> Option<String> {
        let (head, rest) = names.split_first()?;
        let (_, base) = self.std_paths.iter().find(|(name, _)| name == head)?;
        if self.declared.contains(*head) && base != "std" {
            return None;
        }
        let mut full = base.clone();
        for segment in rest {
            full.push_str("::");
            full.push_str(segment);
        }
        Some(full)
    }

    /// The retired std type the written segments name, and its replacement
    /// spelled through the file's imports (`None` when the file imports no
    /// name for it). A retired type's rewrite is a path, not a call.
    fn retired_type(
        &self,
        names: &[&str],
    ) -> Option<(
        &'static gossamer_core::retired_std::RetiredItem,
        Option<String>,
    )> {
        let retired = gossamer_core::retired_std::retired_item(&self.std_names_path(names)?)?;
        if retired.rewrite.contains('(') {
            return None;
        }
        Some((retired, self.bound_template(retired.rewrite)))
    }

    /// A type written as a retired std type: `io::BufReader` in a parameter,
    /// a field, or a return type.
    /// A type written `str`, the other name of `String`.
    fn check_str_type(&mut self, ty: &gossamer_ast::Type) {
        let gossamer_ast::TypeKind::Path(path) = &ty.kind else {
            return;
        };
        let [segment] = path.segments.as_slice() else {
            return;
        };
        if segment.name.name != "str"
            || !segment.generics.is_empty()
            || self.declared.contains("str")
        {
            return;
        }
        self.out.push(Respelling {
            span: ty.span,
            message: "`str` is another name for `String`".to_string(),
            help: "write `String`, the one string type".to_string(),
            replacement: Some("String".to_string()),
        });
    }

    fn check_removed_type(&mut self, ty: &gossamer_ast::Type) {
        let gossamer_ast::TypeKind::Path(path) = &ty.kind else {
            return;
        };
        let names: Vec<&str> = path.segments.iter().map(|s| s.name.name.as_str()).collect();
        let Some((retired, replacement)) = self.retired_type(&names) else {
            return;
        };
        let generic = path.segments.iter().any(|s| !s.generics.is_empty());
        let fix = replacement
            .clone()
            .filter(|_| !generic && !self.src.is_empty());
        self.report_retired_type(ty.span, retired, replacement, fix);
    }

    /// A path through a retired std type, as `io::BufReader::new`.
    fn check_removed_type_prefix(&mut self, span: Span, path: &gossamer_ast::PathExpr) {
        let names: Vec<&str> = path.segments.iter().map(|s| s.name.name.as_str()).collect();
        for len in 2..names.len() {
            let Some((retired, replacement)) = self.retired_type(&names[..len]) else {
                continue;
            };
            let generic = path.segments.iter().any(|s| !s.generics.is_empty());
            let fix = replacement
                .as_ref()
                .filter(|_| !generic && !self.src.is_empty())
                .map(|base| format!("{base}::{}", names[len..].join("::")));
            self.report_retired_type(span, retired, replacement, fix);
            return;
        }
    }

    fn report_retired_type(
        &mut self,
        span: Span,
        retired: &gossamer_core::retired_std::RetiredItem,
        replacement: Option<String>,
        fix: Option<String>,
    ) {
        let short = retired.path.strip_prefix("std::").unwrap_or(retired.path);
        let help = replacement.map_or_else(
            || {
                let module = retired.rewrite.rsplit_once("::").map_or("", |(m, _)| m);
                let name = retired
                    .rewrite
                    .strip_prefix("std::")
                    .unwrap_or(retired.rewrite);
                format!("write `{name}` after `use {module}`")
            },
            |text| format!("write `{text}`"),
        );
        self.report(
            span,
            format!("`{short}` was removed: it is a second spelling of another"),
            help,
            fix,
        );
    }

    /// A call or a reference naming a [`gossamer_core::retired_std::RETIRED_ITEMS`]
    /// entry, with the call respelled as its replacement.
    fn check_removed(&mut self, expr: &Expr) {
        // `x |> retired` passes `x` as the one argument.
        let piped;
        let (path, args) = match &expr.kind {
            ExprKind::Call { callee, args } => match &callee.kind {
                ExprKind::Path(path) => (path, Some(args.as_slice())),
                _ => return,
            },
            ExprKind::Binary {
                op: BinaryOp::PipeGt,
                lhs,
                rhs,
            } => match &rhs.kind {
                ExprKind::Path(path) => {
                    piped = [(**lhs).clone()];
                    (path, Some(&piped[..]))
                }
                _ => return,
            },
            ExprKind::Path(path) => {
                self.check_removed_type_prefix(expr.span, path);
                (path, None)
            }
            _ => return,
        };
        let Some(full) = self.std_path(path) else {
            return;
        };
        let Some(retired) = gossamer_core::retired_std::retired_item(&full) else {
            return;
        };
        let short = full.strip_prefix("std::").unwrap_or(&full);
        let rewritten = args.and_then(|args| self.respell(retired, args));
        let help = rewritten.as_ref().map_or_else(
            || replacement_shape(retired),
            |text| format!("write `{text}`"),
        );
        // A fix edits the source text, so a pass without it offers none.
        let fix = rewritten.filter(|_| !self.src.is_empty());
        self.report(
            expr.span,
            format!("`{short}` was removed: it is a second spelling of another"),
            help,
            fix,
        );
    }

    /// The replacement spelling of `expr` when it is a call of a removed std
    /// item, so a removed call nested in another is respelled with it.
    fn removed_rewrite(&self, expr: &Expr) -> Option<String> {
        if self.kind != Kind::RemovedStdItem {
            return None;
        }
        let (path, args): (&gossamer_ast::PathExpr, Vec<Expr>) = match &expr.kind {
            ExprKind::Call { callee, args } => match &callee.kind {
                ExprKind::Path(path) => (path, args.clone()),
                _ => return None,
            },
            ExprKind::Binary {
                op: BinaryOp::PipeGt,
                lhs,
                rhs,
            } => match &rhs.kind {
                ExprKind::Path(path) => (path, vec![(**lhs).clone()]),
                _ => return None,
            },
            _ => return None,
        };
        let retired = gossamer_core::retired_std::retired_item(&self.std_path(path)?)?;
        let text = self.respell(retired, &args)?;
        Some(text)
    }

    /// `retired`'s rewrite with the call's arguments in place of `$0`,
    /// `$rest`, and `$all`; `None` when the rewrite needs a first argument the
    /// call lacks, or names a module the file does not import.
    fn respell(
        &self,
        retired: &gossamer_core::retired_std::RetiredItem,
        args: &[Expr],
    ) -> Option<String> {
        let template = retired.rewrite;
        let first = match args.first() {
            Some(first) => match (&first.kind, retired.receiver_ty) {
                (ExprKind::Literal(Literal::Int(_)), Some(ty))
                    if self
                        .expr_text(first)
                        .chars()
                        .all(|c| c.is_ascii_digit() || c == '_') =>
                {
                    format!("{}{ty}", self.expr_text(first))
                }
                _ => self.receiver(first),
            },
            None if template.contains("$0") => return None,
            None => String::new(),
        };
        let rest = self.args_text(args.get(1..).unwrap_or(&[]));
        let all = self.args_text(args);
        let template = self.bound_template(template)?;
        Some(
            template
                .replace("$rest", &rest)
                .replace("$all", &all)
                .replace("$0", &first),
        )
    }

    /// `template` with a leading `std::module::` path written through the
    /// name the file binds that module to; `None` when the file binds it to
    /// none, since a rewrite cannot add the import it would need.
    fn bound_template(&self, template: &str) -> Option<String> {
        if !template.starts_with("std::") {
            return Some(template.to_string());
        }
        let call_path = template.split('(').next().unwrap_or(template);
        let (module, item) = call_path.rsplit_once("::")?;
        let (name, _) = self.std_paths.iter().find(|(_, path)| path == module)?;
        Some(format!("{name}::{item}{}", &template[call_path.len()..]))
    }
}

/// Whether `src` with the text at `span` replaced by `{}` parses that `{}`
/// as an empty map literal rather than an empty block.
fn empty_braces_read_as_map(src: &str, span: Span) -> bool {
    struct MapAt {
        start: u32,
        found: bool,
    }
    impl Visitor for MapAt {
        fn visit_expr(&mut self, expr: &Expr) {
            if expr.span.start == self.start
                && matches!(&expr.kind, ExprKind::MapLiteral(entries) if entries.is_empty())
            {
                self.found = true;
            }
            walk_expr(self, expr);
        }
    }
    let (Some(before), Some(after)) =
        (src.get(..span.start as usize), src.get(span.end as usize..))
    else {
        return false;
    };
    let rewritten = format!("{before}{{}}{after}");
    let (file, diagnostics) = gossamer_parse::parse_source_file(&rewritten, span.file);
    if !diagnostics.is_empty() {
        return false;
    }
    let mut finder = MapAt {
        start: span.start,
        found: false,
    };
    finder.visit_source_file(&file);
    finder.found
}

/// A file whose top-level imports are written as more than one `use`, when
/// they sit together: one `use { .. }` holds them all.
fn split_imports(sf: &SourceFile, src: &str) -> Vec<Respelling> {
    // One entry per `use` statement as written. An ungrouped declaration's
    // span is the whole statement; a grouped one's is its entry, and the
    // group runs from the `use` before its first entry to the brace after
    // its last.
    let mut statements: Vec<(Span, Vec<String>)> = Vec::new();
    let mut open_group: Option<u32> = None;
    for decl in &sf.uses {
        if decl.synthetic || !decl.module.is_empty() || decl.cfg.is_some() {
            continue;
        }
        let entry = text(src, decl.span);
        match decl.group {
            Some(group) if open_group == Some(group) => {
                let Some((span, entries)) = statements.last_mut() else {
                    return Vec::new();
                };
                entries.push(entry.to_string());
                let Some(close) = group_close(src, decl.span.end) else {
                    return Vec::new();
                };
                span.end = close;
            }
            Some(group) => {
                open_group = Some(group);
                let Some(open) = src[..decl.span.start as usize].rfind("use") else {
                    return Vec::new();
                };
                let Some(close) = group_close(src, decl.span.end) else {
                    return Vec::new();
                };
                let start = u32::try_from(open).unwrap_or(decl.span.start);
                statements.push((
                    Span::new(decl.span.file, start, close),
                    vec![entry.to_string()],
                ));
            }
            None => {
                open_group = None;
                let Some(body) = entry.strip_prefix("use") else {
                    return Vec::new();
                };
                statements.push((decl.span, vec![body.trim().to_string()]));
            }
        }
    }
    if statements.len() < 2 {
        return Vec::new();
    }
    // Only imports with nothing but blank space between them are merged, so
    // no comment is moved or dropped.
    let together = statements.windows(2).all(|pair| {
        src.get(pair[0].0.end as usize..pair[1].0.start as usize)
            .is_some_and(|between| between.trim().is_empty())
    });
    if !together {
        return Vec::new();
    }
    let entries: Vec<String> = statements.iter().flat_map(|(_, e)| e.clone()).collect();
    let one_line = format!("use {{{}}}", entries.join(", "));
    let merged = if one_line.len() <= IMPORT_LINE_WIDTH {
        one_line
    } else {
        let mut body = String::new();
        for entry in &entries {
            body.push_str("    ");
            body.push_str(entry);
            body.push('\n');
        }
        format!("use {{\n{body}}}")
    };
    let first = statements[0].0;
    let last = statements[statements.len() - 1].0;
    vec![Respelling {
        span: Span::new(first.file, first.start, last.end),
        message: "the file's imports are written as several `use` declarations".to_string(),
        help: format!(
            "write them as one: `{}`",
            merged.lines().next().unwrap_or("")
        ),
        replacement: Some(merged),
    }]
}

/// The offset just past the `}` closing a grouped import whose entry ends at
/// `after`.
fn group_close(src: &str, after: u32) -> Option<u32> {
    let rest = src.get(after as usize..)?;
    let close = rest.find('}')?;
    u32::try_from(after as usize + close + 1).ok()
}

/// The help naming `retired`'s replacement when no call of it can be
/// respelled: a bare reference, or a module the file does not import.
fn replacement_shape(retired: &gossamer_core::retired_std::RetiredItem) -> String {
    let shape = retired
        .rewrite
        .replace("$rest", "..")
        .replace("$all", "..")
        .replace("std::", "");
    if shape.contains("$0") {
        format!(
            "pass a closure calling its replacement: `|x| {}`",
            shape.replace("$0", "x")
        )
    } else {
        format!("call its replacement, `{shape}`")
    }
}
