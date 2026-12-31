// End-to-end tests for MIR lowering + optimisation passes.

use gossamer_hir::lower_source_file;
use gossamer_lex::SourceMap;
use gossamer_mir::{
    BinOp, ConstValue, Local, Operand, Rvalue, StatementKind, Terminator, const_value_of,
    lower_program, optimise,
};
use gossamer_parse::{autoderive::parse_with_autoderive, parse_source_file};
use gossamer_resolve::resolve_source_file;
use gossamer_types::{TyCtxt, typecheck_source_file};

fn build(source: &str) -> (Vec<gossamer_mir::Body>, TyCtxt) {
    build_inner(source)
}

fn build_inner(source: &str) -> (Vec<gossamer_mir::Body>, TyCtxt) {
    let (_, bodies, tcx) = build_with_hir(source);
    (bodies, tcx)
}

fn build_with_hir(source: &str) -> (gossamer_hir::HirProgram, Vec<gossamer_mir::Body>, TyCtxt) {
    let mut map = SourceMap::new();
    let file = map.add_file("test.gos", source.to_string());
    let (mut sf, parse_diags) = parse_with_autoderive(source, file);
    assert!(parse_diags.is_empty(), "parse: {parse_diags:?}");
    let (mut resolutions, _) = resolve_source_file(&sf);
    let _ = gossamer_types::normalize_caller_side_spellings(&mut sf, &mut resolutions);
    let mut tcx = TyCtxt::new();
    let (table, diagnostics) =
        typecheck_source_file(&sf, &resolutions, &mut tcx);
    assert!(diagnostics.is_empty(), "typecheck: {diagnostics:?}");
    let hir = lower_source_file(&sf, &resolutions, &table, &mut tcx);
    let bodies = lower_program(&hir, &mut tcx);
    (hir, bodies, tcx)
}

fn call_symbol_names(body: &gossamer_mir::Body) -> Vec<String> {
    let mut out = Vec::new();
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { name, .. },
                ..
            } = &stmt.kind
            {
                out.push((*name).to_string());
            }
        }
        if let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            ..
        } = &block.terminator
        {
            out.push(name.clone());
        }
    }
    out
}

#[test]
fn string_with_capacity_preserves_the_reservation_call() {
    let (bodies, _) = build(
        r#"
fn make() -> String {
    let mut out = String::with_capacity(4096)
    out.push_str("x")
    out
}
"#,
    );
    let body = bodies.iter().find(|body| body.name == "make").expect("body");
    assert!(
        call_symbol_names(body)
            .iter()
            .any(|name| name == "gos_rt_str_with_capacity"),
        "String::with_capacity must reach the native runtime instead of becoming an empty literal"
    );
}

/// A scalar's `to_string()` appended to a `String` appends the scalar's text
/// in place: no conversion builds a `String` of its own for the piece.
#[test]
fn scalar_to_string_appends_in_place_without_a_temporary_string() {
    let (bodies, _) = build(
        r"
fn render(id: i64, n: u32, score: f64, ok: bool, c: char) -> String {
    let mut out = String::with_capacity(64)
    out.push_str(id.to_string())
    out.push_str(n.to_string())
    out += score.to_string()
    out = out + ok.to_string()
    out.push_str(c.to_string())
    out
}
",
    );
    let body = bodies.iter().find(|body| body.name == "render").expect("body");
    let names = call_symbol_names(body);
    for fused in [
        "gos_rt_str_append_i64",
        "gos_rt_str_append_u64",
        "gos_rt_str_append_f64",
        "gos_rt_str_append_bool",
        "gos_rt_str_push_char",
    ] {
        assert!(
            names.iter().any(|name| name == fused),
            "each scalar appends through its in-place helper: missing {fused} in {names:?}"
        );
    }
    for temporary in [
        "gos_rt_i64_to_str",
        "gos_rt_u64_to_str",
        "gos_rt_f64_to_str",
        "gos_rt_bool_to_str",
        "gos_rt_char_to_str",
    ] {
        assert!(
            !names.iter().any(|name| name == temporary),
            "no appended scalar becomes a String of its own: found {temporary} in {names:?}"
        );
    }
}

/// A handler handed to a server has its counted fields marked shared first:
/// the server runs it on goroutines of every worker, so what it holds
/// is counted from several workers at once.
#[test]
fn a_served_handler_is_marked_shared_before_the_server_takes_it() {
    let (bodies, _) = build(
        r#"
use std::http

struct App { name: String }

impl http::Handler for App {
    fn serve(&self, _r: http::Request) -> http::Response {
        http::Response::text(200, self.name)
    }
}

fn main() {
    let _ = http::serve("127.0.0.1:8080", App { name: "app" })
}
"#,
    );
    let body = bodies.iter().find(|body| body.name == "main").expect("body");
    let names = call_symbol_names(body);
    let marked = names
        .iter()
        .position(|name| name == "gos_rt_aggr_mark_shared_children" || name == "gos_rt_rc_mark_shared");
    let served = names.iter().position(|name| name == "gos_rt_http_serve");
    assert!(
        matches!((marked, served), (Some(m), Some(s)) if m < s),
        "the handler is marked shared before the server takes it: {names:?}"
    );
}

/// A handler is pinned when a server keeps it, and not in calls that run once
/// per request.
#[test]
fn a_handler_is_pinned_only_where_a_server_keeps_it() {
    for (call, pinned) in [
        ("let _ = http::serve(\"127.0.0.1:8080\", App { name: \"app\" })", true),
        ("let _ = http::Server::new().serve(App { name: \"app\" })", true),
        (
            "let _ = http::serve(\"127.0.0.1:8080\", |_r| Ok(http::Response::text(200, name)))",
            true,
        ),
        ("let _ = http::test::record(App { name: \"app\" }, \"GET\", \"/\", \"\")", false),
    ] {
        let source = format!(
            r#"
use std::http

struct App {{ name: String }}

impl http::Handler for App {{
    fn serve(&self, _r: http::Request) -> http::Response {{
        http::Response::text(200, self.name)
    }}
}}

fn main() {{
    let name = "app"
    println(name)
    {call}
}}
"#
        );
        let (bodies, _) = build(&source);
        let body = bodies.iter().find(|body| body.name == "main").expect("body");
        let names = call_symbol_names(body);
        let pins = names
            .iter()
            .filter(|name| *name == "gos_rt_aggr_pin_children" || *name == "gos_rt_rc_pin")
            .count();
        assert_eq!(pins, usize::from(pinned), "{call}: {names:?}");
    }
}

/// A `MutexCell` whose value type can only free memory is marked so, which
/// lets a server pin what holds it; one whose value may hold a cleanup is not.
#[test]
fn a_cell_is_marked_only_when_its_value_frees_only_memory() {
    for (cell, marked) in [
        ("MutexCell::new(#[\"a\"])", true),
        ("MutexCell::new(Plain { name: \"a\", tags: #[\"b\"] })", true),
        ("MutexCell::new(Keyed { by_name: {} })", true),
        ("MutexCell::new(Noted { name: \"a\" })", false),
        ("MutexCell::new(Holder { inner: Some(Noted { name: \"a\" }) })", false),
        ("MutexCell::new(ends())", false),
    ] {
        let source = format!(
            r"
use std::sync::{{channel, MutexCell, Sender}}

struct Plain {{ name: String, tags: Vec<String> }}
struct Keyed {{ by_name: Map<String, Plain> }}
struct Noted {{ name: String }}
impl Drop for Noted {{ fn drop(&mut self) {{ println(self.name) }} }}
struct Holder {{ inner: Option<Noted> }}
struct Ends {{ tx: Sender<i64> }}

fn ends() -> Ends {{
    let tx, _rx = channel::<i64>()
    Ends {{ tx }}
}}

fn main() {{
    let cell = {cell}
    let _ = cell
}}
"
        );
        let (bodies, _) = build(&source);
        let body = bodies.iter().find(|body| body.name == "main").expect("body");
        let names = call_symbol_names(body);
        let marks = names
            .iter()
            .filter(|name| *name == "gos_rt_mutex_cell_frees_only_memory")
            .count();
        assert_eq!(marks, usize::from(marked), "{cell}: {names:?}");
    }
}

/// A handler wrapped in middleware, or served over h2c, is marked shared
/// before it is wrapped: the server runs it through the wrapper on
/// goroutines of every worker, as it runs a handler it is handed directly.
#[test]
fn a_wrapped_handler_is_marked_shared_before_the_middleware_takes_it() {
    for (call, taker) in [
        (
            "let _ = http::serve(\"127.0.0.1:8080\", middleware::request_id(App { name: \"app\" }))",
            "gos_rt_middleware_new_kind",
        ),
        (
            "let _ = http::serve(\"127.0.0.1:8080\", middleware::tag(App { name: \"app\" }))",
            "gos_rt_middleware_new",
        ),
        (
            "let _ = http::serve_h2c(\"127.0.0.1:8080\", App { name: \"app\" })",
            "gos_rt_http2_bind_and_run_h2c",
        ),
    ] {
        let source = format!(
            r"
use std::http
use std::http::middleware

struct App {{ name: String }}

impl http::Handler for App {{
    fn serve(&self, _r: http::Request) -> http::Response {{
        http::Response::text(200, self.name)
    }}
}}

fn main() {{
    {call}
}}
"
        );
        let (bodies, _) = build(&source);
        let body = bodies.iter().find(|body| body.name == "main").expect("body");
        let names = call_symbol_names(body);
        let marked = names.iter().position(|name| name == "gos_rt_aggr_mark_shared_children");
        let taken = names.iter().position(|name| name == taker);
        assert!(
            matches!((marked, taken), (Some(m), Some(t)) if m < t),
            "the handler is marked shared before {taker} takes it: {names:?}"
        );
    }
}

#[test]
fn padded_integer_formatting_avoids_an_intermediate_string() {
    let (bodies, _) = build(
        r#"
fn key(i: i64) -> String {
    format("key-{:08}", i)
}
"#,
    );
    let body = bodies.iter().find(|body| body.name == "key").expect("body");
    let symbols = call_symbol_names(body);
    assert!(
        symbols.iter().any(|name| name == "gos_rt_concat_pad_i64"),
        "integer padding and concatenation should use one native helper: {symbols:?}"
    );
    assert!(
        !symbols
            .iter()
            .any(|name| matches!(name.as_str(), "gos_rt_fmt_pad" | "gos_rt_fmt_pad_i64")),
        "integer padding must not allocate an intermediate string: {symbols:?}"
    );
}

#[test]
fn identity_function_produces_return_only_body() {
    let (bodies, _) = build("fn id(x: i64) -> i64 { x }\n");
    let body = &bodies[0];
    assert_eq!(body.name, "id");
    assert_eq!(body.arity, 1);
    // Return slot + 1 parameter = 2 locals before any temporaries.
    assert!(body.locals.len() >= 2);
    let entry = body.block(body.blocks[0].id);
    assert!(matches!(entry.terminator, Terminator::Return));
}

#[test]
fn explicit_vec_construction_covers_explicit_and_tail_returns() {
    let (bodies, _) = build(
        r"
fn explicit() -> Vec<i64> {
    let values = Vec::from([1, 2, 3])
    return values
}

fn tail() -> Vec<i64> {
    let values = Vec::from([4, 5, 6])
    values
}
",
    );
    for name in ["explicit", "tail"] {
        let body = bodies.iter().find(|body| body.name == name).expect("body");
        assert!(
            call_symbol_names(body)
                .iter()
                .any(|symbol| symbol == "gos_rt_vec_push"),
            "{name} must lower explicit Vec construction to the Vec ABI"
        );
    }
}

#[test]
fn binary_op_produces_binary_rvalue() {
    let (bodies, _) = build("fn add(a: i64, b: i64) -> i64 { a + b }\n");
    let body = &bodies[0];
    let stmts: Vec<_> = body.blocks.iter().flat_map(|b| b.stmts.iter()).collect();
    let binary_present = stmts.iter().any(|stmt| {
        matches!(
            &stmt.kind,
            StatementKind::Assign {
                rvalue: Rvalue::BinaryOp { op: BinOp::Add, .. },
                ..
            }
        )
    });
    assert!(binary_present, "expected Add BinaryOp in body");
}

#[test]
fn if_expression_produces_switchint_terminator() {
    let source = r"fn pick(b: bool) -> i64 { if b { 1i64 } else { 0i64 } }
";
    let (bodies, _) = build(source);
    let body = &bodies[0];
    let has_switch = body
        .blocks
        .iter()
        .any(|b| matches!(b.terminator, Terminator::SwitchInt { .. }));
    assert!(has_switch, "expected a SwitchInt terminator");
}

#[test]
fn direct_call_produces_call_terminator() {
    let source = r"fn helper() -> i64 { 7i64 }
fn caller() -> i64 { helper() }
";
    let (bodies, _) = build(source);
    let caller = bodies
        .iter()
        .find(|b| b.name == "caller")
        .expect("caller body");
    let has_call = caller
        .blocks
        .iter()
        .any(|b| matches!(b.terminator, Terminator::Call { .. }));
    assert!(has_call, "expected a Call terminator");
}

#[test]
fn hashset_intersection_iter_snapshots_directly_to_a_vec() {
    let source = r"use std::collections::Set

fn main() {
    let mut left: Set<i64> = Set::new()
    let mut right: Set<i64> = Set::new()
    left.insert(1)
    right.insert(1)
    let mut total = 0
    for value in left.intersection(right).iter() { total += value }
    let _ = total
}
";
    let (bodies, _) = build(source);
    let main = bodies.iter().find(|body| body.name == "main").expect("main");
    let names = call_symbol_names(main);
    assert!(
        names
            .iter()
            .any(|name| name == "gos_rt_set_intersection_to_vec_i64"),
        "intersection iteration should avoid a temporary set: {names:?}"
    );
    assert!(
        !names
            .iter()
            .any(|name| name == "gos_rt_set_intersection"),
        "the eager intersection helper should not remain: {names:?}"
    );
}

#[test]
fn while_loop_produces_cfg_with_back_edge() {
    let source = r"fn main() { let mut n = 3i64
    while n > 0i64 {
        n = n - 1i64
    }
}
";
    let (bodies, _) = build(source);
    let body = &bodies[0];
    // Header + body block both jump somewhere; at least one Goto
    // targets an earlier or equal block id (the back edge).
    let ids: Vec<_> = body.blocks.iter().map(|b| b.id.as_u32()).collect();
    let has_back_edge = body.blocks.iter().enumerate().any(|(i, b)| {
        if let Terminator::Goto { target } = b.terminator {
            target.as_u32() <= ids[i]
        } else {
            false
        }
    });
    assert!(has_back_edge, "expected a loop back-edge");
}

#[test]
fn counted_hashmap_insert_loop_reserves_proven_upper_bound() {
    let source = r"
use std::collections::Map

fn fill(n: i64) -> i64 {
    let mut m: Map<i64, i64> = Map::new()
    let mut i = 0i64
    while i < n {
        m.insert(i, i)
        i += 1i64
    }
    m.len()
}
";

    let (bodies, _) = build(source);
    let body = bodies
        .iter()
        .find(|body| body.name == "fill")
        .expect("fill body");
    let callees: Vec<_> = body
        .blocks
        .iter()
        .filter_map(|block| match &block.terminator {
            Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                ..
            } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    let call = body
        .blocks
        .iter()
        .find_map(|block| match &block.terminator {
            Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                args,
                ..
            } if name == "gos_rt_map_new_with_capacity" => Some(args),
            _ => None,
        })
        .unwrap_or_else(|| panic!("counted map constructor must reserve; calls: {callees:?}"));
    assert_eq!(
        call.len(),
        1,
        "native lowering derives map layout from the destination"
    );
    assert!(
        matches!(call[0], Operand::Copy(_)),
        "capacity is the loop bound"
    );
}

#[test]
fn branch_guarded_heap_style_repeated_vec_reads_are_unchecked() {
    // Heap sift and BFS inner loops commonly validate an index once, then
    // inspect the same slot repeatedly. The MIR proof must carry only through
    // that straight-line access chain, never through a mutation or another
    // branch.
    let source = r"
fn probe(xs: Vec<i64>) -> i64 {
    let idx = 0i64
    let n = xs.len()
    if idx < n {
        let first = xs[idx]
        let second = xs[idx]
        first + second
    } else {
        0i64
    }
}
";
    let (mut bodies, tcx) = build(source);
    for body in &mut bodies {
        optimise(body, &tcx);
    }
    let probe = bodies
        .iter()
        .find(|body| body.name == "probe")
        .expect("probe");
    let unchecked_reads = probe
        .blocks
        .iter()
        .filter(|block| {
            matches!(
                &block.terminator,
                Terminator::Call {
                    callee: Operand::Const(ConstValue::Str(name)),
                    ..
                } if name == "gos_rt_vec_get_i64_unchecked"
            )
        })
        .count();
    let callees: Vec<_> = probe
        .blocks
        .iter()
        .filter_map(|block| match &block.terminator {
            Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                ..
            } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        unchecked_reads, 2,
        "a single idx < len guard must cover its straight-line repeated reads; calls: {callees:?}"
    );
}

#[test]
fn counted_hashmap_reservation_rejects_a_skipped_insert_path() {
    let source = r"
use std::collections::Map

fn fill(n: i64) -> i64 {
    let mut m: Map<i64, i64> = Map::new()
    let mut i = 0i64
    while i < n {
        if i % 2i64 == 0i64 {
            m.insert(i, i)
        }
        i += 1i64
    }
    m.len()
}
";
    let (bodies, _) = build(source);
    let body = bodies
        .iter()
        .find(|body| body.name == "fill")
        .expect("fill body");
    assert!(body.blocks.iter().any(|block| {
        matches!(
            &block.terminator,
            Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                ..
            } if name == "Map::new"
        )
    }));
    assert!(!body.blocks.iter().any(|block| {
        matches!(
            &block.terminator,
            Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                ..
            } if name == "gos_rt_map_new_with_capacity"
        )
    }));
}

#[test]
fn counted_string_hashmap_insert_loop_reserves_with_typed_capacity_backend() {
    // The MIR planner carries only the proven count. The native backend reads
    // this map's destination type and selects string-keyed capacity storage.
    let source = r#"
use std::collections::Map

fn fill(n: i64) -> i64 {
    let mut m: Map<String, i64> = Map::new()
    let mut i = 0i64
    while i < n {
        m.insert(format("key-{}", i), i)
        i += 1i64
    }
    m.len()
}
"#;
    let (bodies, _) = build(source);
    let body = bodies
        .iter()
        .find(|body| body.name == "fill")
        .expect("fill body");
    assert!(
        body.blocks.iter().any(|block| matches!(
            &block.terminator,
            Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                ..
            } if name == "gos_rt_map_new_with_capacity"
        )),
        "string map must carry its proven capacity to the typed backend"
    );
}

#[test]
fn container_insert_keeps_balanced_source_and_container_vec_ownership() {
    // An insert acquires a share for the map and still releases the source
    // binding at scope exit. The old post-drop MIR pass removed every source
    // release after an insert, which made this ordinary overwrite/remove shape
    // leak each value. Keeping the release makes the map's overwrite and
    // teardown releases exactly balance the inserted share.
    //
    // The map's own share is minted inside the insert rather than here: the
    // runtime is the one place every spelling that reaches a map goes through
    // - a literal, a method call, and the free form - where a mint at the call
    // site covers only the shapes the lowering can see. A second one minted
    // here would never be given back, so this checks that the lowering emits
    // none.
    let source = r"
use std::collections::Map

fn replace() -> i64 {
    let mut m: Map<i64, Vec<i64>> = Map::new()
    let value: Vec<i64> = Vec::from([1i64, 2i64])
    m.insert(1, value)
    m.insert(1, Vec::from([3i64, 4i64]))
    m.remove(1)
    0i64
}

";
    let (bodies, _) = build(source);
    let body = bodies
        .iter()
        .find(|body| body.name == "replace")
        .expect("replace body");
    let inserted_source = body
        .blocks
        .iter()
        .find_map(|block| match &block.terminator {
            Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                args,
                ..
            } if name.starts_with("gos_rt_map_insert_i64_i64") => {
                args.get(2).and_then(|arg| match arg {
                    Operand::Copy(place) if place.projection.is_empty() => Some(place.local),
                    _ => None,
                })
            }
            _ => None,
        })
        .expect("typed Vec-map insertion of the named source");

    let releases = body
        .blocks
        .iter()
        .flat_map(|block| &block.stmts)
        .filter(|stmt| {
            matches!(
                &stmt.kind,
                StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name, args },
                    ..
                } if *name == "gos_rt_vec_free"
                    && matches!(args.first(), Some(Operand::Copy(place))
                        if place.projection.is_empty() && place.local == inserted_source)
            )
        })
        .count();
    assert!(
        releases >= 1,
        "the source share must be released after insertion; body: {body:#?}"
    );

    let retains = body
        .blocks
        .iter()
        .flat_map(|block| &block.stmts)
        .filter(|stmt| {
            matches!(
                &stmt.kind,
                StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name, args },
                    ..
                } if *name == "gos_rt_vec_retain"
                    && matches!(args.first(), Some(Operand::Copy(place))
                        if place.projection.is_empty() && place.local == inserted_source)
            )
        })
        .count();
    assert_eq!(
        retains, 0,
        "the insert mints the map's share itself, so the lowering must mint \
         none; body: {body:#?}"
    );
}

#[test]
fn container_or_insert_retains_map_vec_share_and_returns_a_borrow() {
    // `or_insert` consumes its default only on an absent key. The lowering
    // must still mint the map's Vec share before the call; its result is an
    // interior borrow and is intentionally not an owning call destination.
    let source = r#"
use std::collections::Map

fn insert_default() -> i64 {
    let mut m: Map<String, Vec<i64>> = Map::new()
    let stored = m.or_insert("key", Vec::from([1i64, 2i64]))
    stored.len()
}
"#;
    let (bodies, _) = build(source);
    let body = bodies
        .iter()
        .find(|body| body.name == "insert_default")
        .expect("insert_default body");
    let default = body
        .blocks
        .iter()
        .find_map(|block| match &block.terminator {
            Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                args,
                ..
            } if name.starts_with("gos_rt_map_or_insert") => args.get(2).and_then(|arg| match arg {
                Operand::Copy(place) if place.projection.is_empty() => Some(place.local),
                _ => None,
            }),
            _ => None,
        })
        .expect("or_insert default Vec argument");
    let retained = body
        .blocks
        .iter()
        .flat_map(|block| &block.stmts)
        .any(|stmt| {
            matches!(
                &stmt.kind,
                StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name, args },
                    ..
                } if *name == "gos_rt_vec_retain"
                    && matches!(args.first(), Some(Operand::Copy(place))
                        if place.projection.is_empty() && place.local == default)
            )
        });
    // The default's last use is the call, so its own share can be the one
    // the map takes: the binding is set to null where the call returns.
    let handed_over = body.blocks.iter().any(|block| {
        let Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name)),
            target: Some(target),
            ..
        } = &block.terminator
        else {
            return false;
        };
        name.starts_with("gos_rt_map_or_insert")
            && body.blocks[target.0 as usize].stmts.iter().any(|stmt| {
                matches!(
                    &stmt.kind,
                    StatementKind::Assign {
                        place,
                        rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                    } if place.local == default && place.projection.is_empty()
                )
            })
    });
    assert!(
        retained || handed_over,
        "or_insert must hand the map a Vec share: a retain, or the default's own \
         share when the call is its last use; body: {body:#?}"
    );
}

#[test]
fn nested_vec_push_retains_inner_vec_once_for_container_share() {
    // `outer.push(inner)` needs one retained share for the outer Vec's element.
    // The local `inner` binding keeps its original share and is freed at scope
    // exit. A second compiler-inserted retain leaves the inner Vec alive after
    // both frees, leaking nested Vec<String> stress cases.
    let source = r#"
fn main() {
    let mut outer: Vec<Vec<String>> = Vec::new()
    let mut inner: Vec<String> = Vec::new()
    inner.push("value")
    outer.push(inner)
    println(outer[0][0])
}
"#;
    let (bodies, tcx) = build(source);
    let body = bodies
        .iter()
        .find(|body| body.name == "main")
        .expect("main");
    let pushed_inner = body
        .blocks
        .iter()
        .find_map(|block| match &block.terminator {
            Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                args,
                ..
            } if name == "gos_rt_vec_push" => args.get(1).and_then(|arg| match arg {
                Operand::Copy(place)
                    if place.projection.is_empty()
                        && matches!(
                            tcx.kind_of(body.locals[place.local.0 as usize].ty),
                            gossamer_types::TyKind::Vec(_) | gossamer_types::TyKind::Slice(_)
                        ) =>
                {
                    Some(place.local)
                }
                _ => None,
            }),
            _ => None,
        })
        .expect("nested Vec push argument");

    let retains = body
        .blocks
        .iter()
        .flat_map(|block| &block.stmts)
        .filter(|stmt| {
            matches!(
                &stmt.kind,
                StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name, args },
                    ..
                } if *name == "gos_rt_vec_retain"
                    && matches!(args.first(), Some(Operand::Copy(place))
                        if place.projection.is_empty() && place.local == pushed_inner)
            )
        })
        .count();
    // The push is `inner`'s last use, so its own share can be the container's:
    // the binding is set to null where the push returns and its release gives
    // nothing back.
    let handed_over = body.blocks.iter().any(|block| {
        matches!(
            &block.terminator,
            Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                args,
                target: Some(target),
                ..
            } if name == "gos_rt_vec_push"
                && matches!(args.get(1), Some(Operand::Copy(p)) if p.local == pushed_inner)
                && body.blocks[target.0 as usize].stmts.iter().any(|stmt| matches!(
                    &stmt.kind,
                    StatementKind::Assign {
                        place,
                        rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                    } if place.local == pushed_inner && place.projection.is_empty()
                ))
        )
    });
    assert_eq!(
        retains + usize::from(handed_over),
        1,
        "nested Vec push must give the container exactly one share; body: {body:#?}"
    );
}

#[test]
fn an_unwrapped_aggregate_takes_shares_of_the_children_its_carrier_keeps() {
    // A `Vec<Node>` gives `Node` the copy-blob meta whose children the frame
    // walks, which is what makes the unwrap destination release any.
    let source = r"
struct Node { id: i64, kid: Option<Node> }

fn made(i: i64) -> Option<Node> {
    Some(Node { id: i, kid: Some(Node { id: 0 - i, kid: None }) })
}

fn kept_count(i: i64) -> i64 {
    let mut kept: Vec<Node> = #[]
    let node = made(i).unwrap()
    kept.push(node)
    kept.len()
}
";
    let (bodies, tcx) = build(source);
    let body = bodies
        .iter()
        .find(|body| body.name == "kept_count")
        .expect("kept_count body");
    // The option is held in place, so its value is read out of a field of it.
    let mut taken = 0;
    for block in &body.blocks {
        for (at, stmt) in block.stmts.iter().enumerate() {
            let StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(source)),
            } = &stmt.kind
            else {
                continue;
            };
            let holds_nodes = place.projection.is_empty()
                && tcx.aggr_copy_meta(body.locals[place.local.0 as usize].ty).is_some();
            if !holds_nodes || source.projection.is_empty() {
                continue;
            }
            taken += 1;
            let next = |wanted: &str, of: Local| {
                block.stmts[at..].iter().position(|stmt| {
                    matches!(
                        &stmt.kind,
                        StatementKind::Assign {
                            rvalue: Rvalue::CallIntrinsic { name, args },
                            ..
                        } if *name == wanted
                            && matches!(args.first(), Some(Operand::Copy(p))
                                if p.projection.is_empty() && p.local == of)
                    )
                })
            };
            let retained = next("gos_rt_aggr_retain_children", place.local);
            let released = next("gos_rt_aggr_release_children", source.local);
            assert!(retained.is_some(), "the value read out takes no share: {body:#?}");
            assert!(
                released.is_none() || retained < released,
                "the option is released before its value takes a share: {body:#?}"
            );
        }
    }
    assert!(taken > 0, "no value read out of the option in body: {body:#?}");
}

#[test]
fn a_row_nothing_writes_shares_its_container_and_a_written_one_is_copied() {
    let source = r"
fn dot(a: Vec<Vec<f64>>, b: Vec<Vec<f64>>) -> f64 {
    let mut total = 0.0
    for i in 0..a.len() {
        let a_row = a[i]
        let b_row = b[i]
        for k in 0..a_row.len() { total += a_row[k] * b_row[k] }
    }
    total
}

fn written(a: Vec<Vec<i64>>) -> i64 {
    let mut row = a[0]
    row.push(1)
    row.len()
}

fn container_written(mut a: Vec<Vec<i64>>) -> i64 {
    let row = a[0]
    a[0].push(1)
    row.len()
}
";
    let (bodies, _tcx) = build(source);
    let clones = |name: &str| {
        let body = bodies
            .iter()
            .find(|body| body.name == name)
            .unwrap_or_else(|| panic!("{name} body"));
        call_symbol_names(body)
            .iter()
            .filter(|symbol| symbol.as_str() == "gos_rt_vec_clone")
            .count()
    };
    assert_eq!(clones("dot"), 0, "read-only rows share their container");
    assert_eq!(clones("written"), 1, "a row written through keeps its own copy");
    assert_eq!(
        clones("container_written"),
        1,
        "a row whose container is written keeps its own copy"
    );
}

#[test]
fn map_insert_registers_structural_children_for_aggregate_values() {
    let source = r#"
use std::collections::Map

struct Item { name: String, tags: Vec<String>, n: i64 }

fn insert_item() {
    let mut m: Map<i64, Item> = Map::new()
    let _ = m.insert(1i64, Item { name: "item", tags: Vec::new(), n: 1i64 })
}
"#;
    let (bodies, tcx) = build(source);
    let body = bodies
        .iter()
        .find(|body| body.name == "insert_item")
        .expect("insert_item body");
    let value_ty = body
        .locals
        .iter()
        .find_map(|local| match tcx.kind_of(local.ty) {
            gossamer_types::TyKind::HashMap { value, .. } => Some(*value),
            _ => None,
        })
        .expect("Map value type");
    let symbol = format!("gos_rc_meta_boxaggr_{}", value_ty.as_u32());
    let meta = tcx
        .rc_meta(&symbol)
        .expect("aggregate map values need structural copy metadata");
    assert_eq!(
        gossamer_abi::rc::rc_kind(meta[0]),
        gossamer_abi::rc::RC_KIND_STRUCT
    );
    // A struct of strings and a vector of strings cannot reach itself, so
    // its boxes are never cycle candidates.
    assert_ne!(meta[0] & gossamer_abi::rc::RC_KIND_ACYCLIC, 0);
    assert!(
        meta[4..].contains(&0),
        "String child word missing: {meta:?}"
    );
    assert!(
        meta[4..].contains(
            &((gossamer_abi::rc::RC_CHILD_VEC << gossamer_abi::rc::RC_CHILD_KIND_SHIFT) | 1)
        ),
        "Vec child word missing: {meta:?}"
    );
}

#[test]
fn constant_folding_eliminates_const_arithmetic() {
    let source = r"fn compute() -> i64 { 1i64 + 2i64 }
";
    let (mut bodies, tcx) = build(source);
    let body = &mut bodies[0];
    optimise(body, &tcx);
    // After const-fold, no BinaryOp should remain with two constants.
    let has_binary = body.blocks.iter().flat_map(|b| &b.stmts).any(|s| {
        matches!(
            &s.kind,
            StatementKind::Assign {
                rvalue: Rvalue::BinaryOp { .. },
                ..
            }
        )
    });
    assert!(!has_binary, "constant BinaryOp survived folding");
    let folded_int = body.blocks.iter().flat_map(|b| &b.stmts).any(|s| {
        matches!(
            &s.kind,
            StatementKind::Assign {
                rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(3))),
                ..
            }
        )
    });
    assert!(folded_int, "expected Int(3) const after folding");
}

#[test]
fn const_value_of_finds_literal_assignments() {
    let source = r"fn compute() -> i64 { 42i64 }
";
    let (mut bodies, tcx) = build(source);
    let body = &mut bodies[0];
    optimise(body, &tcx);
    // Find a local that holds Int(42). At minimum, the return slot
    // should eventually be assigned a const int after copy prop.
    let found = body.locals.iter().enumerate().any(|(i, _)| {
        let id = u32::try_from(i).expect("local index");
        const_value_of(body, Local(id)) == Some(ConstValue::Int(42))
    });
    assert!(found);
}

#[test]
fn dead_store_eliminates_unused_const_assignment() {
    let source = r"fn main() { let x = 99i64 }
";
    let (mut bodies, tcx) = build(source);
    let body = &mut bodies[0];
    let before = gossamer_mir::statement_count(body);
    optimise(body, &tcx);
    let after = gossamer_mir::statement_count(body);
    assert!(after <= before, "dead-store should not add statements");
}

#[test]
fn bare_loop_as_function_tail_lowers_without_panicking() {
    let source = "fn forever() { loop { } }\n";
    let (bodies, _) = build(source);
    let body = &bodies[0];
    assert_eq!(body.name, "forever");
    assert!(!body.blocks.is_empty());
}

#[test]
fn loop_with_body_as_function_tail_does_not_emit_return_assign() {
    let source = "fn forever() -> i64 { loop { let _ = 1i64 } }\n";
    let (bodies, _) = build(source);
    let body = &bodies[0];
    assert!(!body.blocks.is_empty());
    let assigns_to_return = body.blocks.iter().flat_map(|b| b.stmts.iter()).any(
        |s| matches!(&s.kind, StatementKind::Assign { place, .. } if place.local == Local::RETURN),
    );
    assert!(
        !assigns_to_return,
        "diverging loop tail must not produce a RETURN assign"
    );
}

#[test]
fn go_stmt_does_not_confuse_following_statements() {
    let source = "fn main() {\n spawn(|| { let x = 1i64 })\n let y = 2i64\n}\n";
    let (bodies, _) = build(source);
    let body = &bodies[0];
    assert_eq!(body.name, "main");
    assert!(!body.blocks.is_empty());
}

#[test]
fn const_branch_elim_collapses_if_true_branch() {
    let source = "fn answer() -> i64 { if true { 1i64 } else { 2i64 } }\n";
    let (mut bodies, tcx) = build(source);
    let body = &mut bodies[0];
    gossamer_mir::optimise(body, &tcx);
    let has_switch = body
        .blocks
        .iter()
        .any(|b| matches!(b.terminator, gossamer_mir::Terminator::SwitchInt { .. }));
    assert!(
        !has_switch,
        "const_branch_elim should replace SwitchInt with Goto"
    );
}

#[test]
fn const_branch_elim_keeps_switch_for_conditionally_assigned_local() {
    // Regression: `let mut neg = false; if v < 0 { neg = true }; if neg
    // { ... }` was previously folded by const-branch-elim into an
    // unconditional jump to the `then` arm because the optimiser
    // remembered only the *last* constant assigned to `neg` rather than
    // detecting the multiple-store case. Both the runtime `if v < 0`
    // and `if neg` checks must survive optimisation.
    let source = r"fn pick(v: i64) -> i64 {
    let mut neg = false
    if v < 0i64 { neg = true }
    if neg { 1i64 } else { 0i64 }
}
";
    let (mut bodies, tcx) = build(source);
    let body = &mut bodies[0];
    gossamer_mir::optimise(body, &tcx);
    let switch_count = body
        .blocks
        .iter()
        .filter(|b| matches!(b.terminator, gossamer_mir::Terminator::SwitchInt { .. }))
        .count();
    assert_eq!(
        switch_count, 2,
        "both `if v < 0` and `if neg` SwitchInts must survive - \
         conditionally assigned locals are not constants"
    );
}

#[test]
fn escape_analysis_accepts_simple_leaf_body() {
    let (bodies, _) = build("fn leaf() -> i64 { 99i64 }\n");
    let set = gossamer_mir::analyse_escape(&bodies[0]);
    assert!(set.escapes(gossamer_mir::Local::RETURN));
}

#[test]
fn trait_impl_method_with_match_tail_lowers() {
    let source = r"
struct App { x: i64 }

trait Handler {
    fn serve(&self, n: i64) -> i64;
}

impl Handler for App {
    fn serve(&self, n: i64) -> i64 {
        match n {
            0i64 => 1i64,
            _ => 2i64,
        }
    }
}

fn main() { }
";
    let (bodies, _) = build(source);
    // Impl methods are mangled to `Type::method` so that two
    // impls with the same method name on different types do not
    // collide in the codegen's by-name dispatch table. Either
    // form should appear: the trait impl's mangled name keys on
    // the impl's `self_name` (`App`).
    assert!(
        bodies
            .iter()
            .any(|b| b.name == "serve" || b.name == "App::serve"),
        "expected the impl method body to be lowered (mangled or bare)"
    );
}

#[test]
fn match_on_int_literal_lowers_to_switchint() {
    let source = r"fn value() -> i64 {
    let n = 1i64
    match n {
        0i64 => 10i64,
        1i64 => 20i64,
        _ => 30i64,
    }
}
";
    let (bodies, _) = build(source);
    let body = &bodies[0];
    let has_switch_with_two_arms = body.blocks.iter().any(|b| match &b.terminator {
        Terminator::SwitchInt { arms, .. } => arms.len() == 2,
        _ => false,
    });
    assert!(
        has_switch_with_two_arms,
        "match should lower into a SwitchInt with both literal arms"
    );
}

#[test]
fn optimise_preserves_match_result_local_across_blocks() {
    // Post-optimise each arm block must still write its const value
    // into the shared result local - a block-local dead-store-elim
    // would drop them because the only use is in a later join block.
    let source = r"fn value() -> i64 {
    let n = 1i64
    match n {
        0i64 => 10i64,
        1i64 => 20i64,
        _ => 30i64,
    }
}
";
    let (mut bodies, tcx) = build(source);
    let body = &mut bodies[0];
    optimise(body, &tcx);
    let const_20_retained = body.blocks.iter().flat_map(|b| &b.stmts).any(|s| {
        matches!(
            &s.kind,
            StatementKind::Assign {
                rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(20))),
                ..
            }
        )
    });
    assert!(
        const_20_retained,
        "global dead-store-elim must keep the winning arm's Const(20) write"
    );
}

#[test]
fn match_with_guard_lowers_to_chained_branches() {
    // Guarded arms now compile to a sequential
    // `if pattern_predicate && guard { body } else next` chain
    // (see `lower_match_with_guards`), so the body must NOT
    // contain the unsupported placeholder anymore.
    let source = r"fn pick(n: i64) -> i64 {
    match n {
        x if x > 0i64 => 1i64,
        _ => 0i64,
    }
}
";
    let (bodies, _) = build(source);
    let body = &bodies[0];
    let has_unsupported_call = body.blocks.iter().flat_map(|b| &b.stmts).any(|s| {
        matches!(
            &s.kind,
            StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { name, .. },
                ..
            } if name.starts_with("unsupported")
        )
    });
    assert!(
        !has_unsupported_call,
        "guarded match arms should lower into a real if-chain, not the unsupported placeholder"
    );
    // Sanity: at least one SwitchInt terminator (the chain
    // emits one per arm) must be present.
    let has_switch = body
        .blocks
        .iter()
        .any(|b| matches!(b.terminator, Terminator::SwitchInt { .. }));
    assert!(
        has_switch,
        "guarded chain should produce SwitchInt branches"
    );
}

#[test]
fn tuple_destructuring_let_binds_each_element() {
    let source = r"fn value() -> i64 {
    let a, b = (11i64, 22i64)
    a + b
}
";
    let (bodies, _) = build(source);
    let body = &bodies[0];
    // Each binding is a fresh local read through a
    // Projection::Field(i) from the tuple local. Count how many
    // Field-projection reads land in the body.
    let field_projection_reads = body
        .blocks
        .iter()
        .flat_map(|b| &b.stmts)
        .filter(|s| match &s.kind {
            StatementKind::Assign {
                rvalue: Rvalue::Use(Operand::Copy(place)),
                ..
            } => place
                .projection
                .iter()
                .any(|p| matches!(p, gossamer_mir::Projection::Field(_))),
            _ => false,
        })
        .count();
    assert!(
        field_projection_reads >= 2,
        "tuple destructuring should emit two Field projection reads"
    );
}

#[test]
fn cast_expression_lowers_to_rvalue_cast() {
    let source = r"fn narrow(n: i64) -> i32 { n as i32 }
";
    let (bodies, _) = build(source);
    let body = &bodies[0];
    let has_cast = body.blocks.iter().flat_map(|b| &b.stmts).any(|s| {
        matches!(
            &s.kind,
            StatementKind::Assign {
                rvalue: Rvalue::Cast { .. },
                ..
            }
        )
    });
    assert!(has_cast, "cast expression should emit Rvalue::Cast");
}

#[test]
fn array_repeat_lowers_to_rvalue_repeat() {
    let source = r"fn value() -> i64 {
    let xs = [42i64; 3i64]
    xs[1i64]
}
";
    let (bodies, _) = build(source);
    let body = &bodies[0];
    let has_repeat = body.blocks.iter().flat_map(|b| &b.stmts).any(|s| {
        matches!(
            &s.kind,
            StatementKind::Assign {
                rvalue: Rvalue::Repeat { count: 3, .. },
                ..
            }
        )
    });
    assert!(has_repeat, "expected Rvalue::Repeat with count 3");
}

#[test]
fn runtime_vec_capacity_builds_directly_in_let_binding() {
    let source = r"fn make(n: i64) -> i64 {
    let mut xs: Vec<i64> = Vec::with_capacity(n)
    for _ in 0..n { xs.push(0i64) }
    xs[0] = 7
    xs.len()
}
";
    let (bodies, _) = build(source);
    let body = &bodies[0];
    let names = call_symbol_names(body);
    assert!(
        names
            .iter()
            .any(|name| name == "gos_rt_vec_with_capacity"),
        "dynamic Vec storage must reserve its requested capacity directly"
    );
    assert!(
        names.iter().any(|name| name == "gos_rt_vec_push"),
        "Vec initialization must use the explicit source push loop"
    );
}

#[test]
fn fresh_struct_return_with_vec_field_uses_managed_shallow_copy() {
    let source = r#"
struct Rec { data: Vec<i64>, name: String }

fn make() -> Rec {
    Rec { data: Vec::from([1, 2, 3]), name: "row" }
}

fn main() {
    let rec = make()
    println("{}", rec.data.len())
}
"#;
    let (bodies, _) = build(source);
    let main = bodies.iter().find(|body| body.name == "main").expect("main");
    assert!(
        !call_symbol_names(main)
            .iter()
            .any(|name| name == "gos_rt_vec_clone"),
        "a fresh function result must not deep-clone its Vec field"
    );
    let rec = main
        .locals
        .iter()
        .position(|decl| decl.debug_name.as_ref().is_some_and(|name| name.name == "rec"))
        .map(|index| Local(index as u32))
        .expect("rec binding");
    let shallow_copy = main.blocks.iter().any(|block| {
        block.stmts.iter().any(|stmt| {
            matches!(
                &stmt.kind,
                StatementKind::Assign {
                    place,
                    rvalue: Rvalue::Use(Operand::Copy(source)),
                } if place.local == rec
                    && place.projection.is_empty()
                    && source.local != rec
                    && source.projection.is_empty()
            )
        })
    });
    let built_in_place = main.blocks.iter().any(|block| {
        matches!(&block.terminator, Terminator::Call { destination, .. }
            if destination.local == rec && destination.projection.is_empty())
    });
    assert!(
        shallow_copy || built_in_place,
        "the owned binding must take the fresh result whole, written by the call or \
         shallow-copied from its temporary, so RC insertion can balance its managed fields"
    );
}

#[test]
fn monomorphise_emits_one_specialised_body_per_distinct_substitution() {
    let source = r"fn ident<T>(x: T) -> T { x }

fn value() -> i64 {
    let a = ident::<i64>(10i64)
    let b = ident::<i64>(32i64)
    a + b
}
";
    let (hir, mut bodies, mut tcx) = build_with_hir(source);
    // Before monomorphisation: one generic body + main.
    assert!(bodies.iter().any(|b| b.name == "ident"));
    let before_count = bodies.len();
    gossamer_mir::monomorphise(&hir, &mut bodies, &mut tcx);
    // After: at least one specialised `ident` copy registered under
    // a `fn#…__mono__…` name. Two call sites with the same substs
    // collapse into a single specialisation.
    let specialised_count = bodies
        .iter()
        .filter(|b| b.name.starts_with("fn#") && b.name.contains("__mono__"))
        .count();
    assert!(
        specialised_count >= 1,
        "expected at least one mangled specialised body; bodies: {:?}",
        bodies.iter().map(|b| &b.name).collect::<Vec<_>>()
    );
    assert!(
        bodies.len() > before_count,
        "specialisation should add bodies"
    );
}

#[test]
fn monomorphise_emits_distinct_bodies_for_distinct_type_arguments() {
    let source = r"fn first<T>(a: T, b: T) -> T { a }

fn value() -> i64 {
    let i = first::<i64>(10i64, 20i64)
    let b = first::<bool>(true, false)
    if b { i } else { 0i64 }
}
";
    let (hir, mut bodies, mut tcx) = build_with_hir(source);
    gossamer_mir::monomorphise(&hir, &mut bodies, &mut tcx);
    let specialised: Vec<&String> = bodies
        .iter()
        .map(|b| &b.name)
        .filter(|n| n.starts_with("fn#") && n.contains("__mono__"))
        .collect();
    assert!(
        specialised.len() >= 2,
        "expected two distinct specialisations (i64 and bool); got {specialised:?}"
    );
}

#[test]
fn for_loop_over_exclusive_range_lowers_to_counter_loop() {
    let source = r"fn value() -> i64 {
    let mut sum = 0i64
    for n in 0i64..5i64 {
        sum = sum + n
    }
    sum
}
";
    let (bodies, _) = build(source);
    let body = &bodies[0];
    let has_method_call_remnant = body.blocks.iter().flat_map(|b| &b.stmts).any(|s| {
        matches!(
            &s.kind,
            StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic {
                    name: "unsupported_match_with_guards"
                        | "unsupported_match_complex_pattern"
                        | "unsupported_match_multiple_wildcard_arms"
                        | "unsupported_match_int_literal_unparseable"
                        | "unsupported_expr_range"
                        | "unsupported_expr_closure"
                        | "unsupported_expr_placeholder"
                        | "unsupported_field_access_unknown_struct"
                        | "unsupported_field_access_unknown_field"
                        | "unsupported_array_repeat_dynamic_count"
                        | "unsupported",
                    ..
                },
                ..
            }
        )
    });
    assert!(
        !has_method_call_remnant,
        "for-range must lower through the counter-loop shortcut, not the unsupported placeholder"
    );
    let has_add_op = body.blocks.iter().flat_map(|b| &b.stmts).any(|s| {
        matches!(
            &s.kind,
            StatementKind::Assign {
                rvalue: Rvalue::BinaryOp { op: BinOp::Add, .. },
                ..
            }
        )
    });
    assert!(has_add_op, "expected the counter increment BinaryOp");
}

#[test]
fn for_loop_over_array_literal_lowers_to_indexed_loop() {
    let source = r"fn value() -> i64 {
    let mut sum = 0i64
    for x in [10i64, 20i64, 30i64] {
        sum = sum + x
    }
    sum
}
";
    let (bodies, _) = build(source);
    let body = &bodies[0];
    let has_unsupported = body.blocks.iter().flat_map(|b| &b.stmts).any(|s| {
        matches!(
            &s.kind,
            StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic {
                    name: "unsupported_match_with_guards"
                        | "unsupported_match_complex_pattern"
                        | "unsupported_match_multiple_wildcard_arms"
                        | "unsupported_match_int_literal_unparseable"
                        | "unsupported_expr_range"
                        | "unsupported_expr_closure"
                        | "unsupported_expr_placeholder"
                        | "unsupported_field_access_unknown_struct"
                        | "unsupported_field_access_unknown_field"
                        | "unsupported_array_repeat_dynamic_count"
                        | "unsupported",
                    ..
                },
                ..
            }
        )
    });
    assert!(
        !has_unsupported,
        "for-array must lower to the indexed-loop shortcut"
    );
}

#[test]
fn struct_literal_lowers_to_aggregate_and_field_access_to_projection() {
    let source = r"
struct Point { x: i64, y: i64 }

fn value() -> i64 {
    let p = Point { x: 10i64, y: 32i64 }
    p.x + p.y
}
";
    let (bodies, _) = build(source);
    let body = bodies.iter().find(|b| b.name == "value").expect("value body");
    let has_aggregate = body.blocks.iter().flat_map(|b| &b.stmts).any(|s| {
        matches!(
            &s.kind,
            StatementKind::Assign { rvalue: Rvalue::Aggregate { operands, .. }, .. }
                if operands.len() == 2
        )
    });
    assert!(
        has_aggregate,
        "struct literal should lower to Rvalue::Aggregate"
    );
    let field_reads = body
        .blocks
        .iter()
        .flat_map(|b| &b.stmts)
        .filter(|s| match &s.kind {
            StatementKind::Assign {
                rvalue: Rvalue::Use(Operand::Copy(place)),
                ..
            } => place
                .projection
                .iter()
                .any(|p| matches!(p, gossamer_mir::Projection::Field(_))),
            _ => false,
        })
        .count();
    assert!(
        field_reads >= 2,
        "expected two field projections for p.x and p.y"
    );
}

#[test]
fn struct_literal_respects_declaration_order_under_reordered_initialisers() {
    let source = r"
struct Pair { a: i64, b: i64 }

fn value() -> i64 {
    let p = Pair { a: 3i64, b: 7i64 }
    p.a
}
";
    let (bodies, _) = build(source);
    let body = bodies.iter().find(|b| b.name == "value").expect("value body");
    // Find the aggregate statement and capture the operand order.
    let aggregate_operands = body
        .blocks
        .iter()
        .flat_map(|b| &b.stmts)
        .find_map(|s| match &s.kind {
            StatementKind::Assign {
                rvalue: Rvalue::Aggregate { operands, .. },
                ..
            } => Some(operands.clone()),
            _ => None,
        })
        .expect("expected struct aggregate");
    assert_eq!(aggregate_operands.len(), 2);
    // Each operand is Copy(Local(N)); resolve each back to its
    // originating literal by walking the statement list.
    let find_const = |local: Local| -> Option<i128> {
        for block in &body.blocks {
            for stmt in &block.stmts {
                if let StatementKind::Assign {
                    place,
                    rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(n))),
                } = &stmt.kind
                {
                    if place.local == local {
                        return Some(*n);
                    }
                }
            }
        }
        None
    };
    let operand_constants: Vec<Option<i128>> = aggregate_operands
        .iter()
        .map(|op| match op {
            Operand::Copy(place) => find_const(place.local),
            _ => None,
        })
        .collect();
    assert_eq!(
        operand_constants,
        vec![Some(3), Some(7)],
        "operand[0] must be `a`'s value (3), operand[1] must be `b`'s value (7)"
    );
}

#[test]
fn optimise_preserves_index_const_behind_projection_read() {
    let source = r"fn value() -> i64 {
    let xs = [5i64, 7i64, 9i64]
    xs[2i64]
}
";
    let (mut bodies, tcx) = build(source);
    let body = &mut bodies[0];
    optimise(body, &tcx);
    let has_aggregate = body.blocks.iter().flat_map(|b| &b.stmts).any(|s| {
        matches!(
            &s.kind,
            StatementKind::Assign {
                rvalue: Rvalue::Aggregate { .. },
                ..
            }
        )
    });
    assert!(has_aggregate, "array aggregate was eliminated");
    let has_index_const = body.blocks.iter().flat_map(|b| &b.stmts).any(|s| {
        matches!(
            &s.kind,
            StatementKind::Assign {
                rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(2))),
                ..
            }
        )
    });
    assert!(
        has_index_const,
        "index-holding Const(2) was dropped by dead-store-elim - projection reads must count as a use of the index local"
    );
}

#[test]
fn monomorphise_rewrites_call_sites_to_reference_specialised_names() {
    // Verifies end-to-end: after monomorphise, the call sites inside
    // `main` reference the mangled specialised body names so the
    // native backend can dispatch directly through `callees_by_name`.
    let source = r"fn first<T>(a: T, b: T) -> T { a }

fn value() -> i64 {
    let x = first::<i64>(10i64, 20i64)
    let y = first::<i64>(30i64, 40i64)
    x + y
}
";
    let (hir, mut bodies, mut tcx) = build_with_hir(source);
    gossamer_mir::monomorphise(&hir, &mut bodies, &mut tcx);
    // The distinct (def, substs) pair deduplicates to one specialised
    // body, shared between the two call sites.
    let mangled: Vec<String> = bodies
        .iter()
        .map(|b| b.name.clone())
        .filter(|n| n.starts_with("fn#") && n.contains("__mono__"))
        .collect();
    assert_eq!(
        mangled.len(),
        1,
        "two calls with identical substs should share one specialised body; got {mangled:?}"
    );
    let main = bodies.iter().find(|b| b.name == "value").expect("value");
    // Both call sites name the specialised body directly. A call left as a
    // `FnRef` would run the template, whose locals are opaque parameter
    // slots rather than the instantiation's real types.
    let named: Vec<String> = main
        .blocks
        .iter()
        .filter_map(|b| match &b.terminator {
            Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                ..
            } => Some(name.clone()),
            _ => None,
        })
        .filter(|n| n.contains("__mono__"))
        .collect();
    assert_eq!(
        named,
        vec![mangled[0].clone(), mangled[0].clone()],
        "both call sites must dispatch to the specialised name"
    );
}

#[test]
fn monomorphise_leaves_calls_to_non_generic_functions_untouched() {
    // A fn with no type parameters must keep empty substs and never
    // emit a specialised copy - specialisation must be driven by
    // substs, not by every Call terminator.
    let source = r"fn double(n: i64) -> i64 { n * 2i64 }

fn value() -> i64 {
    double(21i64)
}
";
    let (hir, mut bodies, mut tcx) = build_with_hir(source);
    let before = bodies.len();
    gossamer_mir::monomorphise(&hir, &mut bodies, &mut tcx);
    let mangled_count = bodies
        .iter()
        .filter(|b| b.name.starts_with("fn#") && b.name.contains("__mono__"))
        .count();
    assert_eq!(
        mangled_count,
        0,
        "monomorphic call must not produce a specialised body; bodies: {:?}",
        bodies.iter().map(|b| &b.name).collect::<Vec<_>>()
    );
    assert_eq!(bodies.len(), before, "no extra bodies expected");
}

/// The discriminant reads and `SwitchInt` arm counts of one body, in block
/// order: what a variant match costs before its arms run.
fn dispatch_shape(body: &gossamer_mir::Body) -> (usize, Vec<usize>) {
    let mut disc_reads = 0;
    let mut switches = Vec::new();
    for block in &body.blocks {
        for stmt in &block.stmts {
            match &stmt.kind {
                StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name, .. },
                    ..
                } if matches!(*name, "gos_enum_disc" | "gos_enum_disc_tag") => disc_reads += 1,
                // An enum stored by value keeps its tag in its first word.
                StatementKind::Assign {
                    rvalue: Rvalue::Use(Operand::Copy(place)),
                    ..
                } if place.local == Local(1)
                    && place.projection.as_slice() == [gossamer_mir::Projection::Field(0)] =>
                {
                    disc_reads += 1;
                }
                _ => {}
            }
        }
        if let Terminator::SwitchInt { arms, .. } = &block.terminator {
            switches.push(arms.len());
        }
    }
    (disc_reads, switches)
}

#[test]
fn flat_enum_match_dispatches_through_one_switch() {
    let (bodies, _) = build(
        r#"
enum Tree { Node(Tree, Tree), Nil }

fn check(tree: Tree) -> i64 {
    match tree {
        Tree::Node(l, r) => 1 + check(l) + check(r),
        Tree::Nil => 0,
    }
}

fn main() { println("{}", check(Tree::Nil)) }
"#,
    );
    let body = bodies
        .iter()
        .find(|b| b.name == "check")
        .expect("check body");
    let (disc_reads, switches) = dispatch_shape(body);
    assert_eq!(disc_reads, 1, "one discriminant read for the whole match");
    assert_eq!(
        switches,
        vec![2],
        "one SwitchInt carrying an arm per matched variant"
    );
}

#[test]
fn flat_enum_match_over_three_variants_still_reads_the_tag_once() {
    let (bodies, _) = build(
        r#"
enum Shape { Circle(f64), Rect(f64, f64), Empty }

fn area(s: Shape) -> f64 {
    match s {
        Shape::Circle(r) => 3.0 * r * r,
        Shape::Rect(w, h) => w * h,
        Shape::Empty => 0.0,
    }
}

fn main() { println("{}", area(Shape::Empty)) }
"#,
    );
    let body = bodies.iter().find(|b| b.name == "area").expect("area body");
    let (disc_reads, switches) = dispatch_shape(body);
    assert_eq!(disc_reads, 1, "one discriminant read for the whole match");
    assert_eq!(switches, vec![3], "one arm per matched variant");
}

#[test]
fn guarded_enum_match_keeps_the_chain_lowering() {
    let (bodies, _) = build(
        r#"
enum Shape { Circle(f64), Empty }

fn describe(s: Shape) -> i64 {
    match s {
        Shape::Circle(r) if r > 1.0 => 2,
        Shape::Circle(_) => 1,
        Shape::Empty => 0,
    }
}

fn main() { println("{}", describe(Shape::Empty)) }
"#,
    );
    let body = bodies
        .iter()
        .find(|b| b.name == "describe")
        .expect("describe body");
    let (disc_reads, _) = dispatch_shape(body);
    assert!(
        disc_reads > 1,
        "a guard needs the per-arm chain, which re-reads the tag"
    );
}

/// A variant named by two arms keeps the first, and the switch carries one
/// key for it. A second key with the same value is not a switch LLVM will
/// accept, and the arm it names is unreachable anyway.
#[test]
fn a_repeated_variant_arm_yields_one_switch_key() {
    let (bodies, _) = build(
        r#"
enum Tree { Node(Tree, Tree), Nil }

fn f(t: Tree) -> i64 {
    match t {
        Tree::Nil => 1,
        Tree::Nil => 2,
        Tree::Node(l, r) => f(l) + f(r),
    }
}

fn main() { println("{}", f(Tree::Nil)) }
"#,
    );
    let body = bodies.iter().find(|b| b.name == "f").expect("f body");
    for block in &body.blocks {
        if let Terminator::SwitchInt { arms, .. } = &block.terminator {
            let mut keys: Vec<i128> = arms.iter().map(|(k, _)| *k).collect();
            let before = keys.len();
            keys.sort_unstable();
            keys.dedup();
            assert_eq!(keys.len(), before, "every switch key is distinct: {arms:?}");
        }
    }
}

/// A catch-all arm answers every value the arms above it did not name, so a
/// variant arm written after it is unreachable and must not claim a switch
/// key of its own.
#[test]
fn a_variant_arm_after_a_catch_all_claims_no_switch_key() {
    let (bodies, _) = build(
        r#"
enum Tree { Node(Tree, Tree), Nil }

fn f(t: Tree) -> i64 {
    match t {
        _ => 0
        Tree::Nil => 1
    }
}

fn main() { println("{}", f(Tree::Nil)) }
"#,
    );
    let body = bodies.iter().find(|b| b.name == "f").expect("f body");
    for block in &body.blocks {
        if let Terminator::SwitchInt { arms, .. } = &block.terminator {
            assert!(
                arms.is_empty(),
                "the catch-all takes every value, so no arm is keyed: {arms:?}"
            );
        }
    }
}

/// Counts how many of `body`'s vec accesses reach the unchecked runtime
/// symbol, and how many stay checked.
fn access_split(body: &gossamer_mir::Body) -> (usize, usize) {
    let names = call_symbol_names(body);
    let unchecked = names
        .iter()
        .filter(|n| n.as_str().ends_with("_unchecked"))
        .count();
    let checked = names
        .iter()
        .filter(|n| matches!(n.as_str(), "gos_rt_vec_get_i64" | "gos_rt_vec_set_i64"))
        .count();
    (unchecked, checked)
}

fn optimised_fn(source: &str, name: &str) -> gossamer_mir::Body {
    let (mut bodies, tcx) = build(source);
    let mut body = bodies
        .drain(..)
        .find(|b| b.name == name)
        .unwrap_or_else(|| panic!("{name} body"));
    optimise(&mut body, &tcx);
    body
}

#[test]
fn a_let_bound_affine_index_is_proven_in_range() {
    let body = optimised_fn(
        r#"
fn f(a: [i64], b: &mut Vec<i64>, base: i64, m: i64) {
    for c in 0..m { let i = base + c; b[i] = a[i] * 2 }
}
fn main() { let mut w: Vec<i64> = #[0, 0]; f(#[1, 2], &mut w, 0, 2); println("{}", w[0]) }
"#,
        "f",
    );
    let (unchecked, checked) = access_split(&body);
    assert_eq!(unchecked, 2, "both accesses run unchecked in the clone");
    assert_eq!(checked, 2, "the guarded original keeps its checks");
}

#[test]
fn an_affine_index_shifted_again_is_proven_in_range() {
    let body = optimised_fn(
        r#"
fn f(a: [i64], b: &mut Vec<i64>, base: i64, m: i64, n: i64) {
    for c in 0..m {
        let i = base + c
        b[i] = a[i - 1] + a[i + 1] + a[i - n] + a[i + n]
    }
}
fn main() {
    let mut w: Vec<i64> = #[0, 0, 0, 0]
    f(#[1, 2, 3, 4], &mut w, 1, 1, 1)
    println("{}", w[1])
}
"#,
        "f",
    );
    let (unchecked, _) = access_split(&body);
    assert_eq!(unchecked, 5, "each neighbour read and the write run unchecked");
}

#[test]
fn an_invariant_product_computed_in_the_body_is_a_base() {
    let body = optimised_fn(
        r#"
fn f(a: [i64], b: &mut Vec<i64>, r: i64, n: i64, m: i64) {
    for c in 0..m { let i = r * n + c; b[i] = a[i] * 2 }
}
fn main() {
    let mut w: Vec<i64> = #[0, 0]
    f(#[1, 2], &mut w, 0, 2, 2)
    println("{}", w[0])
}
"#,
        "f",
    );
    let (unchecked, _) = access_split(&body);
    assert_eq!(unchecked, 2, "r * n is the same on every iteration, so it is a base");
}

#[test]
fn an_index_the_loop_writes_keeps_its_check() {
    let body = optimised_fn(
        r#"
fn f(a: [i64], b: &mut Vec<i64>, m: i64) {
    let mut k = 0
    for c in 0..m { k += c; b[k] = a[k] * 2 }
}
fn main() {
    let mut w: Vec<i64> = #[0, 0]
    f(#[1, 2], &mut w, 1)
    println("{}", w[0])
}
"#,
        "f",
    );
    let (unchecked, checked) = access_split(&body);
    assert_eq!(unchecked, 0, "an index carried across iterations is not affine");
    assert_eq!(checked, 2, "both accesses stay checked");
}

#[test]
fn a_divisor_is_never_rebuilt_ahead_of_the_loop() {
    let body = optimised_fn(
        r#"
fn f(a: [i64], b: &mut Vec<i64>, p: i64, q: i64, m: i64) {
    for c in 0..m { let i = p / q + c; b[i] = a[i] * 2 }
}
fn main() {
    let mut w: Vec<i64> = #[0, 0]
    f(#[1, 2], &mut w, 0, 1, 1)
    println("{}", w[0])
}
"#,
        "f",
    );
    let (unchecked, _) = access_split(&body);
    assert_eq!(
        unchecked, 0,
        "a division panics on a zero divisor, so its value is not hoisted ahead of the guard"
    );
}

#[test]
fn a_payload_binding_is_read_in_place_only_when_nothing_runs_before_the_call() {
    let source = r"
struct Node { value: i64, left: Option<Node>, right: Option<Node> }

impl Node {
    fn sum(&self) -> i64 {
        let mut total = self.value
        if let Some(left) = self.left { total += left.sum() }
        if let Some(right) = self.right { total += right.sum() }
        total
    }

    fn counted(&self) -> i64 {
        let mut total = self.value
        if let Some(left) = self.left {
            total += 1
            total += left.counted()
        }
        total
    }
}
";
    let (bodies, _tcx) = build(source);
    let views = |name: &str| {
        let body = bodies
            .iter()
            .find(|body| body.name == name)
            .unwrap_or_else(|| panic!("{name} body"));
        gossamer_mir::carrier_payload_views(body).len()
    };
    assert_eq!(views("Node::sum"), 2);
    assert_eq!(views("Node::counted"), 0);
}

#[test]
fn extending_bytes_with_a_strings_bytes_appends_the_text_in_place() {
    let source = r"
fn appended(out: &mut Vec<u8>, s: String) {
    out.extend_from_slice(s.as_bytes())
    out.extend(s.as_bytes())
}
";
    let (bodies, _) = build(source);
    let body = bodies
        .iter()
        .find(|body| body.name == "appended")
        .expect("appended body");
    let names = call_symbol_names(body);
    assert_eq!(
        names
            .iter()
            .filter(|n| *n == "gos_rt_vec_extend_str_bytes")
            .count(),
        2,
        "{names:?}"
    );
    assert!(
        !names.iter().any(|n| n == "gos_rt_str_as_bytes"),
        "no byte vector is built to be copied: {names:?}"
    );
}

#[test]
fn a_byte_append_loop_becomes_one_append_and_a_changed_byte_stays_a_loop() {
    let source = r"
fn copied(out: &mut Vec<u8>, s: String) {
    for b in s.bytes() { out.push(b) }
}

fn shifted(out: &mut Vec<u8>, s: String) {
    for b in s.bytes() { out.push(b +% 1) }
}
";
    let (bodies, _) = build(source);
    let names = |name: &str| {
        call_symbol_names(
            bodies
                .iter()
                .find(|body| body.name == name)
                .unwrap_or_else(|| panic!("{name} body")),
        )
    };
    let copied = names("copied");
    assert!(
        copied.iter().any(|n| n == "gos_rt_vec_extend_str_bytes"),
        "{copied:?}"
    );
    let shifted = names("shifted");
    assert!(
        !shifted.iter().any(|n| n == "gos_rt_vec_extend_str_bytes"),
        "{shifted:?}"
    );
}

#[test]
fn a_loop_swapping_a_rising_index_with_a_falling_one_versions_unchecked() {
    let body = optimised_fn(
        r#"
fn flip(perm: &mut Vec<i64>, k: i64) {
    let k2 = (k + 1) >> 1
    for i in 0..k2 { perm.swap(i, k - i) }
}
fn main() { let mut w: Vec<i64> = #[1, 2, 3]; flip(&mut w, 2); println("{}", w[0]) }
"#,
        "flip",
    );
    let names = call_symbol_names(&body);
    assert!(
        names.iter().any(|n| n == "gos_rt_vec_swap_unchecked"),
        "the proven clone swaps without bounds checks: {names:?}"
    );
    assert!(
        names.iter().any(|n| n == "gos_rt_vec_swap_safe"),
        "the guarded original keeps its checks: {names:?}"
    );

    let scatter = optimised_fn(
        r#"
fn scatter(perm: &mut Vec<i64>, k: i64, step: i64) {
    for i in 0..k { perm.swap(i, k *% i +% step) }
}
fn main() { let mut w: Vec<i64> = #[1, 2, 3]; scatter(&mut w, 1, 0); println("{}", w[0]) }
"#,
        "scatter",
    );
    let names = call_symbol_names(&scatter);
    assert!(
        !names.iter().any(|n| n == "gos_rt_vec_swap_unchecked"),
        "a product index is not affine in the counter: {names:?}"
    );
}

#[test]
fn a_loop_indexing_a_field_of_a_struct_it_only_reads_versions_unchecked() {
    let body = optimised_fn(
        r#"
struct Grid { data: Vec<i64>, w: i64 }
fn row(g: &mut Grid, y: i64) {
    for x in 0..g.w { g.data[y * g.w + x] = x + y }
}
fn main() { let mut g = Grid { data: #[0; 4], w: 2 }; row(&mut g, 1); println("{}", g.data[3]) }
"#,
        "row",
    );
    let names = call_symbol_names(&body);
    assert!(
        names.iter().any(|n| n == "gos_rt_vec_set_i64_unchecked"),
        "the field reads stand outside the loop, so the store is proven: {names:?}"
    );

    let rebinding = optimised_fn(
        r#"
struct Grid { data: Vec<i64>, w: i64 }
fn row(g: &mut Grid, y: i64) {
    for x in 0..4 {
        g.data[y * g.w + x] = x
        g.w = x + 1
    }
}
fn main() { let mut g = Grid { data: #[0; 16], w: 2 }; row(&mut g, 1); println("{}", g.data[3]) }
"#,
        "row",
    );
    let names = call_symbol_names(&rebinding);
    assert!(
        !names.iter().any(|n| n == "gos_rt_vec_set_i64_unchecked"),
        "a loop that writes the struct re-reads its field: {names:?}"
    );
}

#[test]
fn a_loop_nest_reading_rows_it_never_resizes_reads_them_through_a_header_table() {
    let body = optimised_fn(
        r#"
fn count(grid: Vec<Vec<i64>>, links: Vec<i64>) -> i64 {
    let mut n = 0
    for y in 0..2 {
        for x in 0..2 {
            let ny = links[x]
            n += grid[ny][y]
        }
    }
    n
}
fn main() { println("{}", count(#[#[1, 2], #[3, 4]], #[1, 0])) }
"#,
        "count",
    );
    let names = call_symbol_names(&body);
    assert!(
        names.iter().any(|n| n == "gos_rt_vec_header_table"),
        "the nest reads rows from a table built on entry: {names:?}"
    );

    let helper = optimised_fn(
        r#"
fn touch(grid: &mut Vec<Vec<i64>>) { grid[0].push(1) }
fn count(grid: &mut Vec<Vec<i64>>) -> i64 {
    let mut n = 0
    for y in 0..2 {
        for x in 0..2 {
            n += grid[y % 2].len() + x
            touch(grid)
        }
    }
    n
}
fn main() { let mut g = #[#[1], #[2]]; println("{}", count(&mut g)) }
"#,
        "count",
    );
    let names = call_symbol_names(&helper);
    assert!(
        !names.iter().any(|n| n == "gos_rt_vec_header_table"),
        "a call handed the grid inside the nest can resize a row: {names:?}"
    );
}

#[test]
fn a_loop_nest_reading_struct_rows_reads_them_through_a_header_table() {
    let body = optimised_fn(
        r#"
struct Cell { alive: bool, n: i64 }
struct World { cells: Vec<Vec<Cell>>, h: i64, w: i64 }
fn count(world: &mut World, links: Vec<i64>) -> i64 {
    let mut n = 0
    for y in 0..world.h {
        for x in 0..world.w {
            let ny = links[x]
            if world.cells[ny][x].alive { n += 1 }
            world.cells[y][x].n = n
        }
    }
    n
}
fn main() {
    let mut w = World { cells: #[#[Cell { alive: true, n: 0 }]], h: 1, w: 1 }
    println("{}", count(&mut w, #[0]))
}
"#,
        "count",
    );
    let names = call_symbol_names(&body);
    assert!(
        names.iter().any(|n| n == "gos_rt_vec_header_table"),
        "rows of structs read and written in place come from the table: {names:?}"
    );
}

/// Checked operations `op` left in `body`.
fn checked(body: &gossamer_mir::Body, op: BinOp) -> usize {
    body.blocks
        .iter()
        .flat_map(|b| &b.stmts)
        .filter(|s| {
            matches!(&s.kind, StatementKind::Assign {
                rvalue: Rvalue::BinaryOp { op: found, .. },
                ..
            } if *found == op)
        })
        .count()
}

#[test]
fn masked_element_writes_bound_later_reads_of_the_same_vec() {
    let body = optimised_fn(
        r"
fn bump(n: i64) -> i64 {
    let mut a: Vec<i64> = Vec::with_capacity(8)
    for _ in 0..n { a.push(0) }
    for i in 0..n { a[i] = (a[i] + i) & 0xFFFFFF }
    a[0]
}
fn main() { println(bump(4)) }
",
        "bump",
    );
    assert_eq!(checked(&body, BinOp::Add), 0, "every element sum is proven in range");
}

#[test]
fn a_repeat_literal_bounds_later_reads_by_its_value() {
    let body = optimised_fn(
        r"
fn bump(n: i64) -> i64 {
    let mut a = #[0; n]
    for i in 0..n { a[i] = (a[i] + i) & 0xFFFFFF }
    a[0]
}
fn main() { println(bump(4)) }
",
        "bump",
    );
    assert_eq!(checked(&body, BinOp::Add), 0, "every element sum is proven in range");
}

#[test]
fn a_repeat_literal_of_an_unbounded_value_keeps_its_reads_checked() {
    let body = optimised_fn(
        r"
fn bump(n: i64, v: i64) -> i64 {
    let mut a = #[v; n]
    for i in 0..n { a[i] = (a[i] + i) & 0xFFFFFF }
    a[0]
}
fn main() { println(bump(4, i64::MAX)) }
",
        "bump",
    );
    assert_eq!(checked(&body, BinOp::Add), 2, "the repeated value may be i64::MAX");
}

#[test]
fn summing_a_vec_keeps_the_bounds_of_its_elements() {
    let body = optimised_fn(
        r"
fn bump(n: i64) -> i64 {
    let mut a = #[0; n]
    for i in 0..n { a[i] = (a[i] + i) & 0xFFFFFF }
    a.sum()
}
fn main() { println(bump(4)) }
",
        "bump",
    );
    assert_eq!(
        checked(&body, BinOp::Add),
        1,
        "only the running total of `sum` can overflow; the element sums are in range"
    );
}

#[test]
fn a_vec_lent_to_another_function_keeps_its_reads_checked() {
    let body = optimised_fn(
        r"
fn fill(xs: &mut Vec<i64>) { xs.push(i64::MAX) }
fn bump(n: i64) -> i64 {
    let mut a: Vec<i64> = Vec::with_capacity(8)
    a.push(0)
    fill(&mut a)
    for i in 0..n { a[i] = (a[i] + i) & 0xFFFFFF }
    a[0]
}
fn main() { println(bump(2)) }
",
        "bump",
    );
    assert_eq!(checked(&body, BinOp::Add), 2, "a callee may store any value, so both loop versions check");
}

#[test]
fn a_completed_square_bounds_its_operand() {
    let body = optimised_fn(
        r"
fn f(n: i64) -> i64 {
    let cells = n * n
    let side = n + 1
    cells - side
}
fn main() { println(f(4)) }
",
        "f",
    );
    assert_eq!(checked(&body, BinOp::Mul), 1, "the square itself stays checked");
    assert_eq!(checked(&body, BinOp::Add) + checked(&body, BinOp::Sub), 0);
}

#[test]
fn an_index_get_rejected_proves_nothing_about_it() {
    let body = optimised_fn(
        r"
fn probe(xs: Vec<i64>, i: i64) -> i64 {
    let got = xs.get(i)
    let next = i + 1
    match got { Some(v) => v + next, None => next }
}
fn main() { println(probe(#[1, 2], 1)) }
",
        "probe",
    );
    assert_eq!(checked(&body, BinOp::Add), 2, "`i + 1` may overflow after `get` answers None");
}

#[test]
fn a_versioned_loop_guard_never_traps() {
    let body = optimised_fn(
        r"
fn total(xs: Vec<i64>, n: i64) -> i64 {
    let mut s = 0
    for i in 0..n { s += xs[i] }
    s
}
fn main() { println(total(#[1, 2], 2)) }
",
        "total",
    );
    let (unchecked, _) = access_split(&body);
    assert_eq!(unchecked, 1, "the loop is versioned");
    assert_eq!(checked(&body, BinOp::Sub), 0, "an empty loop must not panic in its guard");
}

#[test]
fn a_proven_affine_index_is_computed_wrapping_in_the_unchecked_clone() {
    let body = optimised_fn(
        r"
fn f(a: [i64], b: &mut Vec<i64>, base: i64, m: i64) {
    for c in 0..m { let i = base + c; b[i] = a[i] }
}
fn main() { let mut w: Vec<i64> = #[0, 0]; f(#[1, 2], &mut w, 0, 2); println(w[0]) }
",
        "f",
    );
    assert_eq!(checked(&body, BinOp::Add), 1, "only the checked original computes `base + c` checked");
    assert!(checked(&body, BinOp::WrappingAdd) >= 1, "the clone computes it wrapping");
}

#[test]
fn map_container_values_keep_handle_ownership_when_copy_metadata_exists() {
    use gossamer_types::{IntTy, TyKind};
    let (_, mut tcx) = build("fn main() {}
");
    let string = tcx.intern(TyKind::String);
    let byte = tcx.intern(TyKind::Int(IntTy::U8));
    let map = tcx.intern(TyKind::HashMap { key: string, value: string, ordered: false });
    let vector = tcx.intern(TyKind::Vec(string));
    let bytes = tcx.intern(TyKind::Vec(byte));
    for (ty, expected) in [
        (map, Some("gos_rt_map_set_map_values")),
        (vector, Some("gos_rt_map_set_vec_values")),
        (bytes, Some("gos_rt_map_set_vec_values")),
    ] {
        tcx.register_aggr_copy_meta(ty, "copy_meta_for_other_context");
        assert_eq!(gossamer_mir::map_value_owner_marker(&tcx, ty), expected);
    }
}

#[test]
fn runtime_minted_vec_binds_without_a_copy_inside_and_outside_loops() {
    let source = r#"
fn in_loop(text: String) -> i64 {
    let mut total = 0
    for _ in 0..10 {
        let parts = text.split(" ")
        total += parts.len()
    }
    total
}

fn lines_in_loop(text: String) -> i64 {
    let mut total = 0
    for _ in 0..10 {
        let rows = text.lines()
        total += rows.len()
    }
    total
}

fn outside(text: String) -> i64 {
    let parts = text.split(" ")
    parts.len()
}

fn mutated(text: String) -> i64 {
    let mut parts = text.split(" ")
    parts.push("x")
    parts.len()
}
"#;
    let (bodies, _) = build(source);
    for name in ["in_loop", "lines_in_loop", "outside", "mutated"] {
        let body = bodies
            .iter()
            .find(|body| body.name == name)
            .unwrap_or_else(|| panic!("{name} body"));
        let clones = call_symbol_names(body)
            .iter()
            .filter(|symbol| symbol.as_str() == "gos_rt_vec_clone")
            .count();
        assert_eq!(clones, 0, "{name}: a Vec the runtime just made needs no copy");
    }
}

#[test]
fn a_rebound_collect_leaves_no_read_of_its_old_temporary() {
    let source = r#"
fn pairs_len() -> i64 {
    let pairs: Vec<(i64, String)> = (0..50).map(|i| (i, f"p{i}")).collect()
    pairs.len()
}
"#;
    let (bodies, _) = build(source);
    let body = bodies.iter().find(|b| b.name == "pairs_len").expect("pairs_len body");
    let mut written = std::collections::HashSet::new();
    for local in 0..=body.arity as usize {
        written.insert(local);
    }
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign { place, .. } = &stmt.kind {
                written.insert(place.local.0 as usize);
            }
        }
        if let Terminator::Call { destination, .. } = &block.terminator {
            written.insert(destination.local.0 as usize);
        }
    }
    for block in &body.blocks {
        for stmt in &block.stmts {
            if let StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { name, args },
                ..
            } = &stmt.kind
                && *name == "gos_rt_vec_set_slot_children"
            {
                for arg in args {
                    if let Operand::Copy(place) = arg {
                        assert!(
                            written.contains(&(place.local.0 as usize)),
                            "set_slot_children reads {:?}, which nothing writes",
                            place.local
                        );
                    }
                }
            }
        }
    }
}
