/// Synthesizes a `fn __gos_typeinfo_<Name>() -> Vec<(String, String)>`
/// returning each field's `(name, type)` for every named-field struct,
/// so `typeInfo::<Name>()` reflects the type's fields at compile time
/// (the comptime reflection surface). Only emitted when the source
/// mentions `typeInfo` so non-reflecting programs carry no extra items.
#[must_use]
pub fn synthesize_type_info(parsed: &SourceFile) -> String {
    let index = ProgramIndex::build(parsed);
    let reflects_param = reflects_type_param(parsed);
    let mut out = String::new();
    let mut emitted: HashSet<String> = HashSet::new();
    let mut emit = |out: &mut String, name: String, entries: &[(String, String)]| {
        if emitted.insert(name.clone()) {
            emit_named(out, &name, entries);
        }
    };
    for (module, item) in flatten_items_with_modules(&parsed.items) {
        let (name, entries) = match &item.kind {
            ItemKind::Struct(decl) if decl.generics.params.is_empty() => {
                let Some(entries) = struct_entries(&decl.body) else {
                    continue;
                };
                (&decl.name.name, entries)
            }
            ItemKind::Enum(decl) if decl.generics.params.is_empty() => {
                (&decl.name.name, enum_entries(decl))
            }
            _ => continue,
        };
        let mut id = module_segments(&module);
        id.push(name.clone());
        emit(&mut out, reflect_fn_name(&id, &[]), &entries);
    }
    if reflects_param {
        out.push_str(&format!(
            "fn {}<T>() -> Vec<(String, String)> {{ panic(\"typeInfo: no concrete type reached this call\") }}\n",
            gossamer_ast::common::TYPE_INFO_PARAM_FN,
        ));
    }
    // A generic type reflects per instantiation: `typeInfo::<W<i64>>()`
    // describes the fields `W<i64>` actually has. Each spelling the source
    // reflects on gets its own function with the arguments substituted in.
    for (module, segments, args) in generic_type_info_requests(parsed) {
        let Some(id) = index.resolve_type(&module, &segments) else {
            continue;
        };
        let Some(IndexedItem::Type {
            entries: Some(entries),
            params,
            ..
        }) = index.item(&id)
        else {
            continue;
        };
        let entries = substitute_entries(entries, params, &args);
        let mangled: Vec<String> = args.iter().map(|arg| mangle_ty(arg)).collect();
        emit(&mut out, reflect_fn_name(&id, &mangled), &entries);
    }
    out
}

/// The segments of a `a::b` module path as `flatten_items_with_modules`
/// spells it, empty at the unit root.
fn module_segments(module: &str) -> Vec<String> {
    if module.is_empty() {
        Vec::new()
    } else {
        module.split("::").map(str::to_string).collect()
    }
}

/// `(field name, field type)` for a struct body, or `None` for a unit
/// struct, which has nothing to reflect. Tuple-struct fields are named by
/// their position, matching how they are written (`p.0`).
fn struct_entries(body: &StructBody) -> Option<Vec<(String, String)>> {
    match body {
        StructBody::Named(fields) => Some(
            fields
                .iter()
                .map(|f| (f.name.name.clone(), ty_to_string(&f.ty)))
                .collect(),
        ),
        StructBody::Tuple(fields) => Some(
            fields
                .iter()
                .enumerate()
                .map(|(i, f)| (i.to_string(), ty_to_string(&f.ty)))
                .collect(),
        ),
        StructBody::Unit => None,
    }
}

/// `(variant name, payload spelling)` for each variant in declaration
/// order. A unit variant carries `()`, a single payload carries that type,
/// and a multi-field variant carries the tuple of its fields - the same
/// spellings a `match` arm binds.
fn enum_entries(decl: &gossamer_ast::EnumDecl) -> Vec<(String, String)> {
    decl.variants
        .iter()
        .map(|variant| {
            let payload = match &variant.body {
                StructBody::Unit => "()".to_string(),
                StructBody::Tuple(fields) => match fields.as_slice() {
                    [one] => ty_to_string(&one.ty),
                    many => format!(
                        "({})",
                        many.iter()
                            .map(|f| ty_to_string(&f.ty))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                },
                StructBody::Named(fields) => format!(
                    "({})",
                    fields
                        .iter()
                        .map(|f| ty_to_string(&f.ty))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            };
            (variant.name.name.clone(), payload)
        })
        .collect()
}

fn param_names(generics: &gossamer_ast::Generics) -> Vec<String> {
    generics
        .params
        .iter()
        .filter_map(|p| match p {
            gossamer_ast::GenericParam::Type { name, .. } => Some(name.name.clone()),
            _ => None,
        })
        .collect()
}

/// Replaces each type-parameter name in an entry's type spelling with the
/// argument at the same position.
fn substitute_entries(
    entries: &[(String, String)],
    params: &[String],
    args: &[String],
) -> Vec<(String, String)> {
    entries
        .iter()
        .map(|(name, ty)| {
            let mut ty = ty.clone();
            for (param, arg) in params.iter().zip(args) {
                ty = substitute_param(&ty, param, arg);
            }
            (name.clone(), ty)
        })
        .collect()
}

/// Rewrites whole-identifier occurrences of `param` in a type spelling.
/// Matching on identifier boundaries keeps `T` from rewriting the `T` in
/// `Tree`.
fn substitute_param(ty: &str, param: &str, arg: &str) -> String {
    let mut out = String::with_capacity(ty.len());
    let mut rest = ty;
    while let Some(at) = rest.find(param) {
        let before_ok = rest[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric() && c != '_');
        let after = &rest[at + param.len()..];
        let after_ok = after
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric() && c != '_');
        out.push_str(&rest[..at]);
        if before_ok && after_ok {
            out.push_str(arg);
        } else {
            out.push_str(param);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

fn emit_named(out: &mut String, fn_name: &str, entries: &[(String, String)]) {
    let rendered: Vec<String> = entries
        .iter()
        .map(|(name, ty)| format!("(\"{name}\", \"{ty}\")"))
        .collect();
    out.push_str(&format!(
        "fn {fn_name}() -> Vec<(String, String)> {{ Vec::from([{}]) }}\n",
        rendered.join(", "),
    ));
}

/// Reduces a type spelling to the identifier characters a function name
/// accepts, so two different spellings cannot collide on the same name.
fn mangle_ty(spelling: &str) -> String {
    spelling
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect()
}

/// Every `typeInfo::<Name<Args>>()` spelling in the source, as `(module it
/// is written in, type path, argument spellings)`.
fn generic_type_info_requests(sf: &SourceFile) -> Vec<(Vec<String>, Vec<String>, Vec<String>)> {
    use gossamer_ast::Visitor;
    use gossamer_ast::expr::Expr;
    use gossamer_ast::visitor::walk_expr;

    struct Collect<'a> {
        module: &'a [String],
        found: &'a mut Vec<(Vec<String>, Vec<String>, Vec<String>)>,
    }
    impl Visitor for Collect<'_> {
        fn visit_expr(&mut self, expr: &Expr) {
            walk_expr(self, expr);
            let Some(tp) = typeinfo_call_type(expr) else {
                return;
            };
            let Some(type_seg) = tp.segments.last() else {
                return;
            };
            if type_seg.generics.is_empty() {
                return;
            }
            let args: Vec<String> = type_seg
                .generics
                .iter()
                .filter_map(|arg| match arg {
                    GenericArg::Type(t) => Some(ty_to_string(t)),
                    GenericArg::Const(_) => None,
                })
                .collect();
            let segments = tp.segments.iter().map(|s| s.name.name.clone()).collect();
            let entry = (self.module.to_vec(), segments, args);
            if !self.found.contains(&entry) {
                self.found.push(entry);
            }
        }
    }
    let mut found = Vec::new();
    for_each_item(&sf.items, &mut Vec::new(), &mut |module, item| {
        Collect {
            module,
            found: &mut found,
        }
        .visit_item(item);
    });
    // Synthesis reads the tree before entry-main synthesis, so an entry
    // file's bare statements are still beside the items, at the root module.
    let mut root = Collect {
        module: &[],
        found: &mut found,
    };
    for stmt in &sf.top_level_stmts {
        root.visit_stmt(stmt);
    }
    found
}

/// Rewrites `typeInfo::<Type>()` into a call to the reflection function of
/// the type the path names from the module it is written in. A type with
/// nothing to reflect keeps a name no function answers, which the resolver
/// reports as such.
pub fn rewrite_type_info_calls(sf: &mut SourceFile) {
    use gossamer_ast::VisitorMut;
    use gossamer_ast::expr::{Expr, ExprKind};
    use gossamer_ast::visitor::walk_expr_mut;

    struct Rewriter<'a> {
        index: &'a ProgramIndex,
        module: &'a [String],
        /// The type parameters the item declares, its own and its methods'.
        params: HashSet<String>,
    }
    impl VisitorMut for Rewriter<'_> {
        fn visit_expr(&mut self, expr: &mut Expr) {
            walk_expr_mut(self, expr);
            let Some(tp) = typeinfo_call_type(expr) else {
                return;
            };
            let Some(type_seg) = tp.segments.last() else {
                return;
            };
            let args: Vec<String> = type_seg
                .generics
                .iter()
                .filter_map(|arg| match arg {
                    GenericArg::Type(t) => Some(mangle_ty(&ty_to_string(t))),
                    GenericArg::Const(_) => None,
                })
                .collect();
            let segments: Vec<String> = tp.segments.iter().map(|s| s.name.name.clone()).collect();
            // A type parameter is known only per instantiation: the call stays
            // generic, and each tier's copy for a concrete type calls that
            // type's reflection.
            if let [name] = segments.as_slice()
                && type_seg.generics.is_empty()
                && self.params.contains(name)
                && self.index.resolve_type(self.module, &segments).is_none()
            {
                let ExprKind::Call { callee, .. } = &mut expr.kind else {
                    return;
                };
                if let ExprKind::Path(path) = &mut callee.kind {
                    path.segments[0].name.name = gossamer_ast::common::TYPE_INFO_PARAM_FN.to_string();
                }
                return;
            }
            let target = match self.index.resolve_type(self.module, &segments) {
                Some(id) => reflect_fn_name(&id, &args),
                None => reflect_fn_name(std::slice::from_ref(&type_seg.name.name), &args),
            };
            let ExprKind::Call { callee, .. } = &mut expr.kind else {
                return;
            };
            let ExprKind::Path(path) = &mut callee.kind else {
                return;
            };
            let seg = &mut path.segments[0];
            seg.name.name = target;
            seg.generics.clear();
        }
    }
    let index = ProgramIndex::build(sf);
    for_each_item_mut(&mut sf.items, &mut Vec::new(), &mut |module, item| {
        Rewriter {
            index: &index,
            module,
            params: declared_type_params(item),
        }
        .visit_item(item);
    });
}

/// Whether a `typeInfo::<T>()` in `parsed` reflects a type parameter of the
/// item it is written in.
fn reflects_type_param(parsed: &SourceFile) -> bool {
    use gossamer_ast::Visitor;
    use gossamer_ast::expr::Expr;
    use gossamer_ast::visitor::walk_expr;

    struct Finder {
        params: HashSet<String>,
        found: bool,
    }
    impl Visitor for Finder {
        fn visit_expr(&mut self, expr: &Expr) {
            if let Some(tp) = typeinfo_call_type(expr)
                && let [seg] = tp.segments.as_slice()
                && seg.generics.is_empty()
                && self.params.contains(&seg.name.name)
            {
                self.found = true;
            }
            walk_expr(self, expr);
        }
    }
    let mut found = false;
    for_each_item(&parsed.items, &mut Vec::new(), &mut |_, item| {
        if found {
            return;
        }
        let mut finder = Finder {
            params: declared_type_params(item),
            found: false,
        };
        finder.visit_item(item);
        found = finder.found;
    });
    found
}

/// Every type parameter `item` declares: a function's, a struct's or an
/// impl's, and those of the methods in its body.
fn declared_type_params(item: &Item) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut add = |generics: &gossamer_ast::Generics| {
        out.extend(param_names(generics));
    };
    let methods: &[gossamer_ast::ImplItem] = match &item.kind {
        ItemKind::Fn(decl) => {
            add(&decl.generics);
            &[]
        }
        ItemKind::Struct(decl) => {
            add(&decl.generics);
            &decl.items
        }
        ItemKind::Impl(decl) => {
            add(&decl.generics);
            &decl.items
        }
        _ => &[],
    };
    for method in methods {
        if let gossamer_ast::ImplItem::Fn(decl) = method {
            add(&decl.generics);
        }
    }
    out
}

/// Hands out fresh node ids for cloned `inline for` bodies. The resolver
/// and checker key maps on `NodeId`, so each unrolled copy needs unique
/// ids rather than the source body's (which would collide).
struct InlineForIds {
    next: u32,
}

impl InlineForIds {
    fn id(&mut self) -> NodeId {
        let id = NodeId::from_raw(self.next);
        self.next += 1;
        id
    }
}

/// Renumbers a cloned subtree's node ids in place.
struct InlineForRenum<'a> {
    ids: &'a mut InlineForIds,
}

impl gossamer_ast::VisitorMut for InlineForRenum<'_> {
    fn visit_expr(&mut self, e: &mut gossamer_ast::expr::Expr) {
        e.id = self.ids.id();
        gossamer_ast::visitor::walk_expr_mut(self, e);
    }
    fn visit_pattern(&mut self, p: &mut gossamer_ast::pattern::Pattern) {
        p.id = self.ids.id();
        gossamer_ast::visitor::walk_pattern_mut(self, p);
    }
    fn visit_stmt(&mut self, s: &mut gossamer_ast::stmt::Stmt) {
        s.id = self.ids.id();
        gossamer_ast::visitor::walk_stmt_mut(self, s);
    }
    fn visit_type(&mut self, t: &mut gossamer_ast::ty::Type) {
        t.id = self.ids.id();
        gossamer_ast::visitor::walk_type_mut(self, t);
    }
}

/// Expands every `for PAT in typeInfo::<T>() { BODY }` over a known struct
/// `T` into a straight-line block: the body is cloned once per field, the
/// loop variables bound to the field's `(name, type)` as comptime string
/// literals, `field_of(recv, name)` resolved to `recv.<name>`, and
/// `match` / `if` over the comptime values folded to the taken branch.
/// Pure AST -> AST in the single compile, so the emitted field code lowers
/// natively on every tier and the construct never reaches the comptime
/// fold pass (no whole-program re-compile tax).
pub fn expand_typeinfo_loops(sf: &mut SourceFile) {
    use gossamer_ast::VisitorMut;
    let index = ProgramIndex::build(sf);
    let mut ids = InlineForIds {
        next: sf.next_node_id,
    };
    for_each_item_mut(&mut sf.items, &mut Vec::new(), &mut |module, item| {
        TypeInfoLoopExpander {
            index: &index,
            module,
            ids: &mut ids,
        }
        .visit_item(item);
    });
    sf.next_node_id = ids.next;
}

struct TypeInfoLoopExpander<'a> {
    index: &'a ProgramIndex,
    module: &'a [String],
    ids: &'a mut InlineForIds,
}

impl gossamer_ast::VisitorMut for TypeInfoLoopExpander<'_> {
    fn visit_expr(&mut self, e: &mut gossamer_ast::expr::Expr) {
        use gossamer_ast::expr::ExprKind;
        // Post-order: expand nested field loops before the enclosing one
        // clones the body.
        gossamer_ast::visitor::walk_expr_mut(self, e);
        let ExprKind::For {
            label,
            pattern,
            iter,
            body,
        } = &e.kind
        else {
            return;
        };
        let Some(tp) = typeinfo_call_type(iter) else {
            return;
        };
        if tp.segments.iter().any(|seg| !seg.generics.is_empty()) {
            return;
        }
        let segments: Vec<String> = tp.segments.iter().map(|s| s.name.name.clone()).collect();
        let Some(fields) = self
            .index
            .resolve_type(self.module, &segments)
            .and_then(|id| self.index.struct_fields(&id))
        else {
            return;
        };
        let own = label.as_ref().map(|l| l.name.clone());
        let block = unroll_typeinfo_loop(pattern, body, own.as_deref(), fields, self.ids);
        e.kind = ExprKind::Block(block);
    }
}

/// Unrolls one field loop body across `fields`, returning the straight-line
/// block. Each field's copy is scoped in its own nested block so any `let`
/// bindings the body introduces do not collide across iterations.
///
/// A body that leaves the loop early keeps its meaning: each field's copy
/// runs inside a labelled `loop` that ends after one pass, which `continue`
/// leaves for the next field, and the copies run inside another, which
/// `break` leaves for good.
fn unroll_typeinfo_loop(
    pattern: &gossamer_ast::pattern::Pattern,
    body: &gossamer_ast::expr::Expr,
    own_label: Option<&str>,
    fields: &[(String, String)],
    ids: &mut InlineForIds,
) -> gossamer_ast::expr::Block {
    use gossamer_ast::expr::Label;
    let serial = ids.next;
    let next = Label::new(format!("__gos_field_next_{serial}"));
    let out = Label::new(format!("__gos_field_out_{serial}"));
    let mut exits = LoopExits {
        own: own_label,
        next: &next,
        out: &out,
        depth: 0,
        rewrote: false,
    };
    let mut body = body.clone();
    exits.visit_expr(&mut body);
    let leaves_early = exits.rewrote;
    let mut stmts = Vec::with_capacity(fields.len());
    for (fname, ftype) in fields {
        let mut binds: HashMap<String, String> = HashMap::new();
        bind_loop_pattern(pattern, fname, ftype, &mut binds);
        let mut clone = body.clone();
        let mut subst = InlineForSubst { binds: &binds };
        subst.visit_expr(&mut clone);
        let mut renum = InlineForRenum { ids };
        renum.visit_expr(&mut clone);
        let copy = if leaves_early { once_loop(clone, &next, ids) } else { clone };
        stmts.push(expr_stmt(copy, ids));
    }
    let block = synthetic_block(stmts);
    if !leaves_early {
        return block;
    }
    let span = body.span;
    let whole = gossamer_ast::expr::Expr::new(ids.id(), span, gossamer_ast::expr::ExprKind::Block(block));
    synthetic_block(vec![expr_stmt(once_loop(whole, &out, ids), ids)])
}

fn synthetic_block(stmts: Vec<gossamer_ast::stmt::Stmt>) -> gossamer_ast::expr::Block {
    gossamer_ast::expr::Block {
        stmts,
        tail: None,
        synthetic: true,
        kind: gossamer_ast::BlockKind::Plain,
    }
}

fn expr_stmt(expr: gossamer_ast::expr::Expr, ids: &mut InlineForIds) -> gossamer_ast::stmt::Stmt {
    use gossamer_ast::stmt::{Stmt, StmtKind};
    let span = expr.span;
    Stmt::new(
        ids.id(),
        span,
        StmtKind::Expr {
            expr: Box::new(expr),
            has_semi: true,
        },
    )
}

/// `'label: loop { body; break 'label }`: `body` run once, which a
/// `break 'label` inside it ends early.
fn once_loop(
    body: gossamer_ast::expr::Expr,
    label: &gossamer_ast::expr::Label,
    ids: &mut InlineForIds,
) -> gossamer_ast::expr::Expr {
    use gossamer_ast::expr::{Expr, ExprKind};
    let span = body.span;
    let leave = Expr::new(
        ids.id(),
        span,
        ExprKind::Break {
            label: Some(label.clone()),
            value: None,
        },
    );
    let stmts = vec![expr_stmt(body, ids), expr_stmt(leave, ids)];
    let inner = Expr::new(ids.id(), span, ExprKind::Block(synthetic_block(stmts)));
    Expr::new(
        ids.id(),
        span,
        ExprKind::Loop {
            label: Some(label.clone()),
            body: Box::new(inner),
        },
    )
}

/// Points the `continue` and `break` that act on an unrolled field loop at
/// the labelled loops its copies run in: those written bare outside any
/// nested loop, and those naming the field loop's own label. A closure's body
/// is left alone, since no `break` crosses into it.
struct LoopExits<'a> {
    own: Option<&'a str>,
    next: &'a gossamer_ast::expr::Label,
    out: &'a gossamer_ast::expr::Label,
    depth: usize,
    rewrote: bool,
}

impl LoopExits<'_> {
    fn targets(&self, label: Option<&gossamer_ast::expr::Label>) -> bool {
        match label {
            None => self.depth == 0,
            Some(l) => self.own == Some(l.name.as_str()),
        }
    }
}

impl gossamer_ast::VisitorMut for LoopExits<'_> {
    fn visit_expr(&mut self, e: &mut gossamer_ast::expr::Expr) {
        use gossamer_ast::expr::ExprKind;
        match &mut e.kind {
            ExprKind::Closure { .. } => {}
            ExprKind::Loop { .. } | ExprKind::While { .. } | ExprKind::For { .. } => {
                self.depth += 1;
                gossamer_ast::visitor::walk_expr_mut(self, e);
                self.depth -= 1;
            }
            ExprKind::Continue { label } => {
                if self.targets(label.as_ref()) {
                    e.kind = ExprKind::Break {
                        label: Some(self.next.clone()),
                        value: None,
                    };
                    self.rewrote = true;
                }
            }
            ExprKind::Break { label, value } => {
                if value.is_none() && self.targets(label.as_ref()) {
                    *label = Some(self.out.clone());
                    self.rewrote = true;
                }
                gossamer_ast::visitor::walk_expr_mut(self, e);
            }
            _ => gossamer_ast::visitor::walk_expr_mut(self, e),
        }
    }
}

/// Binds the loop pattern's identifiers to the current field's `(name,
/// type)` strings. Supports the canonical `(name, ty)` tuple pattern;
/// wildcards bind nothing.
fn bind_loop_pattern(
    pattern: &gossamer_ast::pattern::Pattern,
    fname: &str,
    ftype: &str,
    binds: &mut HashMap<String, String>,
) {
    use gossamer_ast::pattern::PatternKind;
    let PatternKind::Tuple(elems) = &pattern.kind else {
        return;
    };
    if elems.len() != 2 {
        return;
    }
    bind_one(&elems[0], fname, binds);
    bind_one(&elems[1], ftype, binds);
}

fn bind_one(p: &gossamer_ast::pattern::Pattern, val: &str, binds: &mut HashMap<String, String>) {
    use gossamer_ast::pattern::PatternKind;
    if let PatternKind::Ident {
        name,
        subpattern: None,
        ..
    } = &p.kind
    {
        binds.insert(name.name.clone(), val.to_string());
    }
}

/// Substitutes bound loop variables with their comptime string values,
/// resolves `field_of(recv, name)` projections, and folds `match` / `if` /
/// string operations over the now-comptime values. Post-order, so a node's
/// children are already substituted when it is folded.
struct InlineForSubst<'a> {
    binds: &'a HashMap<String, String>,
}

impl gossamer_ast::VisitorMut for InlineForSubst<'_> {
    fn visit_expr(&mut self, e: &mut gossamer_ast::expr::Expr) {
        gossamer_ast::visitor::walk_expr_mut(self, e);
        if let Some(kind) = self.fold_node(e) {
            e.kind = kind;
        }
    }
}

impl InlineForSubst<'_> {
    fn fold_node(&self, e: &gossamer_ast::expr::Expr) -> Option<gossamer_ast::expr::ExprKind> {
        use gossamer_ast::common::Ident;
        use gossamer_ast::expr::{ExprKind, FieldSelector, Literal};
        match &e.kind {
            ExprKind::Path(p) if p.segments.len() == 1 && p.segments[0].generics.is_empty() => self
                .binds
                .get(p.segments[0].name.name.as_str())
                .map(|v| ExprKind::Literal(Literal::String(v.clone()))),
            ExprKind::Call { callee, args } if is_field_of(callee) && args.len() == 2 => {
                let ExprKind::Literal(Literal::String(fld)) = &args[1].kind else {
                    return None;
                };
                Some(ExprKind::FieldAccess {
                    receiver: Box::new(args[0].clone()),
                    field: FieldSelector::Named(Ident::new(fld.clone())),
                })
            }
            ExprKind::Match { scrutinee, arms } => {
                let s = literal_str(scrutinee)?;
                let body = select_arm(&s, arms)?;
                Some(body.kind.clone())
            }
            ExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                let ExprKind::Literal(Literal::Bool(b)) = &condition.kind else {
                    return None;
                };
                if *b {
                    Some(then_branch.kind.clone())
                } else {
                    Some(
                        else_branch
                            .as_ref()
                            .map_or(ExprKind::Literal(Literal::Unit), |x| x.kind.clone()),
                    )
                }
            }
            ExprKind::Binary { op, lhs, rhs } => fold_binary(*op, lhs, rhs),
            _ => None,
        }
    }
}

fn is_field_of(callee: &gossamer_ast::expr::Expr) -> bool {
    use gossamer_ast::expr::ExprKind;
    let ExprKind::Path(p) = &callee.kind else {
        return false;
    };
    p.segments.len() == 1 && p.segments[0].name.name == "field_of"
}

fn literal_str(e: &gossamer_ast::expr::Expr) -> Option<String> {
    use gossamer_ast::expr::{ExprKind, Literal};
    if let ExprKind::Literal(Literal::String(s)) = &e.kind {
        Some(s.clone())
    } else {
        None
    }
}

/// Selects the first arm (no guard) whose pattern matches the comptime
/// string `s`: a string-literal pattern equal to `s`, a wildcard, or an
/// or-pattern containing either.
fn select_arm<'a>(
    s: &str,
    arms: &'a [gossamer_ast::expr::MatchArm],
) -> Option<&'a gossamer_ast::expr::Expr> {
    arms.iter()
        .find(|arm| arm.guard.is_none() && pattern_matches_str(&arm.pattern, s))
        .map(|arm| &arm.body)
}

fn pattern_matches_str(p: &gossamer_ast::pattern::Pattern, s: &str) -> bool {
    use gossamer_ast::expr::Literal;
    use gossamer_ast::pattern::PatternKind;
    match &p.kind {
        PatternKind::Wildcard => true,
        PatternKind::Literal(Literal::String(lit)) => lit == s,
        PatternKind::Or(alts) => alts.iter().any(|a| pattern_matches_str(a, s)),
        _ => false,
    }
}

/// Folds string concatenation and string equality over two comptime string
/// literals; other shapes stay runtime.
fn fold_binary(
    op: gossamer_ast::common::BinaryOp,
    lhs: &gossamer_ast::expr::Expr,
    rhs: &gossamer_ast::expr::Expr,
) -> Option<gossamer_ast::expr::ExprKind> {
    use gossamer_ast::common::BinaryOp;
    use gossamer_ast::expr::{ExprKind, Literal};
    let (l, r) = (literal_str(lhs)?, literal_str(rhs)?);
    match op {
        BinaryOp::Add => Some(ExprKind::Literal(Literal::String(l + &r))),
        BinaryOp::Eq => Some(ExprKind::Literal(Literal::Bool(l == r))),
        BinaryOp::Ne => Some(ExprKind::Literal(Literal::Bool(l != r))),
        _ => None,
    }
}

/// Specializes reflecting generic functions per turbofish call site, so a
/// reflection-driven helper can be written once - in any module or package -
/// as `fn name<T>(v: T) -> String { ... typeInfo::<T>() ... }` and called as
/// `name::<User>(x)` from anywhere. Each distinct `(function, type)` pair gets
/// a monomorphic copy `__gos_inlinefor_name_<type>` beside the generic, with
/// the type parameter replaced everywhere, so the inner `typeInfo::<T>()`
/// names the concrete type the later passes reflect. A type the program
/// declares reaches the copy through a root alias, which every module and
/// package can name; the call is rewritten to the copy, an import that bound
/// the generic binds the copy beside it, and the generic itself is removed so
/// it is never type-checked generically. A call without a turbofish is
/// renamed so the resolver reports the missing type there.
pub fn specialize_inline_for_generics(sf: &mut SourceFile) {
    let index = ProgramIndex::build(sf);
    let templates = collect_reflecting_templates(&sf.items, &index);
    if templates.is_empty() {
        return;
    }
    let required = required_type_args(&sf.items, &index, &templates);
    // A template's own body is rewritten in each of its copies, where its
    // type parameter is concrete, never in the generic itself.
    let mut sites = TemplateSites::default();
    let mut module = Vec::new();
    for_each_active_item_mut(&mut sf.items, &mut module, &mut |module, item| {
        if is_template(module, item, &templates) {
            return;
        }
        let mut rewriter = TemplateCallRewriter {
            index: &index,
            templates: &templates,
            required: &required,
            module,
            sites: &mut sites,
        };
        gossamer_ast::VisitorMut::visit_item(&mut rewriter, item);
    });

    let mut ids = InlineForIds {
        next: sf.next_node_id,
    };
    make_template_copies(sf, &index, &templates, &required, &mut sites, &mut ids);
    for id in &sites.aliased {
        let (spelling, dependency) = index.root_spelling(id);
        let segments = spelling
            .split("::")
            .map(gossamer_ast::TypePathSegment::new)
            .collect();
        let ty = gossamer_ast::Type::new(
            ids.id(),
            Span::new(sf.file, 0, 0),
            TypeKind::Path(gossamer_ast::TypePath { segments }),
        );
        sf.items.push(Item::new(
            ids.id(),
            Span::new(sf.file, 0, 0),
            gossamer_ast::Attrs::default(),
            gossamer_ast::Visibility::Inherited,
            ItemKind::TypeAlias(gossamer_ast::TypeAliasDecl {
                name: gossamer_ast::Ident::new(reflect_alias_name(id)),
                generics: gossamer_ast::Generics { params: Vec::new() },
                ty,
                nominal: false,
            }),
        ));
        if let Some(dependency) = dependency
            && !root_imports(sf, &dependency)
        {
            let mut decl = UseDecl::simple(
                ids.id(),
                Span::new(sf.file, 0, 0),
                UseTarget::Module(ModulePath::from_names([dependency])),
            );
            decl.module = Vec::new();
            sf.uses.push(decl);
        }
    }
    drop_template_imports(sf, &index, &templates);
    for (scope, path) in sites.imports {
        let mut decl = UseDecl::simple(
            ids.id(),
            Span::new(sf.file, 0, 0),
            UseTarget::Module(ModulePath::from_names(path)),
        );
        decl.module = scope;
        sf.uses.push(decl);
    }
    sf.next_node_id = ids.next;
}

/// Takes each template out of its module and puts beside it a copy per type
/// its call sites name, rewriting the template calls inside each copy, which
/// may ask for further copies.
fn make_template_copies(
    sf: &mut SourceFile,
    index: &ProgramIndex,
    templates: &HashMap<Vec<String>, Vec<String>>,
    required: &HashMap<Vec<String>, usize>,
    sites: &mut TemplateSites,
    ids: &mut InlineForIds,
) {
    let mut generics: HashMap<Vec<String>, Item> = HashMap::new();
    for template in templates.keys() {
        let (name, home) = template.split_last().expect("a template path names a function");
        let Some(items) = module_items_mut(&mut sf.items, home) else {
            continue;
        };
        if let Some(position) = items.iter().position(|item| {
            matches!(&item.kind, ItemKind::Fn(decl) if decl.name.name == *name && !decl.generics.params.is_empty())
        }) {
            generics.insert(template.clone(), items.remove(position));
        }
    }

    // A copy can call further templates, now with a concrete type, so the
    // copies are made from a worklist the rewriter keeps adding to.
    let mut made = 0;
    while let Some((template, args, copy_name)) = sites.copies.get(made).cloned() {
        made += 1;
        let Some(item) = generics.get(&template) else {
            continue;
        };
        let ItemKind::Fn(decl) = &item.kind else {
            continue;
        };
        let home = &template[..template.len() - 1];
        let substitutions: Vec<(String, gossamer_ast::Type)> = templates[&template]
            .iter()
            .cloned()
            .zip(args.iter().map(|arg| arg.replacement(ids, item.span)))
            .collect();
        let mut copy = specialize_template(item, decl, &substitutions, &copy_name, ids);
        let mut rewriter = TemplateCallRewriter {
            index,
            templates,
            required,
            module: home,
            sites,
        };
        gossamer_ast::VisitorMut::visit_item(&mut rewriter, &mut copy);
        if let Some(items) = module_items_mut(&mut sf.items, home) {
            items.push(copy);
        }
    }
}

/// [`for_each_item_mut`] over the items this build compiles, skipping an
/// inactive `#[cfg]` item and every item of an inactive module.
fn for_each_active_item_mut(
    items: &mut [Item],
    module: &mut Vec<String>,
    visit: &mut impl FnMut(&[String], &mut Item),
) {
    for item in items {
        if !gossamer_ast::cfg::item_is_active(&item.attrs) {
            continue;
        }
        if let ItemKind::Mod(decl) = &mut item.kind {
            if let ModBody::Inline(inner) = &mut decl.body {
                module.push(decl.name.name.clone());
                for_each_active_item_mut(inner, module, visit);
                module.pop();
            }
            continue;
        }
        visit(module, item);
    }
}

/// Whether `item`, declared in `module`, is one of the generic templates.
fn is_template(module: &[String], item: &Item, templates: &HashMap<Vec<String>, Vec<String>>) -> bool {
    let ItemKind::Fn(decl) = &item.kind else {
        return false;
    };
    if decl.generics.params.is_empty() {
        return false;
    }
    let mut path = module.to_vec();
    path.push(decl.name.name.clone());
    templates.contains_key(&path)
}

/// Removes the imports that bind a reflecting template, which no longer
/// exists once its copies are made; each call site imports its copy instead.
fn drop_template_imports(
    sf: &mut SourceFile,
    index: &ProgramIndex,
    templates: &HashMap<Vec<String>, Vec<String>>,
) {
    let names_template = |module: &[String], path: Vec<String>| {
        index
            .resolve(module, &path)
            .is_some_and(|target| templates.contains_key(&target))
    };
    sf.uses.retain_mut(|decl| {
        let UseTarget::Module(target) = &decl.target else {
            return true;
        };
        let base: Vec<String> = target.segments.iter().map(|s| s.name.clone()).collect();
        match &mut decl.list {
            None => decl.glob || !names_template(&decl.module, base),
            Some(entries) => {
                entries.retain(|entry| {
                    let mut full = base.clone();
                    full.extend(entry.prefix.iter().map(|s| s.name.clone()));
                    full.push(entry.name.name.clone());
                    !names_template(&decl.module, full)
                });
                !entries.is_empty()
            }
        }
    });
}

/// Name of the root alias that lets a specialized copy name the type `id`.
fn reflect_alias_name(id: &[String]) -> String {
    format!("__gos_reflect__{}", id.join("__"))
}

/// Whether the unit root already imports the module `name`.
fn root_imports(sf: &SourceFile, name: &str) -> bool {
    sf.uses.iter().any(|decl| {
        decl.module.is_empty()
            && decl.list.is_none()
            && matches!(&decl.target, UseTarget::Module(path)
                if path.segments.len() == 1 && path.segments[0].name == name)
            && decl.alias.as_ref().is_none_or(|alias| alias.name == name)
    })
}

/// The type a template's parameter is replaced with in one copy.
#[derive(Debug, Clone)]
enum TemplateArg {
    /// A struct or enum the program declares, at this absolute path.
    Declared(Vec<String>),
    /// Any other type, as written at the call site.
    Written(String, gossamer_ast::Type),
}

impl TemplateArg {
    fn key(&self) -> String {
        match self {
            Self::Declared(id) => id.join("_"),
            Self::Written(spelling, _) => spelling.clone(),
        }
    }

    fn replacement(&self, ids: &mut InlineForIds, span: Span) -> gossamer_ast::Type {
        match self {
            Self::Declared(id) => gossamer_ast::Type::new(
                ids.id(),
                span,
                TypeKind::Path(gossamer_ast::TypePath {
                    segments: vec![gossamer_ast::TypePathSegment::new(reflect_alias_name(id))],
                }),
            ),
            Self::Written(_, ty) => ty.clone(),
        }
    }
}
/// Every generic free function that a call site must specialize, by absolute
/// path, with its type parameters in order: one whose body reflects a type
/// parameter (`typeInfo::<T>()` in a field loop or as a value), codes one
/// through a typed serde turbofish (`json::decode::<T>`, `json::encode::<T>`,
/// `json::from_value::<T>`, and the TOML and YAML forms), or calls another
/// such function with one, so helpers built on one another specialize
/// together.
fn collect_reflecting_templates(
    items: &[Item],
    index: &ProgramIndex,
) -> HashMap<Vec<String>, Vec<String>> {
    use gossamer_ast::Visitor;
    let mut candidates = Vec::new();
    collect_type_generic_fns(items, &mut Vec::new(), &mut candidates);
    let mut out = HashMap::new();
    for (path, _, params, body) in &candidates {
        let mut probe = TemplateProbe { params, found: false };
        probe.visit_expr(body);
        if probe.found {
            out.insert(path.clone(), params.clone());
        }
    }
    loop {
        let mut added = false;
        for (path, module, params, body) in &candidates {
            if out.contains_key(path) {
                continue;
            }
            let mut probe = TemplateCallProbe {
                index,
                templates: &out,
                module,
                params,
                found: false,
            };
            probe.visit_expr(body);
            if probe.found {
                out.insert(path.clone(), params.clone());
                added = true;
            }
        }
        if !added {
            return out;
        }
    }
}

/// How many leading type parameters a call of each template must name: up to
/// and including the last one its body reflects on, directly or through
/// another template's turbofish. The parameters after it stay generic in the
/// copy and are inferred at the call like any generic's.
fn required_type_args(
    items: &[Item],
    index: &ProgramIndex,
    templates: &HashMap<Vec<String>, Vec<String>>,
) -> HashMap<Vec<String>, usize> {
    use gossamer_ast::Visitor;
    let mut candidates = Vec::new();
    collect_type_generic_fns(items, &mut Vec::new(), &mut candidates);
    let mut out = HashMap::new();
    for (path, module, params, body) in &candidates {
        if !templates.contains_key(path) {
            continue;
        }
        let reflected = params.iter().enumerate().filter_map(|(i, param)| {
            let one = std::slice::from_ref(param);
            let mut direct = TemplateProbe { params: one, found: false };
            direct.visit_expr(body);
            let mut through = TemplateCallProbe {
                index,
                templates,
                module,
                params: one,
                found: false,
            };
            through.visit_expr(body);
            (direct.found || through.found).then_some(i + 1)
        });
        out.insert(path.clone(), reflected.max().unwrap_or(params.len()));
    }
    out
}

/// A generic free function a call site may specialize: its absolute path,
/// its module, its type parameters in order, and its body.
type TypeGenericFn<'a> = (Vec<String>, Vec<String>, Vec<String>, &'a gossamer_ast::expr::Expr);

/// Every generic free function whose generic parameters are all types, in
/// `items` and the inline modules they hold.
fn collect_type_generic_fns<'a>(
    items: &'a [Item],
    module: &mut Vec<String>,
    out: &mut Vec<TypeGenericFn<'a>>,
) {
    // An item this build does not compile, a `#[cfg(test)]` module's in a
    // build without tests, names types that do not exist in it.
    for item in items.iter().filter(|item| gossamer_ast::cfg::item_is_active(&item.attrs)) {
        match &item.kind {
            ItemKind::Mod(decl) => {
                if let ModBody::Inline(inner) = &decl.body {
                    module.push(decl.name.name.clone());
                    collect_type_generic_fns(inner, module, out);
                    module.pop();
                }
            }
            ItemKind::Fn(decl) => {
                if let Some((params, body)) = type_generic_fn(item) {
                    let mut path = module.clone();
                    path.push(decl.name.name.clone());
                    out.push((path, module.clone(), params, body));
                }
            }
            _ => {}
        }
    }
}

/// The type parameters, in order, and the body of a generic free function
/// whose generic parameters are all types, the shape a turbofish call site
/// can specialize by naming each.
fn type_generic_fn(item: &Item) -> Option<(Vec<String>, &gossamer_ast::expr::Expr)> {
    use gossamer_ast::GenericParam;
    let ItemKind::Fn(decl) = &item.kind else {
        return None;
    };
    let params = decl
        .generics
        .params
        .iter()
        .map(|p| match p {
            GenericParam::Type { name, .. } => Some(name.name.clone()),
            _ => None,
        })
        .collect::<Option<Vec<String>>>()?;
    if params.is_empty() {
        return None;
    }
    Some((params, decl.body.as_ref()?))
}

/// Finds a `typeInfo::<P>()` call on one of the type parameters `P`, or a
/// typed serde turbofish whose target names one.
struct TemplateProbe<'a> {
    params: &'a [String],
    found: bool,
}

impl gossamer_ast::Visitor for TemplateProbe<'_> {
    fn visit_expr(&mut self, e: &gossamer_ast::expr::Expr) {
        if self.found {
            return;
        }
        let params: Vec<&str> = self.params.iter().map(String::as_str).collect();
        // A loop over a type parameter's fields unrolls while parsing, so it
        // needs a copy per concrete type. A plain `typeInfo::<T>()` value
        // reflects per instantiation on every tier and needs none.
        let reflects_param = |expr: &gossamer_ast::expr::Expr| {
            typeinfo_call_type(expr).is_some_and(|tp| {
                matches!(tp.segments.as_slice(), [seg] if params.contains(&seg.name.name.as_str()) && seg.generics.is_empty())
            })
        };
        // `codegen(..)` runs while compiling, so what it reads of the type
        // must be known then too.
        let in_codegen = matches!(&e.kind, gossamer_ast::expr::ExprKind::Call { callee, args }
            if matches!(&callee.kind, gossamer_ast::expr::ExprKind::Path(p)
                if p.segments.last().is_some_and(|s| matches!(s.name.name.as_str(), "codegen" | "__gos_codegen")))
                && args.iter().any(|arg| {
                    let mut probe = ParamReflectionProbe { reflects: &reflects_param, found: false };
                    gossamer_ast::Visitor::visit_expr(&mut probe, arg);
                    probe.found
                }));
        let reflects = in_codegen
            || matches!(&e.kind, gossamer_ast::expr::ExprKind::For { iter, .. } if reflects_param(iter));
        let codes = serde_turbofish_type(e)
            .is_some_and(|ty| mentioned_type_param(ty, &params).is_some());
        if reflects || codes {
            self.found = true;
            return;
        }
        gossamer_ast::visitor::walk_expr(self, e);
    }
}

/// Finds an expression `reflects` accepts anywhere below the one visited.
struct ParamReflectionProbe<'a> {
    reflects: &'a dyn Fn(&gossamer_ast::expr::Expr) -> bool,
    found: bool,
}

impl gossamer_ast::Visitor for ParamReflectionProbe<'_> {
    fn visit_expr(&mut self, e: &gossamer_ast::expr::Expr) {
        if self.found || (self.reflects)(e) {
            self.found = true;
            return;
        }
        gossamer_ast::visitor::walk_expr(self, e);
    }
}

/// Finds a call to a known template whose turbofish names one of the type
/// parameters `params` of the function being probed.
struct TemplateCallProbe<'a> {
    index: &'a ProgramIndex,
    templates: &'a HashMap<Vec<String>, Vec<String>>,
    module: &'a [String],
    params: &'a [String],
    found: bool,
}

impl gossamer_ast::Visitor for TemplateCallProbe<'_> {
    fn visit_expr(&mut self, e: &gossamer_ast::expr::Expr) {
        use gossamer_ast::expr::ExprKind;
        if self.found {
            return;
        }
        let params: Vec<&str> = self.params.iter().map(String::as_str).collect();
        if let ExprKind::Call { callee, .. } = &e.kind
            && let ExprKind::Path(path) = &callee.kind
            && let Some(last) = path.segments.last()
            && last.generics.iter().any(|arg| {
                matches!(arg, GenericArg::Type(ty) if mentioned_type_param(ty, &params).is_some())
            })
        {
            let names: Vec<String> = path.segments.iter().map(|s| s.name.name.clone()).collect();
            if self
                .index
                .resolve(self.module, &names)
                .is_some_and(|target| self.templates.contains_key(&target))
            {
                self.found = true;
                return;
            }
        }
        gossamer_ast::visitor::walk_expr(self, e);
    }
}

/// The target type of a typed serde turbofish call (`json::decode::<T>(s)`,
/// `json::encode::<T>(v)`, `json::from_value::<T>(v)`, `from_json::<T>(s)`,
/// and the TOML and YAML forms).
fn serde_turbofish_type(e: &gossamer_ast::expr::Expr) -> Option<&gossamer_ast::Type> {
    use gossamer_ast::expr::ExprKind;
    let ExprKind::Call { callee, .. } = &e.kind else {
        return None;
    };
    let ExprKind::Path(path) = &callee.kind else {
        return None;
    };
    let (qualified_op, seg_idx) = serde_call_op(&path.segments)?;
    let seg = &path.segments[seg_idx];
    let op = qualified_op.unwrap_or(seg.name.name.as_str());
    if !matches!(
        op,
        "to_json" | "from_json" | "to_toml" | "from_toml" | "to_yaml" | "from_yaml" | "from_value"
    ) {
        return None;
    }
    match seg.generics.as_slice() {
        [GenericArg::Type(ty)] => Some(ty),
        _ => None,
    }
}

/// The type path a `typeInfo::<Type>()` call reflects.
fn typeinfo_call_type(e: &gossamer_ast::expr::Expr) -> Option<&gossamer_ast::TypePath> {
    use gossamer_ast::expr::ExprKind;
    let ExprKind::Call { callee, args } = &e.kind else {
        return None;
    };
    if !args.is_empty() {
        return None;
    }
    let ExprKind::Path(path) = &callee.kind else {
        return None;
    };
    let [seg] = path.segments.as_slice() else {
        return None;
    };
    if seg.name.name != "typeInfo" {
        return None;
    }
    let [GenericArg::Type(ty)] = seg.generics.as_slice() else {
        return None;
    };
    match &ty.kind {
        TypeKind::Path(tp) => Some(tp),
        _ => None,
    }
}

/// What the call sites of reflecting templates ask for.
#[derive(Default)]
struct TemplateSites {
    /// `(template, arguments, copy name)`, one per distinct copy.
    copies: Vec<(Vec<String>, Vec<TemplateArg>, String)>,
    /// Declared types a copy names through a root alias.
    aliased: std::collections::BTreeSet<Vec<String>>,
    /// `(module, path)` imports binding a copy where the generic was
    /// imported.
    imports: std::collections::BTreeSet<(Vec<String>, Vec<String>)>,
}

/// Rewrites each call of a reflecting template in one module's bodies to the
/// copy for its turbofish type, recording the copies that need to exist.
struct TemplateCallRewriter<'a> {
    index: &'a ProgramIndex,
    templates: &'a HashMap<Vec<String>, Vec<String>>,
    /// The leading type parameters each template's calls must name.
    required: &'a HashMap<Vec<String>, usize>,
    module: &'a [String],
    sites: &'a mut TemplateSites,
}

impl gossamer_ast::VisitorMut for TemplateCallRewriter<'_> {
    fn visit_expr(&mut self, e: &mut gossamer_ast::expr::Expr) {
        use gossamer_ast::expr::ExprKind;
        gossamer_ast::visitor::walk_expr_mut(self, e);
        let ExprKind::Call { callee, .. } = &mut e.kind else {
            return;
        };
        let ExprKind::Path(path) = &mut callee.kind else {
            return;
        };
        let names: Vec<String> = path.segments.iter().map(|s| s.name.name.clone()).collect();
        let Some(template) = self.index.resolve(self.module, &names) else {
            return;
        };
        if !self.templates.contains_key(&template) {
            return;
        }
        let last = path.segments.last_mut().expect("a resolved path has a segment");
        let original = last.name.name.clone();
        let fn_name = template.last().expect("a template path names a function").clone();
        if last.generics.is_empty() {
            // No type named, so no specialisation exists to call; the
            // resolver reports the missing turbofish at this name.
            last.name = gossamer_ast::Ident::new(format!(
                "{}{original}",
                gossamer_ast::common::REFLECTING_CALL_WITHOUT_TYPE_PREFIX
            ));
            return;
        }
        // A turbofish names the type parameters in order, at least up to
        // the last one the template reflects on; the rest stay generic in the
        // copy. One that names too few, too many, or a const is left for the
        // checker to report.
        let given = last.generics.len();
        let needed = self
            .required
            .get(&template)
            .copied()
            .unwrap_or(self.templates[&template].len());
        if given < needed || given > self.templates[&template].len() {
            return;
        }
        let Some(args) = last
            .generics
            .iter()
            .map(|arg| match arg {
                GenericArg::Type(ty) => Some(self.template_arg(ty)),
                GenericArg::Const(_) => None,
            })
            .collect::<Option<Vec<TemplateArg>>>()
        else {
            return;
        };
        let keys: Vec<String> = args.iter().map(|arg| mangle_ty(&arg.key())).collect();
        let copy_name = format!("__gos_inlinefor_{fn_name}_{}", keys.join("__"));
        for arg in &args {
            if let TemplateArg::Declared(id) = arg {
                self.sites.aliased.insert(id.clone());
            }
        }
        if !self
            .sites
            .copies
            .iter()
            .any(|(t, _, name)| *t == template && *name == copy_name)
        {
            self.sites.copies.push((template.clone(), args, copy_name.clone()));
        }
        last.name = gossamer_ast::Ident::new(copy_name.clone());
        last.generics.clear();
        if names.len() == 1
            && let Some((scope, imported)) = self.import_binding(&original)
        {
            let mut bound = imported[..imported.len() - 1].to_vec();
            bound.push(copy_name);
            self.sites.imports.insert((scope, bound));
        }
    }
}

impl TemplateCallRewriter<'_> {
    fn template_arg(&self, ty: &gossamer_ast::Type) -> TemplateArg {
        if let TypeKind::Path(tp) = &ty.kind
            && tp.segments.iter().all(|seg| seg.generics.is_empty())
        {
            let names: Vec<String> = tp.segments.iter().map(|s| s.name.name.clone()).collect();
            // Inside a copy the parameter reads as the root alias of a
            // declared type, which keys the same copy as the type itself.
            if let [only] = names.as_slice()
                && let Some(id) = self
                    .sites
                    .aliased
                    .iter()
                    .find(|id| reflect_alias_name(id) == *only)
            {
                return TemplateArg::Declared(id.clone());
            }
            if let Some(id) = self.index.resolve_type(self.module, &names) {
                return TemplateArg::Declared(id);
            }
        }
        TemplateArg::Written(ty_to_string(ty), ty.clone())
    }

    /// The module whose `use` binds `name` where this module reads it, and
    /// the path that `use` wrote; `None` when a declared item binds it.
    fn import_binding(&self, name: &str) -> Option<(Vec<String>, Vec<String>)> {
        (0..=self.module.len()).rev().find_map(|level| {
            let scope = &self.module[..level];
            let items = self.index.modules.get(scope)?;
            if items.items.contains_key(name) {
                return Some(None);
            }
            items
                .imports
                .get(name)
                .map(|path| Some((scope.to_vec(), path.clone())))
        })?
    }
}

/// Builds one monomorphic copy of `decl`, named `copy_name`, with each type
/// parameter replaced by the type `substitutions` pairs it with, freshly
/// numbered.
fn specialize_template(
    item: &gossamer_ast::Item,
    decl: &gossamer_ast::FnDecl,
    substitutions: &[(String, gossamer_ast::Type)],
    copy_name: &str,
    ids: &mut InlineForIds,
) -> gossamer_ast::Item {
    use gossamer_ast::items::Generics;
    use gossamer_ast::{FnParam, Ident, VisitorMut};
    let mut copy = decl.clone();
    copy.name = Ident::new(copy_name);
    // The parameters the call named are substituted; the ones it left out
    // stay generic, with their bounds, for the call to infer.
    copy.generics = Generics {
        params: decl
            .generics
            .params
            .iter()
            .filter(|param| match param {
                gossamer_ast::GenericParam::Type { name, .. } => {
                    !substitutions.iter().any(|(substituted, _)| *substituted == name.name)
                }
                _ => true,
            })
            .cloned()
            .collect(),
    };
    // A substituted parameter's bounds still hold the type it stands for to
    // account, so each becomes a predicate on that type for the checker.
    for param in &decl.generics.params {
        let gossamer_ast::GenericParam::Type { name, bounds, .. } = param else {
            continue;
        };
        if bounds.is_empty() {
            continue;
        }
        if let Some((_, replacement)) = substitutions
            .iter()
            .find(|(substituted, _)| *substituted == name.name)
        {
            copy.where_clause.predicates.push(gossamer_ast::WherePredicate {
                bounded: replacement.clone(),
                bounds: bounds.clone(),
            });
        }
    }

    let mut sub = SubstTypeParam { substitutions };
    for param in &mut copy.generics.params {
        if let gossamer_ast::GenericParam::Type { bounds, .. } = param {
            for bound in bounds {
                sub.visit_type_path(&mut bound.path);
            }
        }
    }
    for predicate in &mut copy.where_clause.predicates {
        sub.visit_type(&mut predicate.bounded);
        for bound in &mut predicate.bounds {
            sub.visit_type_path(&mut bound.path);
        }
    }
    for p in &mut copy.params {
        if let FnParam::Typed { ty, .. } = p {
            sub.visit_type(ty);
        }
    }
    if let Some(ret) = &mut copy.ret {
        sub.visit_type(ret);
    }
    if let Some(body) = &mut copy.body {
        sub.visit_expr(body);
    }

    let mut renum = InlineForRenum { ids };
    for predicate in &mut copy.where_clause.predicates {
        renum.visit_type(&mut predicate.bounded);
        for bound in &mut predicate.bounds {
            renum.visit_type_path(&mut bound.path);
        }
    }
    for p in &mut copy.params {
        if let FnParam::Typed { pattern, ty, .. } = p {
            renum.visit_pattern(pattern);
            renum.visit_type(ty);
        }
    }
    if let Some(ret) = &mut copy.ret {
        renum.visit_type(ret);
    }
    if let Some(body) = &mut copy.body {
        renum.visit_expr(body);
    }

    gossamer_ast::Item::new(
        ids.id(),
        item.span,
        item.attrs.clone(),
        item.visibility,
        ItemKind::Fn(copy),
    )
}

/// Replaces each type parameter with the type `substitutions` pairs it with
/// throughout the visited types - including the `T` inside the body's
/// `typeInfo::<T>()` turbofish, which the type walker reaches.
struct SubstTypeParam<'a> {
    substitutions: &'a [(String, gossamer_ast::Type)],
}

impl gossamer_ast::VisitorMut for SubstTypeParam<'_> {
    fn visit_type(&mut self, ty: &mut gossamer_ast::ty::Type) {
        use gossamer_ast::ty::TypeKind;
        gossamer_ast::visitor::walk_type_mut(self, ty);
        if let TypeKind::Path(tp) = &ty.kind
            && let [seg] = tp.segments.as_slice()
            && seg.generics.is_empty()
            && let Some((_, replacement)) = self
                .substitutions
                .iter()
                .find(|(param, _)| *param == seg.name.name)
        {
            ty.kind = replacement.kind.clone();
        }
    }

    // A body names its parameter in expressions too: `T::default()`,
    // `T::new(..)`, `T { .. }`. Each such path starts at the type the copy
    // is made for.
    fn visit_expr(&mut self, e: &mut gossamer_ast::expr::Expr) {
        use gossamer_ast::expr::ExprKind;
        gossamer_ast::visitor::walk_expr_mut(self, e);
        match &mut e.kind {
            ExprKind::Path(path) if path.segments.len() > 1 => self.substitute_path(path),
            ExprKind::Struct { path, .. } => self.substitute_path(path),
            _ => {}
        }
    }
}

impl SubstTypeParam<'_> {
    /// Replaces a leading parameter segment of `path` with the segments of
    /// the path type it stands for, its type arguments written as a
    /// turbofish. A parameter standing for a type that is not a path
    /// (a tuple, an array) has no expression spelling and is left for the
    /// resolver to report.
    fn substitute_path(&self, path: &mut gossamer_ast::expr::PathExpr) {
        use gossamer_ast::expr::PathSegment;
        use gossamer_ast::ty::TypeKind;
        let Some(first) = path.segments.first() else {
            return;
        };
        if !first.generics.is_empty() {
            return;
        }
        let Some((_, replacement)) = self
            .substitutions
            .iter()
            .find(|(param, _)| *param == first.name.name)
        else {
            return;
        };
        let TypeKind::Path(tp) = &replacement.kind else {
            return;
        };
        let lead = tp.segments.iter().map(|seg| PathSegment {
            name: seg.name.clone(),
            generics: seg.generics.clone(),
        });
        path.segments = lead.chain(path.segments.drain(1..)).collect();
    }
}

