//! Rewrites a std free function named in value position into the
//! closure that calls it.
//!
//! `xs.map(math::abs)` and `xs.map(|x| math::abs(x))` mean the same
//! thing, but only the second has a shape every tier lowers: the VM
//! models a std function as a callable builtin value, while the
//! compiled tiers need a concrete symbol to take the address of. This
//! pass writes the second form for the author, after resolution and
//! before type checking, so the checker, HIR, and every tier's codegen
//! only ever see a closure - the same normalisation
//! [`gossamer_resolve::resolve_named_arguments`] performs for labelled
//! and defaulted arguments.
//!
//! The arity comes from the stdlib signature catalogue, so a function
//! the catalogue does not describe is left alone. A path the resolver
//! bound to an item or a local of this compilation unit is left alone
//! too: a user module is free to declare a `sort::by_key` of its own,
//! and its arity is the declaration's, not the catalogue's.

#![forbid(unsafe_code)]

use gossamer_ast::visitor::{VisitorMut, walk_expr_mut};
use std::collections::HashMap;

use gossamer_ast::{
    BinaryOp, ClosureParam, Expr, ExprKind, Ident, Item, ItemKind, ModBody, Mutability, NodeId,
    NodeIdGenerator, PathExpr, Pattern, PatternKind, SourceFile, StructBody,
};
use gossamer_resolve::{DefKind, Resolution, Resolutions};

/// Prefix of the parameter names this pass introduces. Not writable as
/// a source identifier the author could collide with.
const ETA_PARAM_PREFIX: &str = "__gos_eta";

/// Expands every std free function used as a value into the closure
/// that calls it. Returns the number of paths rewritten.
pub fn expand_std_fn_values(sf: &mut SourceFile, resolutions: &mut Resolutions) -> usize {
    let mut ids = NodeIdGenerator::new();
    while ids.issued() < sf.next_node_id {
        let _ = ids.next();
    }
    let mut tuple_variants = HashMap::new();
    collect_tuple_variants(&sf.items, resolutions, &mut tuple_variants);
    let mut assoc_fns = HashMap::new();
    collect_assoc_fns(&sf.items, &mut assoc_fns);
    let mut pass = Expand {
        ids: &mut ids,
        resolutions,
        tuple_variants,
        assoc_fns,
        rewritten: 0,
    };
    pass.visit_source_file(sf);
    let rewritten = pass.rewritten;
    sf.next_node_id = ids.issued();
    rewritten
}

struct Expand<'a> {
    ids: &'a mut NodeIdGenerator,
    resolutions: &'a mut Resolutions,
    /// Payload arity of every tuple variant this unit declares, keyed by
    /// the enum's declared path (`ui::Event`) and the variant's name, so
    /// same-named enums in different modules stay apart.
    tuple_variants: HashMap<(String, String), usize>,
    /// Parameter count of every associated function (one with no `self`)
    /// a type this unit declares carries, keyed by the type's name and the
    /// function's.
    assoc_fns: HashMap<(String, String), usize>,
    rewritten: usize,
}

/// Records the parameter count of each associated function `items` declare
/// for a type, in its body or in an `impl`, at any module depth.
fn collect_assoc_fns(items: &[Item], out: &mut HashMap<(String, String), usize>) {
    let record =
        |out: &mut HashMap<(String, String), usize>, owner: &str, decl: &gossamer_ast::FnDecl| {
            if decl
                .params
                .iter()
                .all(|param| !matches!(param, gossamer_ast::FnParam::Receiver(_)))
            {
                out.insert(
                    (owner.to_string(), decl.name.name.clone()),
                    decl.params.len(),
                );
            }
        };
    for item in items {
        match &item.kind {
            ItemKind::Struct(decl) => {
                for inner in &decl.items {
                    if let gossamer_ast::ImplItem::Fn(f) = inner {
                        record(out, &decl.name.name, f);
                    }
                }
            }
            ItemKind::Impl(decl) => {
                let gossamer_ast::TypeKind::Path(path) = &decl.self_ty.kind else {
                    continue;
                };
                let Some(owner) = path.segments.last().map(|s| s.name.name.clone()) else {
                    continue;
                };
                for inner in &decl.items {
                    if let gossamer_ast::ImplItem::Fn(f) = inner {
                        record(out, &owner, f);
                    }
                }
            }
            ItemKind::Mod(decl) => {
                if let ModBody::Inline(inner) = &decl.body {
                    collect_assoc_fns(inner, out);
                }
            }
            _ => {}
        }
    }
}

/// Records the payload arity of each tuple variant `items` declare, at any
/// module depth.
fn collect_tuple_variants(
    items: &[Item],
    resolutions: &Resolutions,
    out: &mut HashMap<(String, String), usize>,
) {
    for item in items {
        match &item.kind {
            ItemKind::Enum(decl) => {
                let Some(owner) = resolutions
                    .definition_of(item.id)
                    .and_then(|def| resolutions.path_of(def))
                    .map(|path| path.join("::"))
                else {
                    continue;
                };
                for variant in &decl.variants {
                    if let StructBody::Tuple(fields) = &variant.body
                        && !fields.is_empty()
                    {
                        out.insert((owner.clone(), variant.name.name.clone()), fields.len());
                    }
                }
            }
            ItemKind::Mod(decl) => {
                if let ModBody::Inline(inner) = &decl.body {
                    collect_tuple_variants(inner, resolutions, out);
                }
            }
            _ => {}
        }
    }
}

impl Expand<'_> {
    /// Parameter count of the associated function `Type::name` names, when
    /// `Type` is a struct or enum this unit declares: such a path in value
    /// position is that function, as a free function's path is.
    fn assoc_fn_arity(&self, node: NodeId, path: &PathExpr) -> Option<usize> {
        let [.., owner, name] = path.segments.as_slice() else {
            return None;
        };
        let kind = match self.resolutions.get(node)? {
            Resolution::Def { kind, .. } => kind,
            Resolution::Import { .. } => {
                let def = self.resolutions.import_def(node)?;
                self.resolutions.kind_of(def)?
            }
            _ => return None,
        };
        if !matches!(kind, DefKind::Struct | DefKind::Enum) {
            return None;
        }
        self.assoc_fns
            .get(&(owner.name.name.clone(), name.name.name.clone()))
            .copied()
    }

    /// Arity of the std function `path` names, or `None` when the path
    /// is not a catalogued std free function.
    fn std_fn_arity(path: &PathExpr) -> Option<usize> {
        let segments: Vec<&str> = path.segments.iter().map(|s| s.name.name.as_str()).collect();
        // The prelude's one-payload constructors are functions of their
        // payload wherever a callable is taken: `r.and_then(Ok)`.
        if matches!(
            segments.as_slice(),
            ["Some" | "Ok" | "Err"] | ["Option", "Some"] | ["Result", "Ok" | "Err"]
        ) {
            return Some(1);
        }
        // Taken as a value, a prelude printer renders the one value it is
        // handed, as `|x| println(x)` does.
        if matches!(
            segments.as_slice(),
            ["print" | "println" | "eprint" | "eprintln"]
        ) {
            return Some(1);
        }
        let stripped: &[&str] = match segments.as_slice() {
            ["std", rest @ ..] => rest,
            other => other,
        };
        // A module-qualified, all-lowercase path is the shape a std free
        // function has; a leading capital is an associated function on a
        // type, whose receiver the catalogue does not describe.
        if stripped.len() < 2
            || !stripped
                .iter()
                .all(|seg| seg.chars().next().is_some_and(char::is_lowercase))
        {
            return None;
        }
        let (name, modules) = stripped.split_last()?;
        let shape = crate::stdlib_signatures::function_shape_for_path(modules, name)?;
        Some(shape.params.len())
    }

    /// Payload arity of the tuple variant `path` names as `Enum::Variant`,
    /// which is a function of its payload wherever a callable is taken.
    fn tuple_variant_arity(&self, node: NodeId, path: &PathExpr) -> Option<usize> {
        let [.., _, variant] = path.segments.as_slice() else {
            return None;
        };
        let owner = self.enum_identity(node, path)?;
        self.tuple_variants
            .get(&(owner, variant.name.name.clone()))
            .copied()
    }

    /// Declared path of the enum `path` names a variant of, from what the
    /// resolver bound its head to: the enum itself, a variant imported
    /// bare, or a module the remaining segments descend through.
    fn enum_identity(&self, node: NodeId, path: &PathExpr) -> Option<String> {
        let (def, kind) = match self.resolutions.get(node)? {
            Resolution::Def { def, kind } => (def, kind),
            Resolution::Import { .. } => {
                let def = self.resolutions.import_def(node)?;
                (def, self.resolutions.kind_of(def)?)
            }
            _ => return None,
        };
        let declared = self.resolutions.path_of(def)?;
        match kind {
            DefKind::Enum => Some(declared.join("::")),
            DefKind::Variant => declared.split_last().map(|(_, owner)| owner.join("::")),
            DefKind::Mod => {
                let inner = &path.segments[1..path.segments.len() - 1];
                let segments: Vec<String> = declared
                    .iter()
                    .cloned()
                    .chain(inner.iter().map(|s| s.name.name.clone()))
                    .collect();
                Some(segments.join("::"))
            }
            _ => None,
        }
    }

    /// Whether `expr` names something this compilation unit declares,
    /// which shadows any same-spelled entry in the std catalogue.
    fn resolves_locally(&self, expr: &Expr) -> bool {
        matches!(
            self.resolutions.get(expr.id),
            Some(Resolution::Local(_) | Resolution::Def { .. })
        )
    }

    /// Whether `path` is one of the prelude's printers.
    fn is_prelude_printer(path: &PathExpr) -> bool {
        matches!(
            path.segments.as_slice(),
            [segment] if matches!(segment.name.name.as_str(), "print" | "println" | "eprint" | "eprintln")
        )
    }

    /// `__concat(arg)`: the rendering a printer's lone argument goes through
    /// when written in source, so a printer taken as a value prints as the
    /// written call does. `__concat` is a prelude value, resolved as the
    /// printer `printer` names is.
    fn rendered(&mut self, arg: Expr, printer: &Expr) -> Expr {
        let callee = Expr::new(
            self.ids.next(),
            printer.span,
            ExprKind::Path(PathExpr::single("__concat".to_string())),
        );
        if let Some(resolution) = self.resolutions.get(printer.id) {
            self.resolutions.insert(callee.id, resolution);
        }
        Expr::new(
            self.ids.next(),
            printer.span,
            ExprKind::Call {
                callee: Box::new(callee),
                args: vec![arg],
            },
        )
    }

    /// Builds `|p0, .., pn| path(p0, .., pn)` around `path`. The pass runs
    /// after resolution, so it records what each new path names: an argument
    /// its parameter, and the callee what `path` itself resolved to.
    fn eta_expand(&mut self, path: &PathExpr, expr: &Expr, arity: usize) -> ExprKind {
        let names: Vec<String> = (0..arity)
            .map(|i| format!("{ETA_PARAM_PREFIX}{i}"))
            .collect();
        let params: Vec<ClosureParam> = names
            .iter()
            .map(|name| ClosureParam {
                pattern: Pattern::new(
                    self.ids.next(),
                    expr.span,
                    PatternKind::Ident {
                        mutability: Mutability::Immutable,
                        name: Ident { name: name.clone() },
                        subpattern: None,
                    },
                ),
                ty: None,
            })
            .collect();
        let args: Vec<Expr> = names
            .iter()
            .zip(&params)
            .map(|(name, param)| {
                let arg = Expr::new(
                    self.ids.next(),
                    expr.span,
                    ExprKind::Path(PathExpr::single(name.clone())),
                );
                self.resolutions
                    .insert(arg.id, Resolution::Local(param.pattern.id));
                arg
            })
            .collect();
        let args = if Self::is_prelude_printer(path) {
            args.into_iter()
                .map(|arg| self.rendered(arg, expr))
                .collect()
        } else {
            args
        };
        let callee = Expr::new(self.ids.next(), expr.span, ExprKind::Path(path.clone()));
        if let Some(resolution) = self.resolutions.get(expr.id) {
            self.resolutions.insert(callee.id, resolution);
        }
        let body = Expr::new(
            self.ids.next(),
            expr.span,
            ExprKind::Call {
                callee: Box::new(callee),
                args,
            },
        );
        ExprKind::Closure {
            params,
            ret: None,
            body: Box::new(body),
        }
    }
}

impl VisitorMut for Expand<'_> {
    fn visit_expr(&mut self, expr: &mut Expr) {
        // A path in callee position is an ordinary call, not a value.
        if let ExprKind::Call { callee, args } = &mut expr.kind {
            if matches!(callee.kind, ExprKind::Path(_)) {
                for arg in args.iter_mut() {
                    self.visit_expr(arg);
                }
                return;
            }
        }
        // `x |> path` calls `path`, so its right side is a callee too.
        if let ExprKind::Binary { op, lhs, rhs } = &mut expr.kind {
            if *op == BinaryOp::PipeGt && matches!(rhs.kind, ExprKind::Path(_)) {
                self.visit_expr(lhs);
                return;
            }
        }
        walk_expr_mut(self, expr);
        let variant_arity = match &expr.kind {
            ExprKind::Path(path) => self
                .tuple_variant_arity(expr.id, path)
                .or_else(|| self.assoc_fn_arity(expr.id, path)),
            _ => None,
        };
        if variant_arity.is_none() && self.resolves_locally(expr) {
            return;
        }
        let Some(arity) = variant_arity.or_else(|| match &expr.kind {
            ExprKind::Path(path) => Self::std_fn_arity(path),
            _ => None,
        }) else {
            return;
        };
        let ExprKind::Path(path) = expr.kind.clone() else {
            return;
        };
        expr.kind = self.eta_expand(&path, expr, arity);
        self.rewritten += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gossamer_lex::SourceMap;

    fn expand(source: &str) -> (SourceFile, usize) {
        let mut map = SourceMap::new();
        let file = map.add_file("eta.gos".to_string(), source.to_string());
        let (mut sf, diags) = gossamer_parse::parse_source_file(source, file);
        assert!(diags.is_empty(), "parse errors: {diags:?}");
        let (mut resolutions, _) = gossamer_resolve::resolve_source_file(&sf);
        let count = expand_std_fn_values(&mut sf, &mut resolutions);
        (sf, count)
    }

    #[test]
    fn a_std_fn_in_value_position_becomes_a_closure() {
        let (_sf, count) = expand("fn main() { let v = #[1.0].map(math::abs) }");
        assert_eq!(count, 1);
    }

    #[test]
    fn a_prelude_constructor_in_value_position_becomes_a_closure() {
        let (_sf, count) = expand("fn main() { let v = Some(1).map(Some) }");
        assert_eq!(count, 1);
    }

    #[test]
    fn a_prelude_printer_in_value_position_becomes_a_closure() {
        let (sf, count) =
            expand("fn main() { Some(1).map(println)\n #[1].for_each(print)\n println(2) }");
        assert_eq!(count, 2);
        let mut printer = gossamer_ast::Printer::new();
        printer.print_source_file(&sf);
        let rendered = printer.finish();
        assert!(
            rendered.contains("println(__concat(") && rendered.contains("print(__concat("),
            "a printer taken as a value renders its argument as the written call does: {rendered}"
        );
    }

    #[test]
    fn a_tuple_variant_in_value_position_becomes_a_closure() {
        let (_sf, count) = expand(
            "enum Shape { Circle(i64) }\nfn main() { let v = #[1].map(Shape::Circle)\n let c = Shape::Circle(2) }",
        );
        assert_eq!(count, 1);
    }

    #[test]
    fn a_unit_variant_is_not_mistaken_for_a_same_named_enums_tuple_variant() {
        let (_sf, count) = expand(
            "mod a { pub enum Event { Pressed(String) } }\nmod b { pub enum Event { Pressed }\nfn f() { let e = Event::Pressed } }",
        );
        assert_eq!(count, 0);
    }

    #[test]
    fn a_module_qualified_tuple_variant_in_value_position_becomes_a_closure() {
        let (_sf, count) = expand(
            "mod ui { pub enum Event { Key(i64) } }\nfn main() { let v = #[1].map(ui::Event::Key) }",
        );
        assert_eq!(count, 1);
    }

    #[test]
    fn a_std_fn_being_called_is_left_alone() {
        let (_sf, count) = expand("fn main() { let v = math::abs(-1.0) }");
        assert_eq!(count, 0);
    }

    #[test]
    fn a_path_outside_the_stdlib_is_left_alone() {
        let (_sf, count) = expand("fn main() { let v = #[1].map(mymod::helper) }");
        assert_eq!(count, 0);
    }

    #[test]
    fn a_std_module_outside_the_first_class_value_table_expands_too() {
        let (_sf, count) = expand("fn main() { let v = #[\"a\"].map(base64::encode) }");
        assert_eq!(count, 1);
    }

    #[test]
    fn a_locally_declared_module_shadows_the_catalogue() {
        let (_sf, count) = expand(
            "mod sort { pub fn by_key(a: i64, b: i64, c: i64) -> i64 { a } }\nfn main() { let f = sort::by_key }",
        );
        assert_eq!(count, 0);
    }

    #[test]
    fn a_std_fn_with_no_catalogued_signature_is_left_alone() {
        let (_sf, count) = expand("fn main() { let v = #[1].map(math::not_a_real_function) }");
        assert_eq!(count, 0);
    }

    #[test]
    fn the_expanded_closure_takes_one_parameter_per_declared_one() {
        let (sf, count) = expand("fn main() { let f = strings::repeat }");
        assert_eq!(count, 1);
        let rendered = format!("{sf:?}");
        assert!(
            rendered.contains("__gos_eta0") && rendered.contains("__gos_eta1"),
            "two-parameter std fn should expand to a two-parameter closure: {rendered}"
        );
    }
}
