#![allow(missing_docs)]

// A read of an element's tag or payload leaves the vector it came from
// shared: the copy-on-write pass gives a vector a buffer of its own only
// before a write reaches through it. A vector reached through a shared
// receiver is read by every goroutine that holds the receiver, so an unshare
// there rewrites a header others are reading.

mod common;

use gossamer_hir::{lift_closures, lower_source_file};
use gossamer_lex::SourceMap;
use gossamer_mir::{
    Body, ConstValue, Local, Operand, Rvalue, StatementKind, Terminator, collect_program_effects,
    inline_general, inline_small_callees, inline_trivial_wrappers, lower_program, optimise,
    optimise_debug,
};
use gossamer_parse::autoderive::parse_with_autoderive;
use gossamer_resolve::resolve_source_file;
use gossamer_types::{TyCtxt, typecheck_source_file};

/// Lowers `source` and runs the optimiser a native build runs on each body.
fn lower(source: &str) -> Vec<Body> {
    let (mut bodies, tcx) = common::lower(source);
    for body in &mut bodies {
        optimise(body, &tcx);
    }
    bodies
}

/// Lowers `source` and runs the pipeline an unoptimised native build runs,
/// with the program's effect summaries.
fn lower_debug(source: &str) -> Vec<Body> {
    let mut map = SourceMap::new();
    let file = map.add_file("test.gos", source.to_string());
    let (mut sf, parse_diags) = parse_with_autoderive(source, file);
    assert!(parse_diags.is_empty(), "parse: {parse_diags:?}");
    let (mut resolutions, _) = resolve_source_file(&sf);
    let _ = gossamer_types::normalize_caller_side_spellings(&mut sf, &mut resolutions);
    let mut tcx = TyCtxt::new();
    let (table, diagnostics) = typecheck_source_file(&sf, &resolutions, &mut tcx);
    assert!(diagnostics.is_empty(), "typecheck: {diagnostics:?}");
    let hir = lower_source_file(&sf, &resolutions, &table, &mut tcx);
    let hir = lift_closures(hir, &mut tcx);
    let mut bodies = lower_program(&hir, &mut tcx);
    let effects = collect_program_effects(&hir, &tcx);
    for body in &mut bodies {
        optimise_debug(body, &tcx, &effects);
    }
    bodies
}

fn body<'a>(bodies: &'a [Body], name: &str) -> &'a Body {
    bodies
        .iter()
        .find(|body| body.name == name)
        .unwrap_or_else(|| panic!("no body {name}"))
}

fn unshares(body: &Body) -> usize {
    body.blocks
        .iter()
        .flat_map(|block| &block.stmts)
        .filter(|stmt| {
            matches!(
                &stmt.kind,
                StatementKind::Assign { rvalue: Rvalue::CallIntrinsic { name, .. }, .. }
                    if *name == "gos_rt_vec_unshare"
            )
        })
        .count()
}

/// Unshares of a vector read out of a field of the receiver, local 1: copies
/// of `self.field`, followed through plain copies.
fn unshares_of_receiver_fields(body: &Body) -> usize {
    let mut from_self: Vec<Local> = Vec::new();
    for _ in 0..body.locals.len() {
        for stmt in body.blocks.iter().flat_map(|block| &block.stmts) {
            if let StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(src)),
            } = &stmt.kind
                && place.projection.is_empty()
                && !from_self.contains(&place.local)
                && ((src.local == Local(1) && !src.projection.is_empty())
                    || (src.projection.is_empty() && from_self.contains(&src.local)))
            {
                from_self.push(place.local);
            }
        }
    }
    body.blocks
        .iter()
        .flat_map(|block| &block.stmts)
        .filter(|stmt| {
            matches!(
                &stmt.kind,
                StatementKind::Assign { rvalue: Rvalue::CallIntrinsic { name, args }, .. }
                    if *name == "gos_rt_vec_unshare"
                        && matches!(args.first(), Some(Operand::Copy(p))
                            if p.projection.is_empty() && from_self.contains(&p.local))
            )
        })
        .count()
}

#[test]
fn reading_an_optional_field_of_an_element_unshares_nothing() {
    let bodies = lower(
        "struct Route { method: String, view: Option<Fn(i64) -> i64> }\n\
         struct Urls { routes: Vec<Route> }\n\
         impl Urls {\n\
         fn find(&self, method: String) -> Option<Fn(i64) -> i64> {\n\
         for i in 0..self.routes.len() {\n\
         let r = self.routes[i]\n\
         if r.method == method { if let Some(view) = r.view { return Some(view) } }\n\
         }\n\
         None\n\
         }\n\
         }\n",
    );
    assert_eq!(unshares(body(&bodies, "Urls::find")), 0);
}

#[test]
fn copying_an_element_with_boxed_optional_fields_unshares_nothing() {
    let bodies = lower(
        "struct Login { permission: String, staff: bool }\n\
         struct Route { method: String, login: Option<Login> }\n\
         struct Urls { routes: Vec<Route> }\n\
         fn guarded(method: String) -> Route {\n\
         Route { method, login: Some(Login { permission: method, staff: true }) }\n\
         }\n\
         impl Urls {\n\
         fn named(&self) -> Vec<Route> {\n\
         let mut out: Vec<Route> = #[]\n\
         for i in 0..self.routes.len() {\n\
         let r = self.routes[i]\n\
         if r.method != \"\" { out.push(r) }\n\
         }\n\
         out\n\
         }\n\
         }\n",
    );
    let named = body(&bodies, "Urls::named");
    let copies_children = named.blocks.iter().flat_map(|b| &b.stmts).any(|stmt| {
        matches!(
            &stmt.kind,
            StatementKind::Assign { rvalue: Rvalue::CallIntrinsic { name, .. }, .. }
                if *name == "gos_rt_aggr_retain_children"
        )
    });
    assert!(
        copies_children,
        "the element copy retains its boxed children"
    );
    assert_eq!(unshares_of_receiver_fields(named), 0);
}

#[test]
fn copying_an_element_with_a_nested_struct_unshares_nothing() {
    let bodies = lower(
        "struct Policy { owner: Option<String>, session: Option<bool> }\n\
         struct Route { method: String, view: Option<Fn(i64) -> i64>, policy: Policy }\n\
         struct Urls { routes: Vec<Route> }\n\
         impl Urls {\n\
         fn find(&self, method: String) -> (Option<Fn(i64) -> i64>, Vec<String>) {\n\
         let mut out: Vec<String> = #[]\n\
         for i in 0..self.routes.len() {\n\
         let r = self.routes[i]\n\
         if r.method == method { if let Some(view) = r.view { return (Some(view), out) } }\n\
         if !out.contains(r.method) { out.push(r.method) }\n\
         }\n\
         (None, out)\n\
         }\n\
         }\n",
    );
    assert_eq!(unshares_of_receiver_fields(body(&bodies, "Urls::find")), 0);
}

#[test]
fn writing_a_vector_below_a_nested_struct_of_an_element_still_unshares() {
    let bodies = lower(
        "struct Inner { items: Vec<i64> }\n\
         struct Bag { name: String, inner: Inner }\n\
         fn fill(mut bags: Vec<Bag>) -> i64 {\n\
         bags[0].inner.items.push(1)\n\
         bags[0].inner.items[0] = 2\n\
         bags.len()\n\
         }\n",
    );
    assert!(unshares(body(&bodies, "fill")) > 0);
}

#[test]
fn reading_an_enum_element_tag_unshares_nothing() {
    let bodies = lower(
        "enum Segment { Literal(String), Capture(String) }\n\
         fn count(segments: Vec<Segment>) -> i64 {\n\
         let mut n = 0\n\
         for i in 0..segments.len() {\n\
         match segments[i] { Segment::Literal(_) => n += 1, Segment::Capture(_) => () }\n\
         }\n\
         n\n\
         }\n",
    );
    assert_eq!(unshares(body(&bodies, "count")), 0);
}

#[test]
fn writing_through_an_optional_vector_of_an_element_still_unshares() {
    let bodies = lower(
        "struct Bag { items: Option<Vec<i64>> }\n\
         fn fill(mut bags: Vec<Bag>) -> i64 {\n\
         if let Some(mut items) = bags[0].items { items.push(1); bags[0].items = Some(items) }\n\
         bags.len()\n\
         }\n",
    );
    assert!(unshares(body(&bodies, "fill")) > 0);
}

#[test]
fn an_unoptimised_build_hands_an_element_to_a_reader_without_unsharing() {
    let bodies = lower_debug(
        "fn width(row: Vec<i64>) -> i64 { row.len() }\n\
         struct Grid { rows: Vec<Vec<i64>> }\n\
         impl Grid {\n\
         fn total(&self) -> i64 {\n\
         let mut n = 0\n\
         for i in 0..self.rows.len() { n += width(self.rows[i]) }\n\
         n\n\
         }\n\
         }\n",
    );
    assert_eq!(unshares(body(&bodies, "Grid::total")), 0);
}

#[test]
fn an_unoptimised_build_still_unshares_before_a_callee_writes_an_element() {
    let bodies = lower_debug(
        "fn grow(row: &mut Vec<i64>) { row.push(1) }\n\
         fn f(mut rows: Vec<Vec<i64>>) -> i64 {\n\
         grow(&mut rows[0])\n\
         rows.len()\n\
         }\n",
    );
    assert!(unshares(body(&bodies, "f")) > 0);
}

#[test]
fn moving_fields_out_of_a_copied_element_unshares_nothing() {
    let bodies = lower(
        "struct Route { method: String, view: Option<Fn(i64) -> i64>, tags: Vec<String> }\n\
         struct Urls { routes: Vec<Route> }\n\
         impl Urls {\n\
         fn methods(&self) -> Vec<String> {\n\
         let mut out: Vec<String> = #[]\n\
         for i in 0..self.routes.len() {\n\
         let r = self.routes[i]\n\
         out.push(r.method)\n\
         }\n\
         out\n\
         }\n\
         }\n",
    );
    assert_eq!(
        unshares_of_receiver_fields(body(&bodies, "Urls::methods")),
        0
    );
}

#[test]
fn writing_a_vector_field_of_a_copied_element_still_unshares() {
    let bodies = lower(
        "struct Route { method: String, tags: Vec<String> }\n\
         fn tag(mut routes: Vec<Route>) -> i64 {\n\
         let mut r = routes[0]\n\
         r.tags.push(\"x\")\n\
         routes[0] = r\n\
         routes.len()\n\
         }\n",
    );
    assert!(unshares(body(&bodies, "tag")) > 0);
}

/// Unshares of the vector the first parameter holds.
fn unshares_of_first_parameter(body: &Body) -> usize {
    body.blocks
        .iter()
        .flat_map(|block| &block.stmts)
        .filter(|stmt| {
            matches!(
                &stmt.kind,
                StatementKind::Assign { rvalue: Rvalue::CallIntrinsic { name, args }, .. }
                    if *name == "gos_rt_vec_unshare"
                        && matches!(args.first(), Some(Operand::Copy(p))
                            if p.projection.is_empty() && p.local == Local(1))
            )
        })
        .count()
}

#[test]
fn building_rows_from_the_lists_of_other_rows_leaves_those_shared() {
    let bodies = lower(
        "struct Item { id: i64, tags: Vec<String> }\n\
         fn looped(items: Vec<Item>) -> Vec<Item> {\n\
         let mut out: Vec<Item> = #[]\n\
         for it in items { out.push(Item { id: it.id, tags: it.tags }) }\n\
         out\n\
         }\n\
         fn mapped(items: Vec<Item>, n: i64) -> Vec<Item> {\n\
         items.iter().take(n).map(|it| Item { id: it.id, tags: it.tags }).collect()\n\
         }\n",
    );
    assert_eq!(unshares_of_first_parameter(body(&bodies, "looped")), 0);
    assert_eq!(unshares_of_first_parameter(body(&bodies, "mapped")), 0);
}

#[test]
fn a_mapped_struct_literal_takes_one_copy_of_each_list() {
    let bodies = lower(
        "struct Item { id: i64, tags: Vec<String> }\n\
         fn mapped(items: Vec<Item>) -> Vec<Item> {\n\
         items.iter().map(|it| { let id = it.id + 1\n Item { id, tags: it.tags } }).collect()\n\
         }\n",
    );
    let copies = body(&bodies, "mapped")
        .blocks
        .iter()
        .filter(|block| {
            matches!(&block.terminator, Terminator::Call { callee: Operand::Const(ConstValue::Str(name)), .. }
                if name.starts_with("gos_rt_vec_clone") || name == "gos_rt_vec_own_field")
        })
        .count();
    assert_eq!(copies, 1);
}

#[test]
fn keeping_a_list_read_out_of_a_row_still_unshares() {
    let bodies = lower(
        "struct Item { id: i64, tags: Vec<String> }\n\
         fn fill(mut items: Vec<Item>) -> i64 {\n\
         items[0].tags.push(\"x\")\n\
         items.len()\n\
         }\n",
    );
    assert!(unshares_of_first_parameter(body(&bodies, "fill")) > 0);
}

#[test]
fn encoding_rows_that_hold_lists_leaves_the_outer_list_shared() {
    let (mut bodies, tcx) = common::lower(
        r#"
use std::encoding::json

struct Row {
    id: i64
    tags: Vec<String>
}

struct Page {
    rows: Vec<Row>
}

fn text(page: Page) -> String {
    json::encode(page).unwrap_or("")
}

fn main() {
    let page = Page { rows: #[Row { id: 1, tags: #["a", "b"] }] }
    println(text(page))
}
"#,
    );
    // The element's own walk is written into the outer one, as a native build
    // writes it, so the steps are handed places inside the list's elements.
    inline_trivial_wrappers(&mut bodies, &tcx);
    inline_small_callees(&mut bodies, &tcx);
    inline_general(&mut bodies, &tcx);
    for body in &mut bodies {
        optimise(body, &tcx);
    }
    let walks: Vec<&Body> = bodies
        .iter()
        .filter(|body| body.name.starts_with("__gos_serde_"))
        .collect();
    let names: Vec<&str> = bodies.iter().map(|body| body.name.as_str()).collect();
    assert!(!walks.is_empty(), "no encoder among {names:?}");
    for walk in walks {
        assert_eq!(unshares(walk), 0, "{} only reads its value", walk.name);
    }
}
