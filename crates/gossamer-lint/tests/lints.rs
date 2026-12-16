//! Stream C.2 - per-lint regression coverage.
//! Each lint is exercised by a small Gossamer snippet and asserted
//! to fire (or not fire) at the expected place. New lints must add a
//! matching test here.

use gossamer_diagnostics::Diagnostic;
use gossamer_lex::SourceMap;
use gossamer_lint::{DAY_ONE_LINTS, Level, Registry, apply_attributes, lint_explanation, run};
use gossamer_parse::parse_source_file;

fn lint(source: &str) -> Vec<Diagnostic> {
    lint_with(source, Registry::with_defaults())
}

fn lint_with(source: &str, registry: Registry) -> Vec<Diagnostic> {
    let mut map = SourceMap::new();
    let file = map.add_file("t.gos", source.to_string());
    let (sf, parse_diags) = parse_source_file(source, file);
    assert!(parse_diags.is_empty(), "parse errors: {parse_diags:?}");
    run(&sf, source, &registry)
}

fn has_code(diags: &[Diagnostic], code: &str) -> bool {
    diags.iter().any(|d| d.code.as_str() == code)
}

#[test]
fn unused_variable_fires_on_let_without_use() {
    let diags = lint("fn main() { let x = 1i64 }\n");
    assert!(has_code(&diags, "GL0001"), "got {:?}", diags_codes(&diags));
}

#[test]
fn shadowed_binding_fires_on_a_nested_let_hiding_an_outer_let_mut() {
    let diags = lint(
        "fn main() {\n let ok = true\n let mut status = 1i64\n if ok {\n let status = 2i64\n println(status)\n }\n println(status)\n}\n",
    );
    assert!(has_code(&diags, "GL0008"), "got {:?}", diags_codes(&diags));
}

#[test]
fn shadowed_binding_allows_a_nested_let_over_an_immutable_or_derived_binding() {
    let immutable = lint(
        "fn main() {\n let n = 1i64\n if n > 0 {\n let n = 2i64\n println(n)\n }\n println(n)\n}\n",
    );
    assert!(
        !has_code(&immutable, "GL0008"),
        "{:?}",
        diags_codes(&immutable)
    );
    let derived = lint(
        "fn main() {\n let mut s = 1i64\n s += 1\n if s > 0 {\n let s = s * 2\n println(s)\n }\n}\n",
    );
    assert!(!has_code(&derived, "GL0008"), "{:?}", diags_codes(&derived));
}

#[test]
fn unused_variable_silenced_by_underscore_prefix() {
    let diags = lint("fn main() { let _x = 1i64 }\n");
    assert!(!has_code(&diags, "GL0001"));
}

#[test]
fn unused_variable_silenced_when_read_later() {
    let diags = lint("fn main() {\n let x = 1i64\n let _y: i64 = x\n}\n");
    assert!(!has_code(&diags, "GL0001"), "{:?}", diags_codes(&diags));
}

#[test]
fn unused_import_fires_on_free_standing_use() {
    let diags = lint("use fmt\nfn main() { }\n");
    assert!(has_code(&diags, "GL0002"));
}

#[test]
fn unused_import_silent_when_path_referenced() {
    let diags = lint("use fmt\nfn main() { fmt::println(\"hi\") }\n");
    assert!(!has_code(&diags, "GL0002"), "{:?}", diags_codes(&diags));
}

#[test]
fn grouped_stdlib_imports_used_by_top_level_statements_are_not_unused() {
    let diags = lint(
        "use std::{env, fs}\n\
         let root = env::args().first()\n\
         let exists = fs::exists(\".\")\n\
         println(\"{} {:?}\", exists, root)\n",
    );
    assert!(!has_code(&diags, "GL0002"), "got {:?}", diags_codes(&diags));
}

#[test]
fn unused_mut_variable_fires_when_never_reassigned() {
    let diags = lint("fn main() {\n let mut x = 1i64\n let _y: i64 = x\n}\n");
    assert!(has_code(&diags, "GL0003"), "{:?}", diags_codes(&diags));
}

#[test]
fn unused_mut_variable_silent_when_reassigned() {
    let diags = lint("fn main() {\n let mut x = 1i64\n x = 2i64\n let _y: i64 = x\n}\n");
    assert!(!has_code(&diags, "GL0003"));
}

#[test]
fn unused_mut_variable_silent_when_indexed_place_is_written() {
    let diags = lint("fn main() {\n let mut c = [1, 2]\n c[0] = 3\n}\n");
    assert!(!has_code(&diags, "GL0003"), "{:?}", diags_codes(&diags));
}

#[test]
fn unused_mut_variable_silent_when_field_place_is_written() {
    let diags = lint(
        "struct Box { value: i64 }\nfn main() {\n let mut b = Box { value: 1 }\n b.value = 2\n}\n",
    );
    assert!(!has_code(&diags, "GL0003"), "{:?}", diags_codes(&diags));
}

#[test]
fn unused_mut_variable_silent_when_a_reflected_field_is_written() {
    let diags = lint(
        "#[derive(Default)]\nstruct P { x: i64 }\n\
         fn fill<T: Default>() -> T {\n let mut t = T::default()\n\
         for (name, _ty) in typeInfo::<T>() { field_of(t, name) = 1 }\n t\n}\n\
         fn main() { let _p = fill::<P>() }\n",
    );
    assert!(!has_code(&diags, "GL0003"), "{:?}", diags_codes(&diags));
}

#[test]
fn unused_mut_variable_silent_when_passed_by_mutable_reference() {
    let diags = lint(
        "fn change(value: &mut i64) { *value = 0 }\n\
         fn main() { let mut value = 1\n change(&mut value) }\n",
    );
    assert!(!has_code(&diags, "GL0003"), "{:?}", diags_codes(&diags));
}

#[test]
fn needless_return_fires_on_trailing_return_stmt() {
    let diags = lint("fn answer() -> i64 { return 42i64 }\n");
    assert!(has_code(&diags, "GL0004"), "{:?}", diags_codes(&diags));
}

#[test]
fn needless_bool_fires_on_if_true_else_false() {
    let diags = lint("fn demo(x: bool) -> bool { if x { true } else { false } }\n");
    assert!(has_code(&diags, "GL0005"), "{:?}", diags_codes(&diags));
}

#[test]
fn comparison_to_bool_literal_fires() {
    let diags = lint("fn demo(x: bool) -> bool { x == true }\n");
    assert!(has_code(&diags, "GL0006"), "{:?}", diags_codes(&diags));
}

#[test]
fn single_match_fires_on_one_arm_beside_a_wildcard_that_does_nothing() {
    let diags = lint("fn demo(x: Option<i64>) { match x { Some(v) => println(v), _ => () } }\n");
    assert!(has_code(&diags, "GL0007"), "{:?}", diags_codes(&diags));
}

#[test]
fn single_match_is_silent_on_an_exhaustive_lone_arm_and_on_let_chains() {
    let diags = lint(
        "enum K { A { id: i64 }, B { id: i64 } }\n\
         fn id(k: K) -> i64 { match k { K::A { id } | K::B { id } => id } }\n\
         fn same(o: Option<i64>, n: i64) -> i64 { if let Some(c) = o && c == n { return 0 }\n n }\n",
    );
    assert!(!has_code(&diags, "GL0007"), "{:?}", diags_codes(&diags));
    assert!(!has_code(&diags, "GL0021"), "{:?}", diags_codes(&diags));
}

#[test]
fn if_not_else_is_silent_on_else_if_chains() {
    let diags = lint(
        "fn pick(a: bool, b: bool, o: Option<i64>) -> i64 {\n\
         if !a { 1 } else if !b { 2 } else if let Some(v) = o { v } else if !a { 3 } else { 4 } }\n",
    );
    assert!(!has_code(&diags, "GL0034"), "{:?}", diags_codes(&diags));
}

#[test]
fn if_not_else_is_silent_on_a_let_chain_without_else() {
    let diags = lint(
        "fn f(o: Option<String>, flag: bool) { if let Some(s) = o && flag && !s.is_empty() { println(s) } }\n",
    );
    assert!(!has_code(&diags, "GL0034"), "{:?}", diags_codes(&diags));
}

#[test]
fn redundant_closure_is_silent_on_an_interpolated_string() {
    let diags = lint("fn show(xs: Vec<i64>) -> Vec<String> { xs.map(|x| f\"{x}\") }\n");
    assert!(!has_code(&diags, "GL0041"), "{:?}", diags_codes(&diags));
}

#[test]
fn same_arms_with_differently_typed_bindings_are_not_merged() {
    let diags = lint(
        "struct P { id: String }\nstruct Q { id: String }\n\
         enum C { A(P), B(Q), D(P) }\n\
         fn id(c: C) -> String { match c { C::A(p) => p.id, C::B(p) => p.id, C::D(p) => p.id } }\n",
    );
    assert_eq!(
        diags_codes(&diags)
            .iter()
            .filter(|c| **c == "GL0037")
            .count(),
        1,
        "{:?}",
        diags_codes(&diags)
    );
}

#[test]
fn shadowed_binding_fires_on_redeclared_let() {
    let diags = lint("fn main() {\n let x = 1i64\n let x = 2i64\n let _y: i64 = x\n}\n");
    assert!(has_code(&diags, "GL0008"), "{:?}", diags_codes(&diags));
}

#[test]
fn unchecked_result_fires_on_let_wildcard_ok() {
    let diags = lint("fn main() { let _ = Ok(1i64) }\n");
    assert!(has_code(&diags, "GL0009"), "{:?}", diags_codes(&diags));
}

#[test]
fn empty_block_fires_on_bare_brace_pair() {
    let diags = lint("fn main() { { } }\n");
    assert!(has_code(&diags, "GL0010"), "{:?}", diags_codes(&diags));
}

#[test]
fn empty_block_silent_on_else_less_if_let() {
    // The implicit else arm of an else-less `if let` is a
    // parser-synthesized empty block, not a user mistake.
    let diags =
        lint("fn main() {\n let m = Some(1i64)\n if let Some(n) = m { let _y: i64 = n }\n}\n");
    assert!(!has_code(&diags, "GL0010"), "{:?}", diags_codes(&diags));
}

#[test]
fn empty_block_silent_on_an_empty_fn_body_and_a_do_nothing_match_arm() {
    let diags =
        lint("fn stub() {}\nfn main() {\n stub()\n match 2i64 {\n 1 => stub()\n _ => {}\n }\n}\n");
    assert!(!has_code(&diags, "GL0010"), "{:?}", diags_codes(&diags));
}

#[test]
fn empty_block_silent_on_a_drain_loop_whose_condition_does_the_work() {
    let diags = lint(
        "fn main() {\n let mut xs = #[1, 2, 3]\n while xs.pop().is_some() {}\n println(f\"{xs.len()}\")\n}\n",
    );
    assert!(!has_code(&diags, "GL0010"), "{:?}", diags_codes(&diags));
}

#[test]
fn empty_block_still_fires_on_user_written_empty_else() {
    let diags = lint(
        "fn main() {\n let m = Some(1i64)\n if let Some(n) = m { let _y: i64 = n } else { }\n}\n",
    );
    assert!(has_code(&diags, "GL0010"), "{:?}", diags_codes(&diags));
}

#[test]
fn empty_else_silent_on_else_less_let_chain() {
    let diags = lint(
        "fn main() {\n let a = Some(1i64)\n if let Some(x) = a && x > 0 { let _y: i64 = x }\n}\n",
    );
    assert!(!has_code(&diags, "GL0026"), "{:?}", diags_codes(&diags));
}

#[test]
fn empty_else_reports_a_written_else_of_a_let_chain_once() {
    let diags = lint(
        "fn main() {\n let a = Some(1i64)\n let b = Some(2i64)\n if let Some(x) = a && let Some(y) = b && x > y { let _z: i64 = x } else { }\n}\n",
    );
    let count = diags.iter().filter(|d| d.code.as_str() == "GL0026").count();
    assert_eq!(count, 1, "{:?}", diags_codes(&diags));
}

#[test]
fn panic_in_main_fires_on_direct_call() {
    let diags = lint("fn main() { panic(\"bad\") }\n");
    assert!(has_code(&diags, "GL0011"), "{:?}", diags_codes(&diags));
}

#[test]
fn redundant_clone_fires_on_literal_receiver() {
    let diags = lint("fn main() { let _ = 1i64.clone() }\n");
    assert!(has_code(&diags, "GL0012"), "{:?}", diags_codes(&diags));
}

#[test]
fn double_negation_fires_on_not_not_expr() {
    let diags = lint("fn demo(x: bool) -> bool { !!x }\n");
    assert!(has_code(&diags, "GL0013"), "{:?}", diags_codes(&diags));
}

#[test]
fn self_assignment_fires_on_x_eq_x() {
    let diags = lint("fn demo(x: i64) { x = x }\n");
    assert!(has_code(&diags, "GL0014"), "{:?}", diags_codes(&diags));
}

#[test]
fn todo_macro_fires_on_todo_invocation() {
    // Gossamer has no user-defined macros; `todo` is a plain builtin
    // call. The lint still fires on invocations as a "finish me"
    // marker for work in progress.
    let diags = lint("fn main() { todo() }\n");
    assert!(has_code(&diags, "GL0015"), "{:?}", diags_codes(&diags));
}

#[test]
fn allow_level_silences_a_lint() {
    let mut registry = Registry::with_defaults();
    registry.set("unused_variable", Level::Allow);
    let diags = lint_with("fn main() { let x = 1i64 }\n", registry);
    assert!(!has_code(&diags, "GL0001"));
}

#[test]
fn deny_level_upgrades_to_error() {
    let mut registry = Registry::with_defaults();
    registry.set("unused_variable", Level::Deny);
    let diags = lint_with("fn main() { let x = 1i64 }\n", registry);
    assert!(diags.iter().any(|d| d.code.as_str() == "GL0001"
        && matches!(d.severity, gossamer_diagnostics::Severity::Error)));
}

#[test]
fn apply_attributes_respects_inline_allow() {
    let mut map = SourceMap::new();
    let source = "#[lint(allow(unused_variable))]\nfn main() { let x = 1i64 }\n";
    let file = map.add_file("t.gos", source.to_string());
    let (sf, _) = parse_source_file(source, file);
    let mut registry = Registry::with_defaults();
    for item in &sf.items {
        apply_attributes(&item.attrs, &mut registry);
    }
    let diags = run(&sf, source, &registry);
    assert!(!diags.iter().any(|d| d.code.as_str() == "GL0001"));
}

/// A method's `#[lint(allow(..))]` reaches its own body.
#[test]
fn item_allow_silences_only_that_item() {
    let source = concat!(
        "pub enum K { A, B }\n",
        "pub struct S { pub k: K }\n",
        "fn free(k: K) -> i64 {\n",
        "    match k {\n        K::A => 1,\n        K::B => 1,\n    }\n",
        "}\n",
        "impl S {\n",
        "    #[lint(allow(match_same_arms))]\n",
        "    pub fn method(&self) -> i64 {\n",
        "        match self.k {\n            K::A => 2,\n            K::B => 2,\n        }\n",
        "    }\n",
        "}\n",
    );
    let diags = lint(source);
    let hits: Vec<u32> = diags
        .iter()
        .filter(|d| d.code.as_str() == "GL0037")
        .filter_map(|d| d.labels.first().map(|l| l.location.span.start))
        .collect();
    assert_eq!(hits.len(), 1, "got {:?}", diags_codes(&diags));
    let method_start = source.find("impl S").unwrap() as u32;
    assert!(
        hits[0] < method_start,
        "the free function's arm is the one left standing"
    );
}

/// A free function's `#[lint(allow(..))]` does not reach the rest of the file.
#[test]
fn free_fn_allow_does_not_silence_a_method() {
    let source = concat!(
        "pub enum K { A, B }\n",
        "pub struct S { pub k: K }\n",
        "#[lint(allow(match_same_arms))]\n",
        "fn free(k: K) -> i64 {\n",
        "    match k {\n        K::A => 1,\n        K::B => 1,\n    }\n",
        "}\n",
        "impl S {\n",
        "    pub fn method(&self) -> i64 {\n",
        "        match self.k {\n            K::A => 2,\n            K::B => 2,\n        }\n",
        "    }\n",
        "}\n",
    );
    let diags = lint(source);
    let hits: Vec<u32> = diags
        .iter()
        .filter(|d| d.code.as_str() == "GL0037")
        .filter_map(|d| d.labels.first().map(|l| l.location.span.start))
        .collect();
    assert_eq!(hits.len(), 1, "got {:?}", diags_codes(&diags));
    let method_start = source.find("impl S").unwrap() as u32;
    assert!(
        hits[0] > method_start,
        "the method's arm is the one left standing"
    );
}

/// A file-level `#![lint(allow(..))]` covers every item, and an item may
/// still raise the level for itself.
#[test]
fn file_allow_covers_the_file_and_an_item_may_deny() {
    let source = concat!(
        "#![lint(allow(unused_variable))]\n",
        "fn quiet() { let x = 1i64 }\n",
        "#[lint(deny(unused_variable))]\n",
        "fn loud() { let y = 1i64 }\n",
    );
    let mut map = SourceMap::new();
    let file = map.add_file("t.gos", source.to_string());
    let (sf, parse_diags) = parse_source_file(source, file);
    assert!(parse_diags.is_empty(), "parse errors: {parse_diags:?}");
    let mut registry = Registry::with_defaults();
    apply_attributes(&sf.attrs, &mut registry);
    let diags = run(&sf, source, &registry);
    let hits: Vec<&Diagnostic> = diags
        .iter()
        .filter(|d| d.code.as_str() == "GL0001")
        .collect();
    assert_eq!(hits.len(), 1, "got {:?}", diags_codes(&diags));
    assert!(matches!(
        hits[0].severity,
        gossamer_diagnostics::Severity::Error
    ));
}

/// An import another `use` is rooted at is used by it.
#[test]
fn import_named_by_another_use_path_is_not_unused() {
    let diags =
        lint("use std::encoding\nuse encoding::json\nfn main() { let _ = json::parse(\"1\") }\n");
    assert!(!has_code(&diags, "GL0002"), "got {:?}", diags_codes(&diags));
}

#[test]
fn every_day_one_lint_has_an_explanation() {
    for id in DAY_ONE_LINTS {
        assert!(
            lint_explanation(id).is_some(),
            "lint `{id}` is missing an explanation",
        );
    }
}

#[test]
fn day_one_set_has_at_least_fifteen_lints() {
    assert!(DAY_ONE_LINTS.len() >= 15);
}

#[test]
fn if_same_then_else_fires_on_identical_bodies() {
    let diags = lint("fn f(c: bool) -> i64 { if c { 1 } else { 1 } }\n");
    assert!(has_code(&diags, "GL0019"), "got {:?}", diags_codes(&diags));
}

#[test]
fn if_same_then_else_ignores_same_length_different_bodies() {
    let diags = lint("fn f(c: bool) -> i64 { if c { 1 } else { 2 } }\n");
    assert!(!has_code(&diags, "GL0019"), "got {:?}", diags_codes(&diags));
}

#[test]
fn match_same_arms_fires_on_identical_bodies() {
    let diags = lint("fn f(n: i64) -> i64 { match n { 0 => 7, 1 => 7, _ => 9 } }\n");
    assert!(has_code(&diags, "GL0037"), "got {:?}", diags_codes(&diags));
}

#[test]
fn match_same_arms_ignores_same_length_different_bodies() {
    let diags = lint("fn f(n: i64) -> i64 { match n { 0 => 7, 1 => 8, _ => 9 } }\n");
    assert!(!has_code(&diags, "GL0037"), "got {:?}", diags_codes(&diags));
}

#[test]
fn match_same_arms_ignores_desugared_matches_bang() {
    let diags = lint("fn f(b: i64) -> bool { matches(b, 65 | 97) }\n");
    assert!(!has_code(&diags, "GL0037"), "got {:?}", diags_codes(&diags));
}

#[test]
fn unused_import_sees_type_position_paths() {
    let diags = lint(
        "use std::errors\nfn f() -> Result<(), errors::Error> { Ok(()) }\nfn main() { let _ = f() }\n",
    );
    assert!(!has_code(&diags, "GL0002"), "got {:?}", diags_codes(&diags));
}

#[test]
fn unused_variable_sees_struct_shorthand() {
    let diags = lint(
        "struct S { tags: i64 }\nfn main() { let tags = 1i64\n    let s = S { tags }\n    let _x: i64 = s.tags }\n",
    );
    assert!(!has_code(&diags, "GL0001"), "got {:?}", diags_codes(&diags));
}

#[test]
fn shadowed_binding_ignores_functional_rebind() {
    let diags = lint("fn f() -> i64 { let q = 1\n    let q = q + 1\n    q }\n");
    assert!(!has_code(&diags, "GL0008"), "got {:?}", diags_codes(&diags));
}

#[test]
fn match_same_arms_ignores_desugared_while_let() {
    let diags = lint(
        "fn f(xs: [i64]) -> i64 { let mut i = 0\n    while let Some(x) = xs.pop() { i += x }\n    i }\n",
    );
    assert!(!has_code(&diags, "GL0037"), "got {:?}", diags_codes(&diags));
}

#[test]
fn consecutive_assignment_fires_on_identical_statements() {
    let diags = lint("fn f() { let mut x = 0\n    x = 1\n    x = 1\n    println(\"{x}\") }\n");
    assert!(has_code(&diags, "GL0039"), "got {:?}", diags_codes(&diags));
}

#[test]
fn consecutive_assignment_ignores_same_length_different_values() {
    let diags = lint("fn f() { let mut x = 0\n    x = 1\n    x = 2\n    println(\"{x}\") }\n");
    assert!(!has_code(&diags, "GL0039"), "got {:?}", diags_codes(&diags));
}

#[test]
fn nested_ternary_if_fires_on_one_discriminant() {
    let diags = lint(
        "fn f(n: i64) -> String {\n    if n == 0 { \"zero\" }\n    else if n == 1 { \"one\" }\n    else if n == 2 { \"two\" }\n    else { \"many\" }\n}\n",
    );
    assert!(has_code(&diags, "GL0030"), "got {:?}", diags_codes(&diags));
}

#[test]
fn nested_ternary_if_fires_on_or_patterns_of_one_discriminant() {
    let diags = lint(
        "fn f(n: i64) -> String {\n    if n == 0 || n == 1 { \"low\" }\n    else if n == 2 { \"two\" }\n    else if n == 3 { \"three\" }\n    else { \"many\" }\n}\n",
    );
    assert!(has_code(&diags, "GL0030"), "got {:?}", diags_codes(&diags));
}

#[test]
fn nested_ternary_if_reports_a_long_chain_once() {
    let diags = lint(
        "fn f(n: i64) -> String {\n    if n == 0 { \"zero\" }\n    else if n == 1 { \"one\" }\n    else if n == 2 { \"two\" }\n    else if n == 3 { \"three\" }\n    else { \"many\" }\n}\n",
    );
    let hits = diags.iter().filter(|d| d.code.as_str() == "GL0030").count();
    assert_eq!(hits, 1, "got {:?}", diags_codes(&diags));
}

#[test]
fn nested_ternary_if_silent_on_relational_chain() {
    let diags = lint(
        "fn f(n: i64) -> String {\n    if n < 0 { \"negative\" }\n    else if n == 0 { \"zero\" }\n    else if n < 10 { \"small\" }\n    else { \"large\" }\n}\n",
    );
    assert!(!has_code(&diags, "GL0030"), "got {:?}", diags_codes(&diags));
}

#[test]
fn nested_ternary_if_silent_on_unrelated_conditions() {
    let diags = lint(
        "fn f(i: i64) -> String {\n    if i % 3 == 0 { \"three\" }\n    else if i % 5 == 0 { \"five\" }\n    else if i % 7 == 0 { \"seven\" }\n    else { \"other\" }\n}\n",
    );
    assert!(!has_code(&diags, "GL0030"), "got {:?}", diags_codes(&diags));
}

#[test]
fn nested_ternary_if_fires_on_a_computed_discriminant() {
    let diags = lint(
        "fn f(i: i64) -> String {\n    if i % 3 == 0 { \"zero\" }\n    else if i % 3 == 1 { \"one\" }\n    else if i % 3 == 2 { \"two\" }\n    else { \"other\" }\n}\n",
    );
    assert!(has_code(&diags, "GL0030"), "got {:?}", diags_codes(&diags));
}

#[test]
fn nested_ternary_if_silent_when_the_scrutinee_is_a_call() {
    let diags = lint(
        "fn g() -> i64 { 1 }\nfn f() -> String {\n    if g() == 0 { \"zero\" }\n    else if g() == 1 { \"one\" }\n    else if g() == 2 { \"two\" }\n    else { \"many\" }\n}\n",
    );
    assert!(!has_code(&diags, "GL0030"), "got {:?}", diags_codes(&diags));
}

#[test]
fn nested_ternary_if_silent_without_a_closing_else() {
    let diags = lint(
        "fn f(n: i64) -> i64 {\n    let mut out = 0\n    if n == 0 { out = 1 }\n    else if n == 1 { out = 2 }\n    else if n == 2 { out = 3 }\n    out\n}\n",
    );
    assert!(!has_code(&diags, "GL0030"), "got {:?}", diags_codes(&diags));
}

fn diags_codes(diags: &[Diagnostic]) -> Vec<&str> {
    diags.iter().map(|d| d.code.as_str()).collect()
}

#[test]
fn no_effect_statement_silent_on_a_user_method_of_the_same_name() {
    let diags = lint(
        "struct Bag { xs: Vec<i64> }\nimpl Bag {\n    fn dedup(&mut self) { self.xs.clear() }\n}\nfn main() {\n    let mut b = Bag { xs: #[1] }\n    b.dedup()\n    println(\"{}\", b.xs.len())\n}\n",
    );
    assert!(!has_code(&diags, "GL0056"), "{diags:?}");
}

#[test]
fn no_effect_statement_silent_on_in_place_writers() {
    let diags = lint(
        "fn main() {\n    let mut v = #[2, 1]\n    v.sort()\n    v.reverse()\n    println(\"{:?}\", v)\n}\n",
    );
    assert!(!has_code(&diags, "GL0056"), "{diags:?}");
}

#[test]
fn identity_op_fires_on_adding_zero_and_multiplying_by_one() {
    for source in [
        "fn f(n: i64) -> i64 { n + 0 }\n",
        "fn f(n: i64) -> i64 { n * 0x1 }\n",
        "fn f(n: i64) -> i64 { n - 0i64 }\n",
    ] {
        assert!(has_code(&lint(source), "GL0023"), "{source}");
    }
}

#[test]
fn identity_op_reads_hex_digits_that_are_letters() {
    for source in [
        "fn f(n: u64) -> u64 { n - 0xffbe }\n",
        "fn f(n: u64) -> u64 { n * 0x1e }\n",
        "fn f(n: u64) -> u64 { n + 0xb }\n",
    ] {
        assert!(!has_code(&lint(source), "GL0023"), "{source}");
    }
}

#[test]
fn iter_function_fires_on_a_free_function_with_a_method_twin() {
    let source = "use std::iter\nfn f(xs: Vec<i64>) -> i64 { iter::sum(xs) }\n";
    assert!(
        has_code(&lint(source), "GL0071"),
        "{:?}",
        diags_codes(&lint(source))
    );
    assert!(!has_code(
        &lint("fn f(xs: Vec<i64>) -> i64 { xs.iter().sum() }\n"),
        "GL0071"
    ));
}

#[test]
fn min_max_function_fires_on_free_max_and_not_on_the_method() {
    assert!(has_code(
        &lint("fn f(a: i64, b: i64) -> i64 { max(a, b) }\n"),
        "GL0072"
    ));
    assert!(!has_code(
        &lint("fn f(a: i64, b: i64) -> i64 { a.max(b) }\n"),
        "GL0072"
    ));
}

#[test]
fn json_alias_fires_on_to_json_and_not_on_encode() {
    let alias = "use std::encoding::json\nfn f(v: Vec<i64>) -> String { to_json(v).unwrap() }\n";
    assert!(
        has_code(&lint(alias), "GL0073"),
        "{:?}",
        diags_codes(&lint(alias))
    );
    let module =
        "use std::encoding::json\nfn f(v: Vec<i64>) -> String { json::encode(v).unwrap() }\n";
    assert!(!has_code(&lint(module), "GL0073"));
}

#[test]
fn empty_collection_new_fires_where_the_literal_reads_as_a_collection() {
    for source in [
        "fn f() -> Vec<i64> { let v: Vec<i64> = Vec::new()\n v }\n",
        "fn f() -> Map<String, i64> { let m: Map<String, i64> = Map::new()\n m }\n",
        "fn f(m: Map<String, i64>) -> i64 { m.len() }\nfn g() -> i64 { f(Map::new()) }\n",
        "struct S { m: Map<String, i64> }\nfn f(s: &mut S) { s.m = Map::new() }\n",
        "fn f() -> Map<String, i64> { return Map::new() }\n",
    ] {
        assert!(has_code(&lint(source), "GL0074"), "{source}");
    }
}

#[test]
fn empty_collection_new_is_silent_where_braces_read_as_a_block() {
    for source in [
        "fn f() -> Map<String, i64> {\n    Map::new()\n}\n",
        "fn f(c: bool) -> Map<String, i64> {\n    if c { Map::new() } else { {\"a\": 1} }\n}\n",
        "fn f() -> Vec<i64> { Vec::with_capacity(4) }\n",
    ] {
        assert!(!has_code(&lint(source), "GL0074"), "{source}");
    }
}

#[test]
fn qualified_method_call_fires_on_a_collection_method_through_its_type() {
    let source = "fn f(xs: Vec<i64>) -> i64 { Vec::len(xs) }\n";
    assert!(
        has_code(&lint(source), "GL0075"),
        "{:?}",
        diags_codes(&lint(source))
    );
    assert!(!has_code(
        &lint("fn f(xs: Vec<i64>) -> i64 { xs.len() }\n"),
        "GL0075"
    ));
}

#[test]
fn counter_insert_fires_on_insert_of_get_or_plus_one() {
    let source = "fn f(mut m: Map<String, i64>) { m.insert(\"k\", m.get_or(\"k\", 0) + 1) }\n";
    assert!(
        has_code(&lint(source), "GL0076"),
        "{:?}",
        diags_codes(&lint(source))
    );
    assert!(!has_code(
        &lint("fn f(mut m: Map<String, i64>) { m.inc(\"k\") }\n"),
        "GL0076"
    ));
}

#[test]
fn field_shorthand_fires_on_a_field_filled_from_its_own_name() {
    let source = "struct P { x: i64 }\nfn f(x: i64) -> P { P { x: x } }\n";
    assert!(
        has_code(&lint(source), "GL0077"),
        "{:?}",
        diags_codes(&lint(source))
    );
    let shorthand = "struct P { x: i64 }\nfn f(x: i64) -> P { P { x } }\n";
    assert!(!has_code(&lint(shorthand), "GL0077"));
}

#[test]
fn split_imports_fires_on_adjacent_uses_and_not_on_one_group() {
    let split = "use std::fs\nuse std::env\nfn main() {}\n";
    assert!(
        has_code(&lint(split), "GL0078"),
        "{:?}",
        diags_codes(&lint(split))
    );
    assert!(!has_code(
        &lint("use std::{env, fs}\nfn main() {}\n"),
        "GL0078"
    ));
}

#[test]
fn unwrap_findings_name_the_expression_they_flag() {
    let diags = lint(
        "fn sum(xs: Vec<String>) -> i64 {\n    let mut total = 0\n    for x in xs { total += x.to_i64().unwrap() }\n    total\n}\n\nfn run() -> Option<i64> { Some(1) }\n\nfn main() {\n    println(sum(#[\"1\"]))\n    println(run().unwrap())\n}\n",
    );
    let titles: Vec<&str> = diags
        .iter()
        .filter(|d| d.code.as_str() == "GL0068")
        .map(|d| d.title.as_str())
        .collect();
    assert_eq!(
        titles,
        vec![
            "`x.to_i64().unwrap()` can panic when the value is `None` or `Err`",
            "`run().unwrap()` can panic when the value is `None` or `Err`",
        ]
    );
}

#[test]
fn let_and_return_leaves_a_let_else_alone() {
    let diags = lint(
        "fn port(text: String) -> i64 {\n let Some(n) = text.to_i64() else {\n return 80\n }\n n\n}\n",
    );
    assert!(!has_code(&diags, "GL0017"), "{:?}", diags_codes(&diags));
}

#[test]
fn let_and_return_fires_on_a_plain_let() {
    let diags = lint("fn f() -> i64 {\n let n = 5i64\n n\n}\n");
    assert!(has_code(&diags, "GL0017"), "{:?}", diags_codes(&diags));
}

#[test]
fn lint_messages_quote_an_f_string_as_written() {
    let diags = lint("fn main() {\n let e = 1i64\n panic(f\"{e}\")\n}\n");
    let message = diags
        .iter()
        .find(|d| d.code.as_str() == "GL0011")
        .map(|d| d.title.clone())
        .unwrap_or_default();
    assert!(message.contains("panic(f\"{e}\")"), "{message}");
    assert!(!message.contains("__concat"), "{message}");
}

#[test]
fn str_type_fires_on_a_type_written_str() {
    let diags = lint("fn f(x: str) -> String {\n x\n}\n");
    assert!(has_code(&diags, "GL0081"), "{:?}", diags_codes(&diags));
}

#[test]
fn str_type_leaves_a_declared_str_alone() {
    let diags = lint("struct str {}\n\nfn f(x: str) -> str {\n x\n}\n");
    assert!(!has_code(&diags, "GL0081"), "{:?}", diags_codes(&diags));
}

#[test]
fn shadowed_binding_leaves_a_weak_capture_list_alone() {
    let diags = lint(
        "struct B {\n n: i64\n f: Option<Fn() -> i64> = None\n}\n\nfn main() {\n let mut b = B { n: 3 }\n b.f = Some([weak b] || match b {\n Some(x) => x.n\n None => 0\n })\n}\n",
    );
    assert!(!has_code(&diags, "GL0008"), "{:?}", diags_codes(&diags));
}
