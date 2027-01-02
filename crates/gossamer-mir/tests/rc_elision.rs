#![allow(missing_docs)]

// A value whose last use hands it to a new holder pays for one share, not
// two, and a copy of a value nothing else observes is a handoff. The tests
// read the lowered body rather than a benchmark number, so a regression
// names itself.

mod common;

use common::lower;
use gossamer_mir::{Body, ConstValue, Operand, Projection, Rvalue, StatementKind, Terminator};

fn body<'a>(bodies: &'a [Body], name: &str) -> &'a Body {
    bodies
        .iter()
        .find(|body| body.name == name)
        .unwrap_or_else(|| panic!("no body {name}"))
}

/// How many times `body` calls the runtime helper `name`, as an intrinsic
/// statement or a call terminator.
fn count_calls(body: &Body, name: &str) -> usize {
    let statements = body
        .blocks
        .iter()
        .flat_map(|block| &block.stmts)
        .filter(|stmt| {
            matches!(
                &stmt.kind,
                StatementKind::Assign { rvalue: Rvalue::CallIntrinsic { name: n, .. }, .. }
                    if *n == name
            )
        })
        .count();
    let calls = body
        .blocks
        .iter()
        .filter(|block| {
            matches!(
                &block.terminator,
                Terminator::Call { callee: Operand::Const(ConstValue::Str(n)), .. } if n == name
            )
        })
        .count();
    statements + calls
}

#[test]
fn a_unique_local_pays_no_retain_and_one_release() {
    let (bodies, _) = lower("fn f() -> i64 {\n let xs = #[1, 2, 3]\n xs.len()\n}\n");
    let f = body(&bodies, "f");
    assert_eq!(count_calls(f, "gos_rt_vec_retain"), 0);
    assert_eq!(
        count_calls(f, "gos_rt_vec_free"),
        1,
        "one release at the end of scope"
    );
}

#[test]
fn a_value_read_after_it_is_stored_stores_a_copy() {
    let (bodies, _) =
        lower("fn f() -> i64 {\n let xs = #[1]\n let both = #[xs]\n both.len() + xs.len()\n}\n");
    let f = body(&bodies, "f");
    assert!(count_calls(f, "gos_rt_vec_clone") >= 1);
    assert_eq!(count_calls(f, "gos_rt_vec_retain"), 0);
}

#[test]
fn a_value_stored_by_its_last_use_hands_over_its_share() {
    let (bodies, _) = lower("fn f() -> i64 {\n let xs = #[1]\n let both = #[xs]\n both.len()\n}\n");
    assert_eq!(count_calls(body(&bodies, "f"), "gos_rt_vec_retain"), 0);
}

#[test]
fn a_copy_of_a_unique_vector_nothing_reads_again_is_a_handoff() {
    let (bodies, _) = lower(
        "fn build() -> Vec<i64> { #[1, 2] }\nfn f() -> i64 {\n let xs = build()\n let ys = xs\n ys.len()\n}\n",
    );
    assert_eq!(count_calls(body(&bodies, "f"), "gos_rt_vec_clone"), 0);
}

#[test]
fn a_row_of_aggregates_stored_by_its_last_use_is_handed_over() {
    let (bodies, _) = lower(
        "struct Cell { alive: bool, ns: Vec<i64> }\nfn f(h: i64, w: i64) -> i64 {\n let mut cells: Vec<Vec<Cell>> = #[]\n for _ in 0..h {\n let mut row: Vec<Cell> = #[]\n for _ in 0..w { row.push(Cell { alive: false, ns: #[] }) }\n cells.push(row)\n }\n cells.len()\n}\n",
    );
    assert_eq!(count_calls(body(&bodies, "f"), "gos_rt_vec_clone"), 0);
}

#[test]
fn a_row_of_constructed_values_stored_by_its_last_use_is_handed_over() {
    let (bodies, _) = lower(
        "struct Cell { alive: bool, ns: Vec<i64> }\nimpl Cell {\n fn new(a: bool) -> Cell { Cell { alive: a, ns: Vec::with_capacity(8) } }\n}\nfn f(h: i64, w: i64) -> i64 {\n let mut cells: Vec<Vec<Cell>> = #[]\n for _ in 0..h {\n let mut row: Vec<Cell> = #[]\n for _ in 0..w { row.push(Cell::new(false)) }\n cells.push(row)\n }\n cells.len()\n}\n",
    );
    assert_eq!(count_calls(body(&bodies, "f"), "gos_rt_vec_clone"), 0);
}

#[test]
fn a_swap_of_two_vectors_copies_neither() {
    let (bodies, _) = lower(
        "fn build(n: i64) -> Vec<i64> { #[n] }\nfn f() -> i64 {\n let mut a = build(1)\n let mut b = build(2)\n a, b = b, a\n a.push(3)\n a.len() + b.len()\n}\n",
    );
    let f = body(&bodies, "f");
    assert_eq!(
        count_calls(f, "gos_rt_vec_clone") + count_calls(f, "gos_rt_vec_clone_field"),
        0
    );
}

#[test]
fn a_copy_of_a_vector_read_again_stays_a_copy() {
    let (bodies, _) = lower(
        "fn build() -> Vec<i64> { #[1, 2] }\nfn f() -> i64 {\n let xs = build()\n let mut ys = xs\n ys.push(3)\n ys.len() + xs.len()\n}\n",
    );
    assert_eq!(count_calls(body(&bodies, "f"), "gos_rt_vec_clone"), 1);
}

#[test]
fn a_constructor_hands_its_fields_to_the_value_it_answers() {
    let (bodies, _) = lower(
        "struct Prog { ops: Vec<i64>, name: String }\nimpl Prog {\n fn new(n: i64) -> Prog {\n let mut ops = #[]\n for i in 0..n { ops.push(i) }\n let name = \"p\".repeat(2)\n Prog { ops: ops, name: name }\n }\n}\n",
    );
    let new = body(&bodies, "Prog::new");
    assert_eq!(count_calls(new, "gos_rt_vec_retain"), 0);
    assert_eq!(count_calls(new, "gos_rt_rc_retain"), 0);
    assert_eq!(count_calls(new, "gos_rt_str_retain_typed"), 0);
}

#[test]
fn a_block_with_both_kinds_of_handoff_keeps_the_value_it_builds() {
    // The consuming call's null lands at the start of the next block, which
    // also holds an aggregate whose operands hand over their shares. Both
    // rewrites must name the statements they were found at.
    let (bodies, _) = lower(
        "struct P { name: String, tags: Vec<String> }\nfn e() -> i64 {\n let p = P { name: \"a\", tags: #[\"x\", \"y\"] }\n let q = p\n q.tags.len() + q.name.len()\n}\n",
    );
    let e = body(&bodies, "e");
    let aggregates = e
        .blocks
        .iter()
        .flat_map(|block| &block.stmts)
        .filter(|stmt| {
            matches!(
                &stmt.kind,
                StatementKind::Assign { rvalue: Rvalue::Aggregate { operands, .. }, .. }
                    if operands.len() == 2
            )
        })
        .count();
    assert_eq!(
        aggregates, 1,
        "the struct literal must survive the rewrite: {e:#?}"
    );
}

#[test]
fn an_element_read_out_of_a_container_has_no_share_to_hand_over() {
    // `row` reads an element `rows` still owns, which the next iteration
    // reads again. `c` takes a vector of its own, never the element itself.
    let (bodies, _) = lower(
        "fn f(rows: Vec<Vec<i64>>) -> i64 {\n let mut c: Vec<Vec<i64>> = #[]\n for row in rows { c.push(row) }\n c.len()\n}\n",
    );
    assert!(count_calls(body(&bodies, "f"), "gos_rt_vec_clone") >= 1);
}

#[test]
fn a_local_read_out_of_a_container_is_copied_into_its_new_holder() {
    let (bodies, _) = lower(
        "fn f() -> i64 {\n let rows = #[#[1], #[2]]\n let mut c: Vec<Vec<i64>> = #[]\n for row in rows { c.push(row) }\n c.len()\n}\n",
    );
    assert!(count_calls(body(&bodies, "f"), "gos_rt_vec_clone") >= 1);
}

#[test]
fn a_store_paid_for_twice_keeps_its_accounting() {
    // The field store is followed by a retain of the stored string and one of
    // the field. Which of them is the field's share cannot be told apart, so
    // neither moves and the string is released once per store.
    let (bodies, _) = lower(
        "struct Doc { rendered: String, total: i64 }\nfn f(n: i64) -> i64 {\n let mut d = Doc { rendered: \"\", total: 0 }\n let mut i = 0\n while i < n {\n let mut r = String::with_capacity(16)\n r.push_str(\"row \")\n d.rendered = r\n d.total += d.rendered.byte_len()\n i += 1\n }\n d.total\n}\n",
    );
    assert!(count_calls(body(&bodies, "f"), "gos_rt_str_retain_typed") >= 1);
}

#[test]
fn a_carrier_of_a_vector_is_no_blob_holder_when_the_vector_type_has_a_copy_meta() {
    // Storing a `Vec<String>` into a static registers a copy meta for that
    // type, which describes its elements; a `Result` of one still holds a
    // handle, not a blob, so nothing releases it as an option slot.
    let source = "use std::errors\n\
        struct StringList { items: Vec<String> }\n\
        static mut NAMES: Vec<String> = #[]\n\
        fn parse(text: String) -> Result<StringList, errors::Error> {\n\
         if text.is_empty() { Err(errors::new(\"empty\")) } else { Ok(StringList { items: #[text] }) }\n}\n\
        fn list(text: String) -> Vec<String> {\n parse(text).map(|v| v.items).unwrap_or(#[])\n}\n\
        fn main() {\n unsafe { NAMES = #[\"a\"] }\n println(f\"{list(\"\").len()}\")\n}\n";
    let (bodies, tcx) = lower(source);
    let list = body(&bodies, "list");
    let slot_releases: Vec<String> = list
        .blocks
        .iter()
        .flat_map(|block| &block.stmts)
        .filter_map(|stmt| match &stmt.kind {
            StatementKind::Assign {
                rvalue:
                    Rvalue::CallIntrinsic {
                        name: "gos_rt_option_slot_release",
                        args,
                    },
                ..
            } => match args.first() {
                Some(Operand::Copy(place)) => Some(gossamer_types::printer::render_ty(
                    &tcx,
                    list.locals[place.local.0 as usize].ty,
                )),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert!(
        slot_releases
            .iter()
            .all(|ty| !ty.starts_with("Result<Vec<")),
        "slot releases of handle carriers: {slot_releases:?}"
    );
}

#[test]
fn a_closure_answering_a_captured_vector_gives_the_caller_a_copy() {
    let (bodies, _) = lower(
        "fn keeps(d: Vec<u8>) -> Vec<u8> {\n let f = || d\n f()\n}\nfn main() {\n let data = #[1u8, 2u8]\n let mut kept = keeps(data)\n kept[0] = 9u8\n println(kept.len() + data.len())\n}\n",
    );
    let closure = bodies
        .iter()
        .find(|b| b.name.starts_with("__closure"))
        .expect("the lifted closure");
    assert_eq!(
        count_calls(closure, "gos_rt_vec_clone"),
        1,
        "the capture stays the environment's, so the answer takes a vector of its own"
    );
}

#[test]
fn a_closure_built_each_iteration_is_released_when_its_call_returns() {
    let (mut bodies, tcx) = lower(
        "fn note(s: String) { println(s) }\nfn walk(n: i64) -> i64 {\n let mut order: Vec<i64> = #[0; n]\n for i in 0..n { order[i] = (i * 7919) % n }\n let mut total = 0\n let mut k = 0\n while k < 3 {\n let mut keys: Vec<i64> = Vec::with_capacity(n)\n for i in 0..n { keys.push(i + k) }\n note(\"filled\")\n order.sort_by(|a, b| keys[a] - keys[b])\n total += order[0]\n k += 1\n }\n total\n}\nfn main() { println(walk(10)) }\n",
    );
    for body in &mut bodies {
        gossamer_mir::optimise(body, &tcx);
    }
    let walk = body(&bodies, "walk");
    let (env, next) = walk
        .blocks
        .iter()
        .find_map(|block| match &block.terminator {
            Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                args,
                target: Some(next),
                ..
            } if name.starts_with("gos_rt_vec_sort_by") => match args.get(1) {
                Some(Operand::Copy(env)) => Some((env.local, *next)),
                _ => None,
            },
            _ => None,
        })
        .expect("the sort call and its closure");
    // The environment holds a share of `keys`; giving it back as the sort
    // returns lets each iteration's `keys` go at the iteration's end rather
    // than when the next iteration's closure replaces it.
    let released = walk.blocks[next.0 as usize].stmts.iter().any(|stmt| {
        matches!(&stmt.kind, StatementKind::Assign {
            rvalue: Rvalue::CallIntrinsic { name: "gos_rt_rc_release", args },
            ..
        } if matches!(args.first(), Some(Operand::Copy(p)) if p.local == env))
    });
    assert!(
        released,
        "the closure should be released as the sort returns"
    );
}

/// The number of retains and releases in the optimised function `name`.
fn node_counts(source: &str, name: &str) -> usize {
    let (mut bodies, tcx) = lower(source);
    for body in &mut bodies {
        gossamer_mir::optimise(body, &tcx);
    }
    let body = body(&bodies, name);
    count_calls(body, "gos_rt_rc_retain") + count_calls(body, "gos_rt_rc_release")
}

const FROZEN_SITE: &str = "use std::sync::MutexCell\n\
     struct Site { names: Vec<String>, hits: MutexCell<i64>, limit: i64\n\
     fn has(&self, name: String) -> bool { self.names.contains(name) }\n\
     }\n\
     struct App { site: Frozen<Site> }\n";

#[test]
fn reading_through_a_frozen_field_of_the_receiver_counts_nothing() {
    let source = format!(
        "{FROZEN_SITE}impl App {{\n\
         fn pick(&self, name: String) -> i64 {{\n\
         if self.site.names.is_empty() {{ return 0 }}\n\
         if self.site.has(name) {{ self.site.limit }} else {{ self.site.names.len() }}\n\
         }}\n\
         }}\n"
    );
    assert_eq!(node_counts(&source, "App::pick"), 0);
}

#[test]
fn a_frozen_value_kept_past_its_source_takes_a_share() {
    let source = format!(
        "{FROZEN_SITE}struct Ctx {{ site: Frozen<Site>, n: i64 }}\n\
         impl App {{ fn ctx(&self) -> Ctx {{ Ctx {{ site: self.site, n: 1 }} }} }}\n\
         fn swap(mut app: App, other: App) -> i64 {{\n\
         let site = app.site\n\
         app = other\n\
         site.names.len() + app.site.names.len()\n\
         }}\n"
    );
    assert!(node_counts(&source, "App::ctx") > 0);
    assert!(node_counts(&source, "swap") > 0);
}

// A type with `impl Drop` can be written through another variable, so the
// record must stay retained while its vector is in use.
#[test]
fn a_shared_record_that_can_change_is_still_counted() {
    let source = "struct Log { lines: Vec<String> }\n\
         impl Drop for Log { fn drop(&mut self) { println(\"closed\") } }\n\
         struct App { log: Log }\n\
         impl App {\n\
         fn count(&self, reset: Fn() -> i64) -> i64 {\n\
         let log = self.log\n\
         let n = reset()\n\
         n + log.lines.len()\n\
         }\n\
         }\n";
    assert!(node_counts(source, "App::count") > 0);
}

#[test]
fn a_string_searched_for_takes_no_share() {
    let (mut bodies, tcx) = lower(
        "struct Row { name: String, kind: String }\n\
         struct Names { seen: Vec<String> }\n\
         impl Names { fn has(&self, row: Row) -> bool { self.seen.contains(row.name) } }\n",
    );
    for body in &mut bodies {
        gossamer_mir::optimise(body, &tcx);
    }
    let has = body(&bodies, "Names::has");
    assert_eq!(count_calls(has, "gos_rt_vec_contains_str"), 1);
    assert_eq!(count_calls(has, "gos_rt_str_retain_typed"), 0);
}

#[test]
fn a_vector_field_lent_as_mut_on_every_iteration_takes_no_share() {
    let source = "struct P { x: f64, v: f64 }\n\
         fn step(ps: &mut [P], i: i64) { ps[i].x += ps[i].v }\n\
         struct Sim { ps: Vec<P> }\n\
         impl Sim {\n\
         fn run(&mut self) { for i in 0..self.ps.len() { step(&mut self.ps, i) } }\n\
         }\n\
         fn main() { let mut s = Sim { ps: #[P { x: 1.0, v: 2.0 }] }\n\
         s.run()\n\
         println(s.ps[0].x) }\n";
    let (mut bodies, tcx) = lower(source);
    for body in &mut bodies {
        gossamer_mir::optimise(body, &tcx);
    }
    let run = body(&bodies, "Sim::run");
    assert_eq!(count_calls(run, "gos_rt_vec_retain"), 0);
}

#[test]
fn an_element_read_through_a_field_of_an_unwritten_local_takes_no_share() {
    // `table.high[i]` copies the field into a holder to index it; the holder
    // only borrows, since nothing writes `table` while the loop runs, even
    // across a call that writes another local through `&mut`.
    let (bodies, _) = lower(
        "struct Table {\n total: i64\n low: Vec<i64>\n high: Vec<i64>\n}\n\
         struct Out {\n bits: Vec<i64>\n}\n\
         impl Out {\n fn put(&mut self, b: i64) { self.bits.push(b) }\n}\n\
         fn f(data: Vec<i64>) -> i64 {\n\
          let table = Table { total: 3, low: #[0, 1, 2], high: #[1, 2, 3] }\n\
          let mut out = Out { bits: #[] }\n\
          let mut acc = 0\n\
          for d in data {\n\
           acc += table.high[d] * table.low[d] / table.total\n\
           out.put(acc)\n\
          }\n\
          acc + out.bits.len()\n\
         }\n",
    );
    let f = body(&bodies, "f");
    assert_eq!(
        count_calls(f, "gos_rt_vec_retain"),
        0,
        "no holder retains a field"
    );
}

/// A router's shape: a view and its captures matched out of a temporary, and
/// handed to a function that calls the view.
const ROUTER: &str = "enum Match {\n\
    Found(Fn(String, Vec<(String, String)>) -> String, Vec<(String, String)>, i64)\n\
    Wrong(Vec<String>)\n\
    Missing\n}\n\
    fn show(path: String, params: Vec<(String, String)>) -> String { f\"{path} {params.len()}\" }\n\
    fn resolve(path: String) -> Match {\n\
    if path == \"\" { return Match::Missing }\n\
    if path == \"x\" { return Match::Wrong(#[path]) }\n\
    Match::Found(show, #[(\"id\", path)], 3)\n}\n\
    fn answer(view: Fn(String, Vec<(String, String)>) -> String, path: String, params: Vec<(String, String)>) -> String {\n\
    view(path, params)\n}\n\
    fn respond(path: String, observed: bool) -> (String, String) {\n\
    match resolve(path) {\n\
    Match::Found(view, params, index) => {\n\
    if !observed && index == 3 { return (answer(view, path, params), \"\") }\n\
    (answer(view, path, params), f\"{index}\")\n}\n\
    Match::Wrong(allowed) => (allowed.join(\",\"), \"\")\n\
    Match::Missing => (\"none\", \"\")\n}\n}\n";

#[test]
fn a_payload_matched_out_of_a_temporary_takes_no_share_to_be_read() {
    let (bodies, _) = lower(&ROUTER.replace("answer(view, path, params)", "f\"{params.len()}\""));
    let respond = body(&bodies, "respond");
    assert_eq!(count_calls(respond, "gos_rt_vec_retain"), 0);
    assert_eq!(count_calls(respond, "gos_rt_vec_clone"), 0);
}

#[test]
fn a_matched_payload_handed_on_at_its_last_read_is_shared_with_each_call() {
    let (bodies, _) = lower(ROUTER);
    let respond = body(&bodies, "respond");
    assert_eq!(count_calls(respond, "gos_rt_vec_clone"), 0);
    assert_eq!(count_calls(respond, "gos_rt_vec_own_field"), 0);
    assert_eq!(
        count_calls(respond, "gos_rt_vec_retain"),
        2,
        "one share for each of the two calls"
    );
}

#[test]
fn a_vec_read_after_it_is_handed_on_is_still_copied() {
    let (bodies, _) = lower(
        "fn made(n: i64) -> Vec<i64> {\n let mut v = #[n]\n v.push(n)\n v\n}\n\
         fn grow(mut v: Vec<i64>) -> i64 { v.push(1); v.len() }\n\
         fn f(n: i64) -> i64 {\n let v = made(n)\n let a = grow(v)\n a + v.len()\n}\n",
    );
    let f = body(&bodies, "f");
    assert_eq!(count_calls(f, "gos_rt_vec_own_field"), 0);
}

const ROWS: &str = "struct Item {\n name: String\n tags: Vec<String>\n n: i64\n}\n\
struct Row {\n name: String\n tags: Vec<String>\n total: i64\n}\n";

#[test]
fn a_row_built_from_a_parameter_counts_only_what_the_row_keeps() {
    let source = format!(
        "{ROWS}fn row(it: Item, m: i64) -> Row {{\n Row {{ name: it.name, tags: it.tags, total: it.n * m }}\n}}\n"
    );
    let (bodies, _) = lower(&source);
    let row = body(&bodies, "row");
    assert_eq!(
        count_calls(row, "gos_rt_str_retain_typed"),
        1,
        "the row's share of the name"
    );
    assert_eq!(count_calls(row, "gos_rt_str_free_typed"), 0);
    assert_eq!(count_calls(row, "gos_rt_vec_free"), 0);
}

#[test]
fn a_parameter_handed_whole_to_a_writing_callee_keeps_its_share() {
    let source = "struct Label {\n text: String\n hits: i64\n}\n\
fn extend(label: &mut Label) {\n label.text = label.text + \"+\"\n label.hits += 1\n}\n\
fn twice(mut label: Label) -> String {\n extend(&mut label)\n extend(&mut label)\n label.text\n}\n\
fn through_copy(label: Label) -> String {\n let mut own = label\n extend(&mut own)\n own.text\n}\n";
    let (bodies, _) = lower(source);
    for name in ["twice", "through_copy"] {
        assert!(
            count_calls(body(&bodies, name), "gos_rt_str_retain_typed") >= 1,
            "{name} writes its own copy of the text, so it holds a share of it"
        );
    }
}

#[test]
fn an_aggregate_lent_to_a_function_value_takes_no_share_of_its_fields() {
    let source = "struct Site {\n name: String\n n: i64\n}\n\
struct Ctx {\n site: Frozen<Site>\n params: Vec<(String, String)>\n state: Option<String>\n}\n\
struct Handler {\n site: Frozen<Site>\n}\n\
impl Handler {\n fn answer(&self, view: Fn(i64, Ctx) -> Result<i64, String>, r: i64, params: Vec<(String, String)>, st: Option<String>) -> i64 {\n  \
match view(r, Ctx { site: self.site, params, state: st }) {\n   Ok(v) => v\n   Err(_) => -1\n  }\n }\n}\n";
    let (bodies, _) = lower(source);
    let answer = body(&bodies, "Handler::answer");
    for helper in [
        "gos_rt_rc_retain",
        "gos_rt_rc_release",
        "gos_rt_vec_retain",
        "gos_rt_vec_free",
        "gos_rt_result_payload_retain",
    ] {
        assert_eq!(count_calls(answer, helper), 0, "{helper}");
    }
}

#[test]
fn a_parameter_field_kept_past_the_call_still_takes_its_share() {
    let source =
        format!("{ROWS}fn keep(it: Item, into: &mut Vec<String>) {{\n into.push(it.name)\n}}\n");
    let (bodies, _) = lower(&source);
    assert_eq!(
        count_calls(body(&bodies, "keep"), "gos_rt_str_retain_typed"),
        1,
        "the vector's share of the name"
    );
}

#[test]
fn a_caller_frees_the_json_value_it_passes_to_a_function_that_answers_it() {
    let source = "use std::encoding::json\n\
fn same(v: json::Value, k: i64) -> json::Value {\n if k < 0 { return json::Value::Null }\n v\n}\n\
fn once(text: String, k: i64) -> i64 {\n let doc = json::parse(text).unwrap()\n let out = same(doc, k)\n \
if json::is_null(out) { 1 } else { 0 }\n}\n";
    let (bodies, _) = lower(source);
    // `same` answers a handle of its own, so the caller holds two.
    assert_eq!(count_calls(body(&bodies, "same"), "gos_rt_json_clone"), 1);
    let once = body(&bodies, "once");
    let returns = once
        .blocks
        .iter()
        .filter(|block| matches!(block.terminator, Terminator::Return))
        .count();
    assert!(
        count_calls(once, "gos_rt_json_free") >= 2 * returns,
        "the document and the answer are each freed at every return"
    );
}

#[test]
fn a_json_value_read_through_a_result_with_a_struct_error_is_freed() {
    let source = "use std::encoding::json\n\
struct Refused {\n status: i64\n message: String\n}\n\
fn checked(text: String) -> Result<i64, Refused> {\n \
let doc = json::parse(text).map_err(|e| Refused { status: 400, message: f\"body: {e}\" })?\n \
Ok(json::len(doc).unwrap_or(0))\n}\n";
    let (bodies, _) = lower(source);
    assert!(
        count_calls(body(&bodies, "checked"), "gos_rt_json_free") >= 1,
        "the document is the function's to free"
    );
}

#[test]
fn a_json_value_answered_inside_a_result_is_not_freed_by_the_function() {
    let source = "use std::encoding::json\n\
struct Refused {\n status: i64\n message: String\n}\n\
fn wrap(text: String) -> Result<json::Value, Refused> {\n \
let doc = json::parse(text).map_err(|e| Refused { status: 400, message: f\"body: {e}\" })?\n \
Ok(doc)\n}\n";
    let (bodies, _) = lower(source);
    let wrap = body(&bodies, "wrap");
    let stmts: Vec<_> = wrap.blocks.iter().flat_map(|block| &block.stmts).collect();
    // `Ok(doc)` is a tuple held in place: the tag, the document, the error.
    let built: Vec<_> = stmts
        .iter()
        .filter_map(|stmt| match &stmt.kind {
            StatementKind::Assign {
                place,
                rvalue: Rvalue::Aggregate { operands, .. },
            } if matches!(
                operands.as_slice(),
                [Operand::Const(ConstValue::Int(0)), Operand::Copy(_), _]
            ) =>
            {
                let mut document = place.clone();
                document.projection.push(Projection::Field(1));
                Some(document)
            }
            _ => None,
        })
        .collect();
    assert!(!built.is_empty(), "the function builds an `Ok`");
    for document in built {
        let counted = stmts.iter().any(|stmt| {
            matches!(&stmt.kind, StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { name: "gos_rt_json_field_clone", args },
                ..
            } if matches!(args.as_slice(), [Operand::Copy(place)] if *place == document))
        });
        assert!(counted, "the `Ok` adds a reference to the document");
    }
}

#[test]
fn a_json_update_of_a_value_freed_right_after_is_given_its_handle() {
    let (bodies, _) = lower(
        "use std::encoding::json\nfn f(n: i64) -> i64 {\n let mut doc = json::Value::object(#[(\"a\", json::Value::Int(1))])\n let mut i = 0\n while i < n {\n doc = json::set(doc, \"k\", json::Value::Int(i))\n json::set(&mut doc, \"j\", json::Value::Int(i))\n i += 1\n }\n json::len(doc).unwrap_or(0)\n}\n",
    );
    let f = body(&bodies, "f");
    assert_eq!(count_calls(f, "gos_rt_json_set_take"), 2);
    assert_eq!(count_calls(f, "gos_rt_json_set"), 0);
}

#[test]
fn a_json_update_of_a_value_read_again_copies_it() {
    let (bodies, _) = lower(
        "use std::encoding::json\nfn f() -> i64 {\n let doc = json::Value::object(#[(\"a\", json::Value::Int(1))])\n let other = json::set(doc, \"b\", json::Value::Int(2))\n let more = json::set(other, \"c\", other)\n json::len(doc).unwrap_or(0) + json::len(other).unwrap_or(0) + json::len(more).unwrap_or(0)\n}\n",
    );
    let f = body(&bodies, "f");
    assert_eq!(count_calls(f, "gos_rt_json_set_take"), 0);
    assert_eq!(count_calls(f, "gos_rt_json_set"), 2);
}

const TURNED: &str = "use std::encoding::json\n\
fn turned(v: json::Value) -> json::Value {\n if let Some(mut items) = json::as_array(v) {\n  \
items.reverse()\n  return json::Value::Array(items)\n }\n v\n}\n\
fn kept(v: json::Value) -> i64 {\n let list = json::as_array(v)\n let mut n = 0\n \
if let Some(mut items) = list {\n  items.reverse()\n  n += items.len()\n }\n \
if let Some(items) = list { n += items.len() }\n n\n}\n";

#[test]
fn a_list_taken_out_of_a_call_answer_is_changed_where_it_lies() {
    let (bodies, _) = lower(TURNED);
    let turned = body(&bodies, "turned");
    assert_eq!(count_calls(turned, "gos_rt_vec_clone"), 0);
    assert_eq!(count_calls(turned, "gos_rt_vec_own_field"), 1);
}

#[test]
fn a_list_its_option_still_holds_is_copied_before_it_changes() {
    let (bodies, _) = lower(TURNED);
    let kept = body(&bodies, "kept");
    assert_eq!(count_calls(kept, "gos_rt_vec_clone"), 1);
    assert_eq!(count_calls(kept, "gos_rt_vec_own_field"), 0);
}
