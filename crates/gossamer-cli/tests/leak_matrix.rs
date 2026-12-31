//! Memory-leak gate matrix.
//!
//! Each shape allocates heap memory inside a loop that runs many iterations.
//! If the per-iteration heap is reclaimed at scope end, peak RSS stays bounded
//! regardless of the iteration count; if it leaks, RSS grows with N and blows
//! past the cap. Every shape is gated three ways: peak RSS under the cap, no
//! reference-counted object left at exit (`RC_LIVE_AT_EXIT`), and the leak
//! ledger at the compiled baseline - one counter family alone misses leaks
//! the others see.
//!
//! Run just this gate: `cargo test -p gossamer-cli --test leak_matrix -- --nocapture`

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

mod common;

use common::par_map_ordered;

fn gos_bin() -> PathBuf {
    PathBuf::from(env::var("CARGO_BIN_EXE_gos").expect("CARGO_BIN_EXE_gos"))
}

/// Peak RSS below this is "bounded"; a per-iteration leak at these iteration
/// counts pushes well past it (millions of small heap objects retained).
const CAP_KB: u64 = 60_000;

/// Shapes whose per-iteration heap MUST be reclaimed. Grows as phases land.
/// Phase 0: only the RC-managed control. Strings/Vec/Map/payloads are added by
/// their phases.
/// What a shape may leave behind at exit, beyond the runtime's own baseline.
struct Allowance {
    /// Live `String`s the leak ledger may report.
    strings: u64,
    /// Live `Vec`s the leak ledger may report.
    vecs: u64,
    /// Live `Map`s the leak ledger may report.
    maps: u64,
    /// Live reference-counted objects at exit.
    nodes: u64,
}

/// The compiled baseline: the runtime keeps one string and one vector.
const BASELINE: Allowance = Allowance {
    strings: 1,
    vecs: 1,
    maps: 0,
    nodes: 0,
};

/// Shapes whose residue is documented rather than reclaimed, with the exact
/// counts the gate holds them to.
fn allowance(name: &str) -> Allowance {
    match name {
        // The first handler: its `Frozen` site, 4000 pages, and their vector
        // and map.
        "servers_that_come_and_go_keep_one_handler" => Allowance {
            strings: 4000,
            vecs: 1,
            maps: 1,
            nodes: 1,
        },
        _ => BASELINE,
    }
}

/// (name, source). N is baked into each source, sized so a leak clears the cap.
const SHAPES: &[(&str, &str)] = &[
    (
        "a_select_arm_frees_each_struct_it_receives",
        r#"
use std::sync

struct Reading { name: String, values: Vec<i64>, a: i64, b: i64, c: i64 }

fn main() {
    let tx, rx = sync::channel_unbounded()
    let idle_tx, idle_rx = sync::channel_unbounded()
    let mut total = 0
    for i in 0..1_000_000 {
        tx.send(Reading { name: "reading", values: #[i], a: i, b: 1, c: 2 })
        select {
            Some(r) = rx.recv() => total += r.values.len() + r.b
            Some(n) = idle_rx.recv() => total += n
        }
        if i % 4 == 0 {
            tx.send(Reading { name: "unread", values: #[i], a: i, b: 1, c: 2 })
            select { _ = rx.recv() => total += 1 }
        }
    }
    idle_tx.send(1)
    println(total)
}
"#,
    ),
    (
        // A development server that rebuilds its site: each handler goes when
        // its server stops.
        "a_reloadable_server_frees_each_handler",
        r#"
use std::http

struct Site { pages: Vec<String>, titles: Map<String, String> }

struct App { site: Frozen<Site> }

impl http::Handler for App {
    fn serve(&self, r: http::Request) -> http::Response {
        http::Response::text(200, f"{self.site.pages.len()} {self.site.titles.get(r.path).unwrap_or("")}")
    }
}

fn app(round: i64) -> App {
    let pages = (0..4000).map(|i| f"page {i} of round {round}, long enough to be a block of its own").collect()
    App { site: Frozen::new(Site { pages, titles: {"/": f"round {round}"} }) }
}

fn once(server: http::Server, round: i64) -> i64 {
    if let Err(e) = server.serve(app(round)) { println(f"{e}") }
    round
}

fn main() {
    let mut answered = 0
    for round in 0..60 {
        let server = http::Server::new().reloadable(true)
        if let Err(e) = server.listen("127.0.0.1:0") { println(f"{e}") }
        let served = spawn(|| once(server, round))
        match http::get(f"http://{server.addr()}/", #[]) {
            Ok(page) => if page.body == f"4000 round {round}" { answered += 1 }
            Err(e) => println(f"{e}")
        }
        server.shutdown(2000)
        let _ = served.join()
    }
    println(answered)
}
"#,
    ),
    (
        // The same without `reloadable`: only the first handler is kept, because
        // pinning stops after the first server stops.
        "servers_that_come_and_go_keep_one_handler",
        r#"
use std::http

struct Site { pages: Vec<String>, titles: Map<String, String> }

struct App { site: Frozen<Site> }

impl http::Handler for App {
    fn serve(&self, r: http::Request) -> http::Response {
        http::Response::text(200, f"{self.site.pages.len()} {self.site.titles.get(r.path).unwrap_or("")}")
    }
}

fn app(round: i64) -> App {
    let pages = (0..4000).map(|i| f"page {i} of round {round}, long enough to be a block of its own").collect()
    App { site: Frozen::new(Site { pages, titles: {"/": f"round {round}"} }) }
}

fn once(server: http::Server, round: i64) -> i64 {
    if let Err(e) = server.serve(app(round)) { println(f"{e}") }
    round
}

fn main() {
    let mut answered = 0
    for round in 0..60 {
        let server = http::Server::new()
        if let Err(e) = server.listen("127.0.0.1:0") { println(f"{e}") }
        let served = spawn(|| once(server, round))
        match http::get(f"http://{server.addr()}/", #[]) {
            Ok(page) => if page.body == f"4000 round {round}" { answered += 1 }
            Err(e) => println(f"{e}")
        }
        server.shutdown(2000)
        let _ = served.join()
    }
    println(answered)
}
"#,
    ),
    (
        // Object literals, and handles `json::get` answers handed to a wrapper.
        "json_objects_and_borrowed_handles",
        r#"
use std::encoding::json

fn entries(schema: json::Value) -> i64 {
    let Some(p) = json::get(schema, "properties") else { return 0 }
    let direct = if let Some(e) = json::entries(p) { e.len() } else { 0 }
    direct + json::get(schema, "properties").and_then(|v| json::entries(v)).unwrap_or(#[]).len()
}

fn main() {
    let schema = json::parse("{\"properties\":{\"a\":{\"type\":\"integer\"},\"b\":[1]}}").unwrap()
    let mut total = 0
    for i in 0..300000 {
        let empty = json::Value::object(#[])
        let doc = json::Value::object(#[
            (f"k{i}", json::Value::object(#[("n", json::Value::Int(i))]))
            ("text", json::Value::String(f"v{i}"))
        ])
        if json::get(empty, "a").is_none() && json::get(doc, "text").is_some() { total += 1 }
        total += entries(schema)
    }
    println(total)
}
"#,
    ),
    (
        // An error struct boxed by `ok_or` / `ok_or_else`, used and unused.
        "option_to_result_with_a_struct_error",
        r#"
struct Bad {
    status: i64
    message: String
}

fn main() {
    let mut total = 0
    for i in 0..400000 {
        let text = if i % 2 == 0 { "4612811918334230528" } else { "x" }
        let eager = text.to_i64().ok_or(Bad { status: i, message: f"bad {i}" })
        let lazy = text.to_i64().ok_or_else(|| Bad { status: i, message: f"late {i}" })
        let kept = #[eager, lazy]
        for r in kept {
            match r {
                Ok(n) => total += n >> 60
                Err(e) => total += e.message.len()
            }
        }
    }
    println(total)
}
"#,
    ),
    (
        // Each `update` answers the map it stored, which the loop drops.
        "mutex_cell_update_in_a_loop",
        r#"
use std::sync

fn fill(cell: sync::MutexCell<Map<i64, String>>, n: i64) -> () {
    for i in 0..n {
        cell.update(|mut m| {
            m[i % 16] = f"v{i}"
            m
        })
    }
}

fn main() {
    let cell: sync::MutexCell<Map<i64, String>> = sync::MutexCell::new({})
    fill(cell, 20000)
    for i in 0..20000 {
        cell.update(|mut m| {
            m[i % 16] = f"w{i}"
            m
        })
    }
    println(f"{cell.get().len()}")
}
"#,
    ),
    (
        // A map a call answers, read and then moved on, in a loop.
        "answered_map_read_then_moved",
        r#"
fn grow(mut m: Map<i64, String>, i: i64) -> Map<i64, String> {
    m[i] = f"n{i}"
    m
}

fn main() {
    let mut total = 0
    for i in 0..20000 {
        let ans = grow({}, i)
        let copy = ans.clone()
        total += copy.len()
        let kept = ans
        total += kept.len()
    }
    println(f"{total}")
}
"#,
    ),
    (
        "map_values_under_struct_and_scalar_keys",
        r#"
struct K { a: i64 }

fn round(i: i64) -> i64 {
    let mut names: Map<K, String> = {}
    let mut opts: Map<K, Option<String>> = {}
    for n in 0..8 {
        names[K { a: n }] = f"name {i} {n}"
        opts[K { a: n }] = if n % 2 == 0 { Some(f"o{n}") } else { None }
    }
    names[K { a: 1 }] = f"again {i}"
    let mut total = 0
    for n in 0..10 {
        if let Some(v) = names.get(K { a: n }) { total += v.byte_len() }
    }
    for (k, v) in names { total += k.a + v.byte_len() }
    for (k, v) in opts { total += k.a + v.map_or(0, |s| s.byte_len()) }
    total += names.values().map(|v| v.byte_len()).sum()
    let mut by_id: Map<i64, String> = {}
    total += by_id.or_insert(1, f"first {i}").byte_len()
    total += by_id.or_insert(1, f"second {i}").byte_len()
    let mut tables: Map<i64, Map<String, i64>> = {}
    tables[1] = {"a": i}
    let old = tables.insert(1, {"a": i + 1})
    total += match old { Some(t) => t.len(), None => 0 }
    total
}

fn main() {
    let mut total = 0
    for i in 0..3000 { total += round(i) }
    println(f"{total}")
}
"#,
    ),
    (
        "compiled_regex_released_with_its_last_share",
        r#"
use std::regex

fn compiles(i: i64) -> i64 {
    let re = regex::new(f"line {i}: [a-z]+ (\\d+)")
    if re.is_ok() { 1 } else { 0 }
}

fn main() {
    let mut total = 0
    for i in 0..4000 { total += compiles(i) }
    println(f"{total}")
}
"#,
    ),
    (
        "closure_captured_map_escapes_through_call",
        r#"
struct Lookup { find: Fn(String) -> i64 }
enum Widget { Coll(Lookup) }

fn wrap(l: Lookup) -> Widget { Widget::Coll(l) }

fn view(i: i64) -> Widget {
    let mut index: Map<String, i64> = Map::new()
    index[f"k{i}"] = i
    let mut seen = Set::new()
    seen.insert(i)
    wrap(Lookup { find: |key: String| index.get(key).unwrap_or(-1) + seen.len() })
}

fn main() {
    let mut total = 0
    for i in 0..20000 {
        match view(i) {
            Widget::Coll(l) => total += (l.find)(f"k{i}"),
        }
    }
    println(f"{total}")
}
"#,
    ),
    (
        "lent_element_to_capturing_callee",
        r#"
struct Icon { rgba: Vec<u8> }
struct Entry { tags: Vec<String>, image: Option<Icon> }

fn tagged(entry: Entry, wanted: Vec<String>) -> bool {
    wanted.iter().any(|w| entry.tags.contains(w))
}

fn main() {
    let entries = #[Entry { tags: #["a"], image: Some(Icon { rgba: #[1u8, 2u8] }) }, Entry { tags: #["b"], image: Some(Icon { rgba: #[3u8] }) }]
    let mut hits = 0
    for round in 0..20000 {
        hits += entries.filter(|e| tagged(e, #["b"])).len()
    }
    println(f"{hits}")
}
"#,
    ),
    (
        "conditional_value_stored_in_element_field",
        r#"
struct Node { items: Vec<String> }
struct Deco { child: W, grow: i64 }
enum W { Empty, Field(Node), Decorated(Deco), Stack(Vec<W>) }
struct Win { key: String, root: W, toasts: Vec<String>, dirty: bool }
struct Sess { windows: Vec<Win>, count: i64 }

fn view(n: i64) -> W {
    W::Decorated(Deco { child: W::Field(Node { items: #[f"item {n}"] }), grow: 1 })
}

impl Sess {
    fn note(&mut self) { self.count += 1 }

    fn rebuild(&mut self, w: i64) {
        let v = view(self.count)
        let toasts = self.windows[w].toasts
        self.windows[w].root = if toasts.is_empty() { v } else { W::Stack(#[v, W::Empty]) }
        self.note()
        self.windows[w].dirty = true
    }
}

fn main() {
    let mut s = Sess { windows: #[Win { key: "main", root: W::Empty, toasts: #[], dirty: false }], count: 0 }
    for i in 0..20000 {
        s.rebuild(0)
    }
    println(f"{s.count}")
}
"#,
    ),
    (
        "closure_one_word_struct_capture",
        r#"
struct Order { order: Vec<i64> }

impl Order {
    fn source_of(&self, i: i64) -> i64 { if i < 0 || i >= self.order.len() { -1 } else { self.order[i] } }
}

struct List { count: i64, row: Fn(i64) -> i64 }

fn view(order: Order) -> List {
    let row = |i: i64| order.source_of(i)
    List { count: order.order.len(), row: row }
}

fn main() {
    let mut total = 0
    for i in 0..20000 {
        let l = view(Order { order: #[i, i + 1, i + 2] })
        let f = l.row
        total += l.count + f(0) + f(2)
    }
    println(f"{total}")
}
"#,
    ),
    (
        "io_memory_streams",
        r#"
use std::io

fn round(i: i64) -> i64 {
    let src = io::string_reader(f"payload {i}")
    let sink = io::buffer_writer()
    let teed = io::tee_reader(io::limit_reader(src, 5), sink)
    let r, w = io::pipe()
    io::write(w, "x")
    io::close_writer(w)
    let all = io::multi_reader(#[teed, r])
    io::drain(all).len() + io::contents(sink).len()
}

fn main() {
    let mut total = 0
    for i in 0..20000 { total += round(i) }
    println(f"{total}")
}
"#,
    ),
    (
        "aggregate_element_streams",
        r#"
struct Entry { name: String, n: i64 }

fn main() {
    let mut total = 0
    for round in 0..2000 {
        let pairs: Vec<(i64, String)> = (0..50).map(|i| (i, f"p{i}")).collect()
        let entries: Vec<Entry> = (0..50).map(|i| Entry { name: f"e{i}", n: i + round }).collect()
        let names: Vec<String> = (0..50).map(|i| f"n{i}").collect()
        for (u, s) in names.iter().enumerate() {
            total += u + s.byte_len()
        }
        for (k, s) in pairs.iter() {
            total += k + s.byte_len()
        }
        for (u, (k, s)) in pairs.iter().enumerate() {
            total += u + k + s.byte_len()
        }
        total += entries.iter().filter(|e| e.n % 2 == 0).count()
        total += entries.iter().map(|e| e.name.byte_len()).sum()
        match entries.iter().find(|e| e.n == round + 7) {
            Some(e) => total += e.name.byte_len()
            None => {}
        }
        let kept: Vec<Entry> = entries.iter().filter(|e| e.n % 3 == 0).collect()
        total += kept.len()
        total += pairs.iter().chain(pairs.iter()).count()
    }
    println(f"{total}")
}
"#,
    ),
    (
        "mut_whole_struct_arguments",
        r#"
struct Label { text: String, hits: i64 }

fn extend(label: &mut Label) {
    label.text = label.text + "+"
    label.hits += 1
}

fn twice(mut label: Label) -> i64 {
    extend(&mut label)
    extend(&mut label)
    label.text.byte_len()
}

fn through_copy(label: Label) -> i64 {
    let mut own = label
    extend(&mut own)
    own.text.byte_len()
}

struct Words { next: String, last: String, done: bool }

impl Iterator for Words {
    type Item = String
    fn next(&mut self) -> Option<String> {
        if self.done { return None }
        let current = self.next
        if current == self.last {
            self.done = true
        } else {
            self.next = current + "a"
        }
        Some(current)
    }
}

fn main() {
    let mut total = 0
    for round in 0..20000 {
        let label = Label { text: f"label-{round}", hits: 0 }
        total += twice(label) + through_copy(label) + label.text.byte_len()
        let words = Words { next: f"{round}", last: f"{round}aaa", done: false }
        total += words.collect::<Vec<String>>().len()
    }
    println(f"{total}")
}
"#,
    ),
    (
        "spawn_shared_read",
        r"
fn rows(n: i64) -> Vec<Vec<f64>> {
    let mut out: Vec<Vec<f64>> = #[]
    for i in 0..n { out.push(#[i as f64; n]) }
    out
}
fn band(m: Vec<Vec<f64>>, lo: i64, hi: i64) -> f64 {
    let mut s = 0.0
    for i in lo..hi { s += m[i][0] }
    s
}
fn fan(m: Vec<Vec<f64>>) -> f64 {
    let mut total = 0.0
    let joined = cohort {
        let mut hs = #[]
        for w in 0..8 {
            let lo = 25 * w
            hs.push(spawn(|| band(m, lo, lo + 25)))
        }
        for h in hs { total += h.join().unwrap_or(0.0) }
    }
    if joined.is_err() { return -1.0 }
    total
}
fn main() {
    let m = rows(200)
    let mut total = 0.0
    for _ in 0..2000 { total += fan(m) }
    println(total)
}
",
    ),
    (
        "vec_of_option_structs",
        r#"
struct Pt { x: i64, label: String }
fn fill(n: i64) -> i64 {
    let mut keep: Vec<Option<Pt>> = #[]
    for i in 0..n { keep.push(Some(Pt { x: i, label: f"label-{i}" })) }
    keep.len()
}
fn main() {
    let mut total = 0
    let mut round = 0
    while round < 2000 {
        total += fill(500)
        round += 1
    }
    println(total)
}
"#,
    ),
    (
        "returned_tuple_option_fields",
        r#"
struct Span { file: u32, start: u32, end: u32 }
struct Node { id: u32, span: Span, label: String }
fn split(i: i64) -> (Vec<i64>, Option<Node>, String) {
    let node = Node { id: 1, span: Span { file: 0, start: 1, end: 2 }, label: f"node-{i}" }
    (#[i], Some(node), f"tail-{i}")
}
fn main() {
    let mut total = 0
    let mut i = 0
    while i < 400000 {
        let xs, node, tail = split(i)
        if let Some(n) = node { total += n.label.len() }
        total += xs.len() + tail.len()
        i += 1
    }
    println(total)
}
"#,
    ),
    (
        "enum_carrier_payloads",
        r#"
struct Pt { x: i64, label: String }
enum Kind {
    Let { name: Pt, init: Option<Pt> },
    Text(Option<String>),
    Mixed(Result<String, i64>),
    Blobby(Result<Pt, String>),
}
fn build(i: i64) -> Vec<Kind> {
    #[
        Kind::Let { name: Pt { x: i, label: f"n{i}" }, init: Some(Pt { x: i, label: f"i{i}" }) },
        Kind::Text(Some(f"t{i}")),
        Kind::Mixed(Ok(f"m{i}")),
        Kind::Blobby(Err(f"e{i}")),
    ]
}
fn weigh(k: Kind) -> i64 {
    match k {
        Kind::Let { name, init } => match init { Some(p) => name.x + p.label.len(), None => 0 },
        Kind::Text(t) => t.unwrap_or("").len(),
        Kind::Mixed(r) => match r { Ok(s) => s.len(), Err(n) => n },
        Kind::Blobby(r) => match r { Ok(p) => p.x, Err(e) => e.len() },
    }
}
fn main() {
    let mut total = 0
    let mut i = 0
    while i < 200000 {
        for k in build(i) { total += weigh(k) }
        i += 1
    }
    println(total)
}
"#,
    ),
    (
        "carrier_field_unwrap_or",
        r#"
struct S { n: i64, t: Option<String> }
enum K { Text(Option<String>), Count(i64) }
fn weigh(s: S) -> i64 {
    let t = s.t
    t.unwrap_or("").len()
}
fn weigh_kind(k: K) -> i64 {
    match k {
        K::Text(t) => t.unwrap_or("").len(),
        K::Count(n) => n,
    }
}
fn main() {
    let mut total = 0
    let mut i = 0
    while i < 200000 {
        for s in #[S { n: i, t: Some(f"t{i}") }] { total += weigh(s) }
        for k in #[K::Text(Some(f"k{i}")), K::Count(i)] { total += weigh_kind(k) }
        i += 1
    }
    println(total)
}
"#,
    ),
    (
        "enum_tree_control",
        r#"
enum Tree { Node(i64, Tree, Tree), Leaf }
fn build(d: i64) -> Tree {
    if d == 0 { Tree::Leaf } else { Tree::Node(d, build(d - 1), build(d - 1)) }
}
fn count(t: Tree) -> i64 {
    match t { Tree::Node(v, l, r) => v + count(l) + count(r), Tree::Leaf => 0 }
}
fn main() {
    let mut total: i64 = 0
    let mut i: i64 = 0
    while i < 200000 {
        let t = build(12)
        total += count(t)
        i += 1
    }
    println("{}", total)
}
"#,
    ),
    (
        // Shared subtrees decrement to a non-zero count on every release, the
        // case a cycle collector buffers; an expression tree cannot form a
        // cycle, so its nodes are never buffered and the tree frees by count.
        "acyclic_tree_shared_subtrees",
        r#"
enum Expr { Num(i64), Add(Expr, Expr), Mul(Expr, Expr) }
fn grow(base: Expr, d: i64) -> Expr {
    if d == 0 { base } else { Expr::Add(grow(base, d - 1), Expr::Mul(base, Expr::Num(d))) }
}
fn eval(e: Expr) -> i64 {
    match e {
        Expr::Num(n) => n,
        Expr::Add(a, b) => eval(a) + eval(b),
        Expr::Mul(a, b) => eval(a) * eval(b),
    }
}
fn main() {
    let mut total: i64 = 0
    let mut i: i64 = 0
    while i < 200000 {
        let shared = Expr::Add(Expr::Num(i), Expr::Num(2))
        total +%= eval(grow(shared, 6))
        i += 1
    }
    println("{}", total)
}
"#,
    ),
    (
        // A recursive struct can close a cycle, so its nodes stay cycle
        // candidates and the collector still reclaims each round's pair.
        "struct_cycle_still_collected",
        r#"
use std::runtime
struct Node { id: i64, next: Option<Node> }
fn main() {
    let mut total: i64 = 0
    let mut round: i64 = 0
    while round < 200000 {
        let mut a = Node { id: round, next: None }
        let mut b = Node { id: round * 3, next: None }
        b.next = Some(a)
        a.next = Some(b)
        total += a.id
        if round % 1000 == 0 { runtime::collect_cycles() }
        round += 1
    }
    runtime::collect_cycles()
    println("{}", total)
}
"#,
    ),
    (
        "transient_string",
        r#"
fn main() {
    let mut total: i64 = 0
    let mut i: i64 = 0
    while i < 4000000 {
        let s = format("value-{}", i)
        total += s.len()
        i += 1
    }
    println("{}", total)
}
"#,
    ),
    (
        "returned_string",
        r#"
fn make(i: i64) -> String { format("value-{}", i) }
fn main() {
    let mut total: i64 = 0
    let mut i: i64 = 0
    while i < 4000000 {
        let s = make(i)
        total += s.len()
        i += 1
    }
    println("{}", total)
}
"#,
    ),
    (
        "string_in_struct",
        r#"
struct Holder { s: String }
fn main() {
    let mut total: i64 = 0
    let mut i: i64 = 0
    while i < 4000000 {
        let h = Holder { s: format("value-{}", i) }
        total += h.s.len()
        i += 1
    }
    println("{}", total)
}
"#,
    ),
    (
        "string_in_enum",
        r#"
enum E { S(String), N }
fn main() {
    let mut total: i64 = 0
    let mut i: i64 = 0
    while i < 4000000 {
        let e = E::S(format("value-{}", i))
        match e { E::S(s) => total += s.len(), E::N => {} }
        i += 1
    }
    println("{}", total)
}
"#,
    ),
    (
        "string_in_option",
        r#"
fn main() {
    let mut total: i64 = 0
    let mut i: i64 = 0
    while i < 4000000 {
        let o: Option<String> = Some(format("value-{}", i))
        match o { Some(s) => total += s.len(), None => {} }
        i += 1
    }
    println("{}", total)
}
"#,
    ),
    (
        "string_in_vec",
        r#"
fn main() {
    let mut total: i64 = 0
    let mut i: i64 = 0
    while i < 1500000 {
        let mut v: Vec<String> = Vec::from([])
        v.push(format("key-{}", i))
        v.push(format("val-{}", i))
        total += v[0].len() + v[1].len()
        i += 1
    }
    println("{}", total)
}
"#,
    ),
    (
        "nested_vec_string",
        r#"
fn main() {
    let mut total: i64 = 0
    let mut i: i64 = 0
    while i < 1000000 {
        let mut outer: Vec<Vec<String>> = Vec::from([])
        let mut inner: Vec<String> = Vec::from([])
        inner.push(format("value-{}", i))
        outer.push(inner)
        total += outer[0][0].len()
        i += 1
    }
    println("{}", total)
}
"#,
    ),
    (
        // 0.18.1: a `String` nested inside a by-value sub-struct was never
        // released when the outer struct died (the per-field RC teardown
        // walked only the outer struct's direct fields), so RSS grew with N.
        // The teardown now recurses into by-value sub-structs, with matching
        // recursive retains at every sub-aggregate copy / extract / `..base`
        // site so the nested share is freed exactly once.
        "string_in_nested_struct",
        r#"
struct Inner { name: String, tag: String }
struct Outer { inner: Inner, id: i64 }
fn make(i: i64) -> i64 {
    let o = Outer { inner: Inner { name: format("n-{}", i), tag: format("t-{}", i) }, id: i }
    o.id
}
fn main() {
    let mut total: i64 = 0
    let mut i: i64 = 0
    while i < 3000000 {
        total += make(i)
        i += 1
    }
    println("{}", total)
}
"#,
    ),
    (
        // A container field takes a table of its own from the answer a call
        // hands the struct literal, so the frame that built that answer keeps
        // its release: without it every table a loop ever built stayed live.
        "map_in_struct_in_vec",
        r#"
struct Holder { m: Map<i64, i64> }
fn main() {
    let mut total: i64 = 0
    let mut i: i64 = 0
    while i < 400000 {
        let v = #[Holder { m: {1: 1} }]
        total += v[0].m.len()
        i += 1
    }
    println("{}", total)
}
"#,
    ),
    (
        "set_in_struct_in_vec",
        r#"
struct Holder { s: Set<i64> }
fn main() {
    let mut total: i64 = 0
    let mut i: i64 = 0
    while i < 400000 {
        let v = #[Holder { s: #{1, 2, 3} }]
        let w = v.clone()
        total += v[0].s.len() + w[0].s.len()
        i += 1
    }
    println("{}", total)
}
"#,
    ),
    (
        "weak_in_vec",
        r#"
enum Node { Leaf(i64), Pair(Node, Node) }
fn fan(k: i64) -> i64 {
    let n = Node::Leaf(k)
    let mut ws = #[]
    ws.push(n.downgrade())
    ws.push(n.downgrade())
    ws.len()
}
fn main() {
    let mut total: i64 = 0
    let mut i: i64 = 0
    while i < 400000 {
        total += fan(i)
        i += 1
    }
    println("{}", total)
}
"#,
    ),
    (
        "weak_fanout_past_the_header",
        r#"
enum Node { Leaf(i64), Pair(Node, Node) }
fn fan(k: i64) -> i64 {
    let n = Node::Leaf(k)
    let mut ws = #[]
    for _ in 0..300 { ws.push(n.downgrade()) }
    ws.len()
}
fn main() {
    let mut total: i64 = 0
    let mut i: i64 = 0
    while i < 2000 {
        total += fan(i)
        i += 1
    }
    println("{}", total)
}
"#,
    ),
    (
        "weak_in_map_and_option",
        r#"
enum Node { Leaf(i64), Pair(Node, Node) }
struct Holder { w: Weak<Node>, tag: i64 }
fn fan(k: i64) -> i64 {
    let n = Node::Leaf(k)
    let mut m = Map::new()
    m[k] = n.downgrade()
    let mut hm = Map::new()
    hm[k] = Holder { w: n.downgrade(), tag: k }
    let o = Some(n.downgrade())
    let mut hs = #[Holder { w: n.downgrade(), tag: k }]
    hs.push(Holder { w: n.downgrade(), tag: k })
    if o.is_some() { m.len() + hm.len() + hs.len() } else { 0 }
}
fn main() {
    let mut total: i64 = 0
    let mut i: i64 = 0
    while i < 200000 {
        total += fan(i)
        i += 1
    }
    println("{}", total)
}
"#,
    ),
    (
        "lent_carrier_payloads",
        r#"
use std::errors
fn mk(n: i64) -> Vec<u8> {
    let mut v: Vec<u8> = Vec::from([])
    for i in 0..n { v.push(i as u8) }
    v
}
fn q(r: Result<Vec<u8>, errors::Error>) -> Result<i64, errors::Error> {
    let v = r?
    Ok(v.len())
}
fn keep(r: Result<Vec<u8>, errors::Error>) -> Vec<u8> {
    match r {
        Ok(v) => v,
        Err(_) => Vec::from([]),
    }
}
fn main() {
    let mut total: i64 = 0
    let mut i: i64 = 0
    while i < 300000 {
        match q(Ok(mk(8))) { Ok(n) => total += n, Err(_) => {} }
        total += keep(Ok(mk(4))).len()
        i += 1
    }
    println("{}", total)
}
"#,
    ),
    (
        "returned_tables",
        r#"
fn pass_map(m: Map<i64, i64>) -> Map<i64, i64> { m }
fn pass_set(s: Set<i64>) -> Set<i64> { s }
fn pass_deque(d: Deque<i64>) -> Deque<i64> { d }
fn pass_heap(h: MinHeap<i64>) -> MinHeap<i64> { h }
fn pick(m: Map<i64, i64>, fresh: bool) -> Map<i64, i64> {
    if fresh { {1: 1} } else { m }
}
fn main() {
    let m = {1: 10, 2: 20}
    let s = #{1, 2, 3}
    let mut d = Deque::new()
    d.push_back(1)
    let h = MinHeap::from([5, 3, 9])
    let mut total: i64 = 0
    let mut i: i64 = 0
    while i < 100000 {
        let a = pass_map(m)
        let b = pass_set(s)
        let c = pass_deque(d)
        let e = pass_heap(h)
        let p = pick(m, i % 2 == 0)
        let lit = {1: (2, "x")}
        total += a.len() + b.len() + c.len() + e.len() + p.len() + lit.len()
        i += 1
    }
    println("{}", total)
}
"#,
    ),
    (
        "borrowed_tables",
        r#"
struct State { s: Set<i64>, d: Deque<i64> }
impl State {
    fn set(&self) -> Set<i64> { self.s }
}
fn first(v: Vec<Set<i64>>) -> Set<i64> { v[0] }
fn value_of(m: Map<i64, Set<i64>>) -> Set<i64> { m[1] }
fn unwrap_deque(o: Option<Deque<i64>>) -> Deque<i64> {
    match o {
        Some(d) => d,
        None => Deque::new(),
    }
}
fn local_field() -> Set<i64> {
    let st = State { s: #{1}, d: Deque::new() }
    st.s
}
fn main() {
    let st = State { s: #{1, 2}, d: Deque::new() }
    let vs = #[#{7}]
    let ms = {1: #{3}}
    let od = Some(st.d)
    let mut total: i64 = 0
    let mut i: i64 = 0
    while i < 100000 {
        let a = st.set()
        let b = first(vs)
        let c = value_of(ms)
        let d = unwrap_deque(od)
        let e = local_field()
        let read = || st.s
        let f = read()
        let mut held = Vec::new()
        held.push(Some(#{i}))
        total += a.len() + b.len() + c.len() + d.len() + e.len() + f.len() + held.len()
        i += 1
    }
    println("{}", total)
}
"#,
    ),
    (
        "arena_held_handles",
        r"
enum Holder { Has(Map<i64, i64>), Nothing }
fn main() {
    let mut t = 0
    for i in 0..2000 {
        arena {
            let mut m: Map<i64, i64> = Map::new()
            m.insert(i, i)
            let v = #[m]
            let mut s = Set::new()
            s.insert(i)
            let sets = #[s]
            let mut q: Deque<i64> = Deque::new()
            q.push_back(i)
            let qs = #[q]
            let mut m2: Map<i64, i64> = Map::new()
            m2.insert(i, i + 1)
            let h = Holder::Has(m2)
            let held = match h { Holder::Has(x) => x.len(), Holder::Nothing => 0 }
            t += v.len() + sets.len() + qs.len() + held
        }
    }
    println(t)
}
",
    ),
    (
        "auto_region_map_containers",
        r#"
enum Box2 { Has(Map<i64, i64>), Empty }
fn size(b: Box2) -> i64 {
    match b { Box2::Has(m) => m.len(), Box2::Empty => 0 }
}
fn main() {
    let mut t = 0
    for i in 0..2000 {
        let mut m: Map<i64, i64> = Map::new()
        m.insert(i, i)
        t += size(Box2::Has(m))
    }
    for i in 0..2000 {
        let mut v: Vec<Map<i64, i64>> = Vec::new()
        v.push(Map::new())
        let label = f"{i}"
        t += v.len() + label.len()
    }
    println(t)
}
"#,
    ),
    (
        "arena_held_json_and_iterators",
        r#"
use std::encoding::json
fn main() {
    let mut t = 0
    for i in 0..400000 {
        arena {
            let doc = json::parse(f"{{\"a\": {i}}}").unwrap()
            let docs = #[doc]
            let xs = #[1, 2, 3]
            let it = xs.iter().map(|x| x + i)
            let its = #[it]
            t += docs.len() + its.len()
        }
    }
    println(t)
}
"#,
    ),
    (
        "caught_panic_frames",
        r#"
fn work(fail: bool) -> i64 {
    let s = "x".repeat(10000)
    let xs = #[s, s]
    if fail { panic("boom {}", xs.len()) }
    xs.len()
}
fn main() {
    let mut errors = 0
    for i in 0..40 {
        let h = spawn(|| work(true))
        match h.join() {
            Ok(_) => {}
            Err(_) => { errors += 1 }
        }
    }
    println("{}", errors)
}
"#,
    ),
    (
        "variant_option_struct_layout",
        r#"
struct Ty { id: i64, name: String }
enum Stmt { Let { name: String, ty: Option<Ty>, n: i64 }, Empty }
fn empty_let(n: i64) -> Stmt { Stmt::Let { name: "e", ty: None, n: n } }
fn typed_let(n: i64) -> Stmt {
    let ty = Some(Ty { id: n, name: "t" + n.to_string() })
    Stmt::Let { name: "l", ty: ty, n: n }
}
fn weigh(s: Stmt) -> i64 {
    match s {
        Stmt::Let { ty, n, .. } => match ty { Some(t) => t.id + n, None => n },
        Stmt::Empty => 0,
    }
}
fn main() {
    let mut total = 0
    for i in 0..200000 {
        total += weigh(empty_let(i)) + weigh(typed_let(i))
    }
    println(total)
}
"#,
    ),
    (
        "option_string_field_through_mut",
        r#"
struct P { pos: i64, current: Option<String> }
fn work(p: &mut P, name: String) {
    let outer = p.current
    p.current = Some(name)
    p.pos += 1
    p.current = outer
}
fn main() {
    let mut p = P { pos: 0, current: None }
    for i in 0..200000 {
        work(&mut p, "trait" + i.to_string())
    }
    println(p.pos)
}
"#,
    ),
    (
        "argument_copy_in_loop",
        r#"
struct Seg { name: String, generics: Vec<i64> }
struct PathExpr { segments: Vec<Seg> }
struct Attribute { path: PathExpr, tokens: Option<String> }
fn attr_is_named(a: Attribute, name: String) -> bool {
    a.path.segments.len() == 1 && a.path.segments[0].name == name
}
fn has_word(attrs: Vec<Attribute>, name: String) -> bool {
    for a in attrs {
        if attr_is_named(a, name) { return true }
    }
    false
}
fn main() {
    let mut hits = 0
    for i in 0..100000 {
        let a = Attribute { path: PathExpr { segments: #[Seg { name: "n" + i.to_string(), generics: #[] }] }, tokens: None }
        let b = Attribute { path: PathExpr { segments: #[Seg { name: "test", generics: #[] }] }, tokens: None }
        if has_word(#[a, b], "nope") { hits += 1 }
    }
    println(hits)
}
"#,
    ),
    (
        "mut_payload_copy_on_write",
        r#"
enum Node { List(Vec<i64>), Name(String), Pair(Node, Node) }
fn grow(n: &mut Node) {
    match n {
        Node::List(v) => v.push(1),
        Node::Name(s) => s.push_str("!"),
        Node::Pair(a, b) => {
            grow(a)
            grow(b)
        }
    }
}
fn size(n: Node) -> i64 {
    match n {
        Node::List(v) => v.len(),
        Node::Name(s) => s.len(),
        Node::Pair(a, b) => size(a) + size(b),
    }
}
fn main() {
    let mut total = 0
    for i in 0..100000 {
        let mut n = Node::Pair(Node::List(#[i]), Node::Name("x" + i.to_string()))
        let kept = n
        grow(&mut n)
        total += size(n) - size(kept)
    }
    println(total)
}
"#,
    ),
    (
        "fixed_array_of_blob_carriers",
        r"
fn fill(base: i64) -> i64 {
    let mut xs: [Option<(i64, i64)>; 8] = [None; 8]
    let mut i = 0
    while i < 8 {
        xs[i] = Some((base + i, base))
        i += 1
    }
    let mut total = 0
    for k in 0..8 {
        match xs[k] {
            Some((a, b)) => total += a - b
            None => total += 1000
        }
    }
    total
}
fn main() {
    let mut total = 0
    for r in 0..40000 { total += fill(r) }
    println(total)
}
",
    ),
    (
        "vec_of_blob_carriers_read_by_index",
        r"
fn fill(base: i64) -> i64 {
    let mut xs: Vec<Option<(i64, i64)>> = #[None; 8]
    let mut i = 0
    while i < 8 {
        xs[i] = Some((base + i, base))
        i += 1
    }
    let mut total = 0
    for k in 0..8 {
        match xs[k] {
            Some((a, b)) => total += a - b
            None => total += 1000
        }
    }
    total
}
fn main() {
    let mut total = 0
    for r in 0..40000 { total += fill(r) }
    println(total)
}
",
    ),
    (
        "regioned_loop_boxes_packed_struct",
        r#"
struct Span { start: u32, end: u32 }
struct Expr { id: u32, span: Span, kind: Kind }
enum Kind { Lit(String), Bin { lhs: Expr, rhs: Expr } }
fn mk(id: u32, kind: Kind) -> Expr {
    Expr { id: id, span: Span { start: id, end: id + 1 }, kind: kind }
}
fn condition(n: i64) -> (Vec<i64>, Option<Expr>) {
    let e = mk(1, Kind::Bin { lhs: mk(2, Kind::Lit("i")), rhs: mk(3, Kind::Lit("n")) })
    if n % 2 == 0 {
        return (#[n], None)
    }
    (#[], Some(e))
}
fn main() {
    let mut total = 0
    for n in 0..60000 {
        let rest, cond = condition(n)
        match cond {
            Some(e) => total += e.id as i64
            None => total += rest.len()
        }
    }
    println(total)
}
"#,
    ),
    (
        "arena_node_holds_outside_values",
        r#"
enum Tree {
    Leaf(String),
    Items(Vec<i64>),
    Node(Tree, Tree),
}
fn size(t: Tree) -> i64 {
    match t {
        Tree::Leaf(s) => s.len(),
        Tree::Items(v) => v.len(),
        Tree::Node(a, b) => size(a) + size(b),
    }
}
fn wrap(t: Tree, s: String, v: Vec<i64>) -> i64 {
    let mut total = 0
    arena {
        let n = Tree::Node(t, Tree::Node(Tree::Leaf(s), Tree::Items(v)))
        total = size(n)
    }
    total
}
fn main() {
    let mut s = String::new()
    s += "outside"
    let leaf = Tree::Leaf(s)
    let mut t = String::new()
    t += "str"
    let v = #[1, 2, 3]
    let mut k = 0
    for i in 0..100000 { k += wrap(leaf, t, v) }
    println(k)
}
"#,
    ),
    (
        "option_and_then_lends_its_payload",
        r#"
fn pick(m: Map<String, String>, i: i64) -> i64 {
    let found = m.get("k").and_then(|h| if i % 2 == 0 { Some(h) } else { None })
    found.unwrap_or("").len()
}
fn main() {
    let mut m = Map::new()
    let mut v = String::new()
    v += "a lookup payload long enough to count"
    m["k"] = v
    let mut total = 0
    for i in 0..200000 { total += pick(m, i) }
    println(total)
}
"#,
    ),
    (
        "owner_answered_at_two_returns_leaves_by_question",
        r#"
use std::errors

fn fails(bad: bool) -> Result<i64, errors::Error> {
    if bad { Err(errors::new("no")) } else { Ok(7) }
}

fn collect(skip: bool, bad: bool) -> Result<Vec<String>, errors::Error> {
    let mut out = #[f"first {skip}"]
    if skip {
        return Ok(out)
    }
    let n = fails(bad)?
    out.push(f"pushed {n}")
    Ok(out)
}

fn index(skip: bool, bad: bool) -> Result<Map<String, i64>, errors::Error> {
    let mut out = Map::new()
    out["start"] = 1
    if skip {
        return Ok(out)
    }
    let n = fails(bad)?
    out["n"] = n
    Ok(out)
}

fn main() {
    let mut total = 0
    for i in 0..20000 {
        let skip = i % 3 == 0
        let bad = i % 3 == 1
        if let Ok(v) = collect(skip, bad) { total += v.len() }
        if let Ok(m) = index(skip, bad) { total += m.len() }
    }
    println(total)
}
"#,
    ),
    (
        "option_sent_on_channel_and_map_value",
        r#"
use std::sync::channel

fn main() {
    let mut total = 0
    for i in 0..20000 {
        let tx, rx = channel()
        spawn(|| {
            tx.send(Some(#[i, i]))
            tx.close()
        })
        while let Some(v) = rx.recv() {
            if let Some(xs) = v { total += xs.len() }
        }
        let mut m: Map<i64, Option<String>> = Map::new()
        m[i] = Some(f"v{i}")
        m[i] = Some(f"w{i}")
        if let Some(Some(s)) = m.get(i) { total += s.len() }
    }
    println(total)
}
"#,
    ),
    (
        "enum_field_holding_a_struct_option_overwritten",
        r#"
struct Doc { id: i64 }
struct Preview {
    path: String
    document: Option<Doc>
}
enum Content {
    Plain(i64)
    Preview(Preview)
}
struct Tab {
    key: String
    content: Content
}

fn retitle(t: &mut Tab, round: i64) {
    t.content = Content::Preview(Preview { path: f"third {round}", document: Some(Doc { id: 3 }) })
}

fn main() {
    let mut total = 0
    let mut tabs: Vec<Tab> = #[]
    for round in 0..20000 {
        tabs.push(Tab { key: "t", content: Content::Preview(Preview { path: "first", document: Some(Doc { id: 1 }) }) })
        tabs[0].content = Content::Preview(Preview { path: f"second {round}", document: Some(Doc { id: 2 }) })
        retitle(&mut tabs[0], round)
        if let Some(t) = tabs.pop() {
            if let Content::Preview(p) = t.content {
                if let Some(d) = p.document { total += d.id }
            }
        }
        let mut own = Tab { key: "o", content: Content::Plain(0) }
        own.content = Content::Preview(Preview { path: f"own {round}", document: Some(Doc { id: round }) })
        own.content = Content::Preview(Preview { path: "again", document: Some(Doc { id: 4 }) })
        if let Content::Preview(p) = own.content {
            if let Some(d) = p.document { total += d.id }
        }
        own.content = Content::Plain(1)
    }
    println(total)
}
"#,
    ),
    (
        "option_popped_rebound_and_array_slot",
        r#"
fn main() {
    let mut total = 0
    for i in 0..20000 {
        let mut xs: Vec<Option<Vec<i64>>> = #[Some(#[i]), Some(#[i, i])]
        let mut last = xs.pop()
        if let Some(Some(v)) = last { total += v.len() }
        last = Some(Some(#[1, 2, 3]))
        if let Some(Some(v)) = last { total += v.len() }
        let mut arr: [Option<String>; 2] = [Some(f"a{i}"), None]
        arr[0] = Some(f"b{i}")
        arr[1] = Some(f"c{i}")
        total += xs.len()
    }
    println(total)
}
"#,
    ),
    (
        "map_entry_field_write_and_heap_push",
        r#"
struct Rec { name: String, n: i64 }

fn main() {
    let mut total = 0
    for i in 0..20000 {
        let mut m: Map<String, Rec> = Map::new()
        m["a"] = Rec { name: f"x{i}", n: 0 }
        m["a"].name = f"y{i}"
        let mut hs: Map<i64, MinHeap<i64>> = Map::new()
        hs[0] = MinHeap::new()
        hs[0].push(i)
        hs[0].push(i + 1)
        total += hs[0].len() + m["a"].name.len()
    }
    println(total)
}
"#,
    ),
    (
        "swapped_sets_deques_heaps",
        r"
fn main() {
    let mut total = 0
    for i in 0..20000 {
        let mut a = #{i}
        let mut b = #{i, i + 1}
        a, b = b, a
        let mut d = Deque::new()
        d.push_back(i)
        let mut e = Deque::new()
        e.push_back(i)
        e.push_back(i)
        d, e = e, d
        let mut h = MaxHeap::from([i])
        let mut k = MaxHeap::from([i, i])
        h, k = k, h
        total += a.len() + d.len() + h.len() + b.len() + e.len() + k.len()
    }
    println(total)
}
",
    ),
    (
        "option_replaced_through_mut_and_element",
        r#"
struct S { name: String }

fn reset(slot: &mut Option<Vec<i64>>, i: i64) { *slot = Some(#[i, i]) }

fn rename(mut s: Option<S>, i: i64) -> i64 {
    s = Some(S { name: f"n{i}" })
    match s {
        Some(v) => v.name.len(),
        None => 0,
    }
}

fn main() {
    let mut total = 0
    for i in 0..20000 {
        let mut v: Vec<Option<String>> = #[Some(f"s{i}")]
        v[0] = Some(f"t{i}")
        let mut o = Some(#[1])
        reset(&mut o, i)
        if let Some(xs) = o { total += xs.len() }
        total += rename(Some(S { name: f"o{i}" }), i) + v.len()
    }
    println(total)
}
"#,
    ),
    (
        "projected_tables_and_captured_option",
        r#"
struct Bag { tags: Set<i64> }

fn main() {
    let mut total = 0
    for i in 0..20000 {
        let bags = #[Bag { tags: #{i} }, Bag { tags: #{i, 2} }]
        let sets = bags.map(|b| b.tags)
        let opt = Some(f"c{i}")
        let f = || opt.unwrap_or("").len()
        total += f() + sets.len()
    }
    println(total)
}
"#,
    ),
    (
        "option_child_of_a_recursive_enum",
        r#"
struct Pt { x: i64, label: String }

enum Kind {
    Let { name: Pt, init: Option<Pt> }
    Child(Option<Kind>)
}

fn make_let(name: Pt, init: Pt) -> Kind { Kind::Let { name: name, init: Some(init) } }

fn make_child(k: Kind) -> Kind { Kind::Child(Some(k)) }

fn depth(k: Kind) -> i64 {
    match k {
        Kind::Let { name, init } => match init {
            Some(pt) => pt.x + name.label.len()
            None => 0
        }
        Kind::Child(c) => match c {
            Some(inner) => 1 + depth(inner)
            None => 0
        }
    }
}

fn main() {
    let mut total = 0
    for i in 0..20000 {
        let k = make_child(make_let(Pt { x: i, label: f"n{i}" }, Pt { x: 1, label: f"i{i}" }))
        total += depth(k) + depth(k)
    }
    println(total)
}
"#,
    ),
    (
        "rebound_string_parameter",
        r#"
fn callee(mut x: String) -> String {
    x += "z"
    f"{x}"
}
fn main() {
    let mut keep: Vec<String> = #[]
    for i in 0..20000 {
        let a = f"abc{i}"
        keep.push(callee(a))
        keep.push(a)
    }
    println(f"{keep[0]} {keep[1]} {keep.len()}")
}
"#,
    ),
    (
        "enumerated_vector_rows",
        r"
fn form(i: i64) -> i64 {
    let rows: Vec<Vec<i64>> = #[#[i], #[i, i], #[]]
    let mut t = 0
    for (j, row) in rows.iter().enumerate() { t += j + row.len() }
    t
}

fn main() {
    let mut total = 0
    for i in 0..20000 { total += form(i) }
    println(total)
}
",
    ),
    (
        // A literal takes a share of each mapped vector whose elements the
        // runtime tags after the call; the frame gives its own share back.
        "mapped_string_and_map_vectors_in_a_struct_literal",
        r#"
struct Column { name: String, oid: i64 }
struct Answer { columns: Vec<Column>, count: i64 }
struct Rows { names: Vec<String>, tables: Vec<Map<String, i64>> }

fn answer(i: i64) -> Result<Answer, String> {
    Ok(Answer { columns: #[Column { name: f"c{i}", oid: i }, Column { name: "n", oid: 20 }], count: 1 })
}

fn rows(i: i64) -> Result<Rows, String> {
    let a = answer(i)?
    Ok(Rows { names: a.columns.map(|c| c.name), tables: a.columns.map(|c| {"oid": c.oid}) })
}

fn main() {
    let mut total = 0
    for i in 0..200000 { total += rows(i).map(|r| r.names.len() + r.tables.len()).unwrap_or(0) }
    println(total)
}
"#,
    ),
    (
        // A `Result` whose `Err` arm is a struct kept in a counted copy holds
        // its counted `Ok` payload too, and gives it back with the carrier.
        "counted_ok_beside_struct_err",
        r#"
struct Failure { status: i64, message: String }
enum Node { Leaf(String), Pair(Node, Node) }

fn text(i: i64) -> Result<String, Failure> { Ok(f"t{i}") }
fn items(i: i64) -> Result<Vec<String>, Failure> { Ok(#[f"v{i}"]) }
fn node(i: i64) -> Result<Node, Failure> { Ok(Node::Leaf(f"n{i}")) }
fn chained(i: i64) -> Result<String, Failure> { let t = text(i)?; Ok(t + "!") }

fn main() {
    let mut total = 0
    for i in 0..100000 {
        total += text(i).map(|t| t.len()).unwrap_or(0)
        total += items(i).map(|v| v.len()).unwrap_or(0)
        total += node(i).map(|n| match n { Node::Leaf(s) => s.len()
            Node::Pair(_, _) => 0 }).unwrap_or(0)
        total += match chained(i) { Ok(t) => t.len()
            Err(e) => e.status }
    }
    println(total)
}
"#,
    ),
    (
        "propagated_error_through_option_answer",
        r#"
use std::errors

fn text(at: i64) -> Result<Option<String>, errors::Error> {
    if at % 2 == 0 { return Err(errors::new(f"ends at byte {at}")) }
    Ok(Some(f"v{at}"))
}

fn next(at: i64) -> Result<Option<i64>, errors::Error> {
    let Some(t) = text(at)? else { return Ok(None) }
    Ok(Some(t.len()))
}

fn main() {
    let mut failed = 0
    for i in 0..200000 {
        if next(i).is_err() { failed += 1 }
    }
    println(failed)
}
"#,
    ),
    (
        "http_client_responses",
        r#"
use std::{http, httptest}

fn main() {
    let url = httptest::server(200, "pong")
    let mut total = 0
    for _ in 0..1500 {
        match http::get(url, Vec::from([])) {
            Ok(resp) => total += resp.body.len()
            Err(_) => {}
        }
        let _ = http::get(url, Vec::from([]))
        let tagged = http::Response::text(200, "x").with_header("x-a", "1")
        total += tagged.status
    }
    println(total)
}
"#,
    ),
    (
        "http_middleware_rebuilt_bodies",
        r#"
use std::{http, http::middleware, httptest}

struct Site { }

impl http::Handler for Site {
    fn serve(&self, r: http::Request) -> http::Response {
        http::Response::text(200, f"page {r.path}")
    }
}

fn main() {
    let mut total = 0
    for _ in 0..3000 {
        match httptest::record(middleware::request_id(middleware::etag(Site { })), "GET", "/x", "") {
            Ok(resp) => total += resp.body.len()
            Err(_) => {}
        }
    }
    println(total)
}
"#,
    ),
    (
        // Rows built from elements a closure only reads, and a context lent
        // to a view: the callee counts what it keeps and nothing else.
        "rows_and_contexts_built_from_lent_parameters",
        r#"
struct Item { name: String, tags: Vec<String>, n: i64 }
struct Row { name: String, tags: Vec<String>, total: i64 }
struct Site { name: String, n: i64 }
struct Ctx { site: Frozen<Site>, params: Vec<(String, String)>, state: Option<String> }
struct Handler { site: Frozen<Site> }

impl Handler {
    fn answer(&self, view: Fn(i64, Ctx) -> Result<i64, String>, r: i64, params: Vec<(String, String)>, st: Option<String>) -> i64 {
        match view(r, Ctx { site: self.site, params, state: st }) {
            Ok(v) => v
            Err(e) => -e.len()
        }
    }
}

fn make(n: i64) -> Item { Item { name: f"item-{n}", tags: #[f"a{n}", f"b{n}"], n } }

fn rows(items: Vec<Item>, m: i64) -> Vec<Row> {
    items.iter().map(|it| Row { name: it.name, tags: it.tags, total: it.n * m }).collect()
}

fn first(r: i64, ctx: Ctx) -> Result<i64, String> {
    if r % 7 == 0 { return Err(f"refused at {ctx.site.name}") }
    Ok(r + ctx.site.n + ctx.params.len() + ctx.state.unwrap_or("").len())
}

fn kept(r: i64, mut ctx: Ctx) -> Result<i64, String> {
    ctx.params.push(("k", f"{r}"))
    Ok(ctx.params.len() + r)
}

fn main() {
    let base = #[make(1), make(2), make(3)]
    let h = Handler { site: Frozen::new(Site { name: "site", n: 5 }) }
    let mut total = 0
    for round in 0..20000 {
        let made = rows(base, round)
        total += made[round % 3].total + made[0].tags.len()
        total += h.answer(first, round, #[("a", f"{round}")], Some(f"st{round}"))
        total += h.answer(kept, round, #[("b", f"{round}")], None)
    }
    println(total)
}
"#,
    ),
    (
        // A `json::Value` handed to a function that answers one, and a
        // document rebuilt level by level: the caller frees the value it
        // passed, and each rebuilt level goes with its request.
        "json_values_passed_to_functions_that_answer_one",
        r#"
use std::encoding::json

fn reordered(v: json::Value, k: i64) -> json::Value {
    if let Some(items) = json::as_array(v) {
        let n = items.len()
        if n == 0 { return v }
        let turn = k % n
        return json::Value::Array((0..n).map(|at| reordered(items[n - 1 - (at + n - turn) % n], k)).collect())
    }
    if let Some(members) = json::entries(v) {
        return json::Value::object(members.map(|(key, value)| (key, reordered(value, k))))
    }
    v
}

fn same(v: json::Value, k: i64) -> json::Value {
    if k < 0 { return json::Value::Null }
    v
}

fn once(text: String, k: i64) -> i64 {
    let Ok(doc) = json::parse(text) else { return 0 }
    let kept = same(doc, k)
    match json::encode(reordered(kept, k)) {
        Ok(out) => out.len() + json::len(doc).unwrap_or(0)
        Err(_) => 0
    }
}

struct Refused { status: i64, message: String }

// The document passes through a result whose error is a struct.
fn checked(text: String, k: i64) -> Result<i64, Refused> {
    let doc = json::parse(text).map_err(|e| Refused { status: 400, message: f"body: {e}" })?
    let out = json::encode(reordered(doc, k)).map_err(|e| Refused { status: 500, message: f"{e}" })?
    Ok(out.len())
}

fn main() {
    let item = "{\"uid\":482913077,\"lines\":[1,2,3],\"note\":\"a note of some length to hold\",\"deep\":{\"a\":[1.5,[2,3]],\"b\":null}}"
    let text = f"{{\"orders\":[{item},{item},{item},{item},{item},{item},{item},{item}]}}"
    let mut total = 0
    for round in 0..60000 {
        total += once(text, round)
        match checked(if round % 100 == 0 { "{bad" } else { text }, round) {
            Ok(n) => total += n
            Err(e) => total += e.status + e.message.len()
        }
    }
    println(total)
}
"#,
    ),
    (
        // Values sent through channels and left unread, goroutine results
        // nobody joins, and options taken out of a list of options.
        "channel_values_and_unjoined_results",
        r#"
use std::encoding::json
use std::sync::channel

struct Page { body: Option<json::Value> }

fn doc(n: i64) -> json::Value {
    json::parse(f"{{\"n\":{n},\"note\":\"a longer note\"}}").unwrap_or(json::Value::Null)
}

fn name(n: i64) -> String { f"a name long enough to be allocated {n}" }

fn main() {
    let mut total = 0
    for i in 0..20000 {
        let v = doc(i)
        let page = Page { body: Some(v) }
        total += f"{page}".len()
        let docs, first = channel(4)
        docs.send(Some(v))
        docs.send(Some(doc(i)))
        if let Some(Some(d)) = first.recv() { total += json::len(d).unwrap_or(0) }
        let texts, text = channel(4)
        let _ = cohort {
            spawn(|| { texts.send(Some(name(i))); texts.send(Some(name(i))) })
            spawn(|| name(i))
            spawn(|| doc(i))
            if let Some(Some(t)) = text.recv() { total += t.len() }
        }
        let mut names = #[Some(name(i)), None]
        let taken = names.remove(0)
        total += taken.unwrap().unwrap().len()
    }
    println(total)
}
"#,
    ),
    (
        // Goroutine results of every kind, joined and unjoined.
        "goroutine_results",
        r#"
struct Row { names: Vec<String>, seen: Map<i64, String> }

fn row(n: i64) -> Row { Row { names: #[f"name {n}"], seen: {n: f"seen {n}"} } }

fn maybe(n: i64) -> Result<Map<String, i64>, Vec<String>> {
    if n % 2 == 0 { Ok({f"key {n}": n}) } else { Err(#[f"none {n}"]) }
}

fn main() {
    let mut total = 0
    for i in 0..20000 {
        let _ = cohort(policy: Policy::CollectAll) {
            total += spawn(|| row(i)).join().unwrap().names.len()
            total += spawn(|| {f"key {i}": i}).join().unwrap().len()
            total += spawn(|| Deque::from([f"item {i}"])).join().unwrap().len()
            match spawn(|| maybe(i)).join().unwrap() {
                Ok(found) => total += found.len()
                Err(names) => total += names.len()
            }
            spawn(|| row(i))
            spawn(|| #{f"key {i}"})
            spawn(|| maybe(i))
            spawn(|| { let held = f"held {i}"; || held.len() })
        }
    }
    println(total)
}
"#,
    ),
    (
        // Goroutines that panic on `unwrap` or `expect` with values in use.
        "unwrap_panics",
        r#"
use std::sync::channel

struct Node { id: i64, name: String, kids: Vec<String> }
enum Tree { Leaf(String), Node(Vec<Tree>) }
fn made(i: i64) -> Option<Node> { if i < 0 { Some(Node { id: i, name: f"{i}", kids: #[] }) } else { None } }
fn text(i: i64) -> String { "a long enough text to be on the heap ".repeat(20) + f"{i}" }
fn fails(i: i64) -> Result<Node, String> { if i < 0 { Ok(Node { id: i, name: "n", kids: #[] }) } else { Err(text(i)) } }
fn a(i: i64) -> i64 { let s = #[text(i), text(1)]; let m = {"k": text(2)}; let n = made(i).unwrap(); s.len() + n.id + m.len() }
fn b(i: i64) -> i64 { let s = Tree::Node(#[Tree::Leaf(text(i))]); let n = fails(i).unwrap(); if let Tree::Node(v) = s { v.len() + n.id } else { 0 } }
fn c(i: i64) -> i64 { let s = Node { id: 1, name: text(i), kids: #[text(1)] }; let n = made(i).expect(f"no {s.name}"); s.id + n.id }
fn d(i: i64, mut s: String, xs: Vec<String>) -> i64 { let t = s + "x"; s += "y"; let n = made(i).unwrap(); s.len() + n.id + xs.len() + t.len() }
fn e(i: i64) -> i64 { let mut xs = #[]; let s = text(i); xs.push(s); let n = made(i).unwrap(); s.len() + n.id + xs.len() }
fn f(i: i64) -> i64 { let s = text(i); let tx, rx = channel(1); tx.send(s); let n = match made(i) { Some(x) => x, None => { tx.close(); let o = #[s, s]; panic(f"gone {s.len()} {o}") } }; s.len() + n.id + rx.recv().unwrap().len() }
fn g(i: i64) -> i64 { let n = fails(i).unwrap_err(); let q = made(0 - 1).unwrap(); let r = made(q.id + 1).unwrap(); n.len() + r.id }

fn main() {
    let mut failed = 0
    for n in 0..20000 {
        if spawn(|| a(n)).join().is_err() { failed += 1 }
        if spawn(|| b(n)).join().is_err() { failed += 1 }
        if spawn(|| c(n)).join().is_err() { failed += 1 }
        if spawn(|| d(n, text(n), #[text(3)])).join().is_err() { failed += 1 }
        if spawn(|| f(n)).join().is_err() { failed += 1 }
        if spawn(|| g(n)).join().is_err() { failed += 1 }
    }
    println(failed)
}
"#,
    ),
    (
        // Goroutines that panic with values in use, started from `main`.
        "goroutine_panics",
        r#"
struct Row { names: Vec<String>, seen: Map<i64, String> }

fn row(n: i64) -> Row { Row { names: #[f"name {n}"], seen: {n: f"seen {n}"} } }

fn moved(n: i64) -> Row {
    let first = row(n)
    let second = first
    if n % 2 == 0 { panic(f"moved {n}") }
    second
}

fn from_list(rows: Vec<Row>, n: i64) -> Row {
    let found = rows[0]
    if n % 2 == 0 { panic("from a list") }
    found
}

fn passed(text: String, n: i64) -> String {
    let kept = text
    if n >= 0 { panic("passed") }
    kept
}

fn change(text: &mut String, n: i64) {
    *text = f"changed {n}"
    if n >= 0 { panic("changed") }
}

fn changed(n: i64) -> i64 {
    let mut text = f"text {n}"
    change(&mut text, n)
    text.len()
}

fn main() {
    let mut failed = 0
    for n in 0..60000 {
        if spawn(|| passed(f"text {n}", n)).join().is_err() { failed += 1 }
        if spawn(|| changed(n)).join().is_err() { failed += 1 }
        if spawn(|| moved(n)).join().is_err() { failed += 1 }
        if spawn(|| from_list(#[row(n)], n)).join().is_err() { failed += 1 }
    }
    println(failed)
}
"#,
    ),
    (
        // Options inside results, and maps with option values.
        "nested_options",
        r#"
use std::{errors, encoding::json}

struct Person { tags: Vec<i64>, name: String }

fn text(n: i64) -> Result<Option<String>, errors::Error> {
    if n % 3 == 0 { return Err(errors::new(f"no {n}")) }
    if n.rem_euclid(3) == 1 { return Ok(None) }
    Ok(Some(f"text {n}"))
}

fn person(n: i64) -> Option<Person> { Some(Person { tags: #[n], name: f"person {n}" }) }

fn main() {
    let mut total = 0
    for n in 0..60000 {
        if let Ok(Some(value)) = spawn(|| Some(f"text {n}")).join() { total += value.len() }
        if let Ok(inner) = text(n) {
            let copy = inner
            total += copy.unwrap_or("").len()
        }
        let mut names = {1: Some(f"first {n}")}
        let read = names[1]
        names[1] = read
        let old = names.insert(1, None)
        if let Some(Some(name)) = old { total += name.len() }
        let mut people = {1: person(n)}
        people.clear()
        let _ = people.or_insert(1, person(n + 1))
        for (key, who) in people { if who.is_some() { total += key } }
        let kept = text(n).ok().or(Some(Some("none")))
        total += kept.is_some() as i64
        let pairs = #[Some([f"left {n}", f"right {n}"]), None]
        let numbers = #[Some([n, 1, 2]), None]
        total += pairs.len() + numbers.len()
        let values = #[Some(json::Value::String(f"value {n}")), None]
        let first = values.first()
        total += f"{first:?}".len()
    }
    println(total)
}
"#,
    ),
    (
        // Lists, maps, and options replaced through parameters, elements, and
        // struct fields after being read.
        "values_replaced_while_read",
        r#"
struct Slot { name: Option<String>, tags: Vec<String> }

fn text(n: i64) -> String { f"a text long enough to be allocated {n}" }

fn regrown(mut names: Vec<String>, mut counts: Map<String, i64>, n: i64) -> i64 {
    names = #[text(n), names[0]]
    counts = {names[1]: n}
    names.len() + counts.len()
}

fn replace_first(slots: &mut Vec<Option<String>>) { slots[0] = slots[1] }

fn one_path(pick: bool, n: i64) -> Map<String, i64> {
    let found = {text(n): n}
    if pick { return found }
    {text(n + 1): n}
}

fn maybe(n: i64) -> Option<Slot> {
    if n % 2 == 0 { Some(Slot { name: Some(text(n)), tags: #[text(n + 1)] }) } else { None }
}

fn main() {
    let mut total = 0
    for i in 0..60000 {
        total += regrown(#[text(i)], {text(i): 1}, i)
        let mut slots = #[Some(text(i)), Some(text(i + 1))]
        replace_first(&mut slots)
        if let Some(mut slot) = maybe(i) {
            let before = slot.name
            slot.name = Some(text(i + 2))
            slot.name = slot.name
            slot.tags[0] = slot.tags[0]
            total += before.unwrap_or("").len() + slot.tags.len()
        }
        total += one_path(i % 3 == 0, i).len()
        total += maybe(i * 2).unwrap().tags.len()
        let longest = slots.iter().fold(None, |best: Option<String>, next| {
            if best.is_some() { best } else { next }
        })
        total += longest.unwrap_or("").len()
    }
    println(total)
}
"#,
    ),
    (
        // JSON values replaced and read inside options, structs, enums, maps,
        // lists, queues, and closures.
        "json_values_in_containers",
        r#"
use std::encoding::json

struct Page { body: Option<json::Value>, rows: Vec<Option<json::Value>> }

enum Message { Data(json::Value), Maybe(Option<json::Value>), Empty }

fn doc(n: i64) -> json::Value {
    json::parse(f"{{\"n\":{n},\"list\":[1,2,3,4],\"note\":\"a longer note\"}}").unwrap_or(json::Value::Null)
}

fn size(v: json::Value) -> i64 { json::len(v).unwrap_or(0) }

fn replace(slot: &mut Option<json::Value>, n: i64) -> () { *slot = Some(doc(n)) }

fn main() {
    let fallback = doc(0)
    let mut total = 0
    for i in 0..40000 {
        let mut slot = Some(doc(i))
        let before = slot
        if let Some(v) = &mut slot { json::set(v, "k", json::Value::Int(i)) }
        replace(&mut slot, i)
        total += size(slot.unwrap_or(fallback)) + size(before.unwrap_or(doc(i)))
        let mut page = Page { body: slot, rows: #[before, None] }
        page.rows[1] = page.rows[0]
        page.rows[0] = Some(doc(i))
        page.body = None
        let mut message = Message::Data(doc(i))
        if let Message::Data(v) = message { total += size(v) }
        message = Message::Maybe(page.rows[1])
        if let Message::Maybe(Some(v)) = message { total += size(v) }
        let mut m: Map<String, json::Value> = {}
        m["a"] = doc(i)
        m["a"] = doc(i + 1)
        total += size(m.or_insert("a", doc(i))) + size(m.or_insert("b", doc(i)))
        let mut waiting: Deque<Option<json::Value>> = Deque::new()
        waiting.push_back(slot)
        waiting.push_back(Some(m["a"]))
        while let Some(Some(v)) = waiting.pop_front() { total += size(v) }
        let mut names: Deque<Option<String>> = Deque::new()
        names.push_back(Some(f"a name long enough to be allocated {i}"))
        if let Some(Some(name)) = names.pop_front() { total += name.len() }
        let read = || size(page.rows[0].unwrap_or(fallback))
        total += read()
    }
    println(total)
}
"#,
    ),
    (
        // A document changed again and again and then returned, alone or
        // inside an `Ok`, and one parsed with a default: each value the
        // document held goes when the next replaces it.
        "json_documents_rebuilt_and_defaulted",
        r#"
use std::encoding::json
use std::errors

fn counted(text: String, rounds: i64) -> json::Value {
    let mut doc = json::parse(text).unwrap_or(json::Value::Null)
    let mut i = 0
    while i < rounds {
        doc = json::set(doc, "count", json::Value::Int(i))
        json::set(&mut doc, "seen", json::Value::Bool(true))
        i += 1
    }
    doc
}

fn counted_ok(text: String, rounds: i64) -> Result<json::Value, errors::Error> {
    let mut doc = json::parse(text)?
    let mut i = 0
    while i < rounds {
        json::set(&mut doc, "count", json::Value::Int(i))
        i += 1
    }
    Ok(doc)
}

fn put(doc: &mut json::Value, n: i64) -> () {
    json::set(doc, "k", json::Value::Int(n))
}

fn replace(doc: &mut json::Value, n: i64) -> () {
    *doc = json::Value::Array(#[json::Value::Int(n), *doc])
}

fn with_tag(mut doc: json::Value) -> json::Value {
    put(&mut doc, 1)
    doc
}

struct Page { body: json::Value }

fn main() {
    let text = "{\"orders\":[{\"lines\":[1,2,3],\"note\":\"a note\"},[4,[5,6]]],\"note\":\"n\"}"
    let fallback = json::parse("[9]").unwrap_or(json::Value::Null)
    let mut total = 0
    for round in 0..40000 {
        total += json::len(counted(text, 8)).unwrap_or(0)
        total += json::len(counted_ok(text, 8).unwrap_or(json::Value::Null)).unwrap_or(0)
        let doc = json::parse(if round % 10 == 0 { "{bad" } else { text }).unwrap_or(fallback)
        total += json::len(json::get(doc, "orders").unwrap_or(doc)).unwrap_or(0)
        let mut rows = #[json::parse(text).unwrap_or(json::Value::Null), json::Value::Int(round)]
        let first = rows[0]
        rows[0] = json::Value::Null
        total += json::len(first).unwrap_or(0)
        let mut changed = json::parse(text).unwrap_or(json::Value::Null)
        let was = changed
        for n in 0..4 { put(&mut changed, n) }
        replace(&mut changed, round)
        put(&mut rows[1], round)
        replace(&mut rows[0], round)
        let mut page = Page { body: was }
        put(&mut page.body, round)
        let mut by_name = {"a": was}
        put(&mut by_name["a"], round)
        for v in #[changed, was, rows[0], page.body, by_name["a"], with_tag(was)] {
            total += json::len(v).unwrap_or(0)
        }
    }
    println(total)
}
"#,
    ),
    (
        // A block whose value keeps a `Frozen` box of channels and is never
        // read: the box lives outside any region, so the block is not one.
        "frozen_field_in_an_unread_block_value",
        r#"
use std::sync

struct Shards { puts: Vec<sync::Sender<i64>>, gets: Vec<sync::Receiver<i64>> }
struct Pool { shards: Frozen<Shards> }

impl Pool {
    fn make() -> Pool {
        let tx, rx = sync::channel_unbounded()
        Pool { shards: Frozen::new(Shards { puts: #[tx], gets: #[rx] }) }
    }
}

fn main() {
    for _ in 0..20000 {
        let _p = Pool::make()
    }
    println("done")
}
"#,
    ),
    (
        // A one-field instantiation of a generic struct in a `Result`: the
        // carrier boxes the payload, and the box gives its `Frozen` back.
        "generic_one_field_struct_in_a_result",
        r#"
use std::errors

struct Inner<T> { items: Vec<T> }
struct Holder<T> { shards: Frozen<Inner<T>> }

impl<T> Holder<T> {
    fn new() -> Holder<T> { Holder { shards: Frozen::new(Inner { items: #[] }) } }
}

fn made() -> Result<Holder<String>, errors::Error> { Ok(Holder::new()) }

fn main() {
    for _ in 0..20000 {
        let _r = made()
    }
    println("done")
}
"#,
    ),
    (
        // Each `OpenOptions` setter answers the handle with a share of its own.
        "open_options_setters",
        r#"
use std::fs

fn main() {
    for _ in 0..20000 {
        let _o = fs::OpenOptions::new().read(true).write(true).create(true)
    }
    println("done")
}
"#,
    ),
    (
        // A drop type's carrier field read out and cleared, as a database
        // takes its engine out of a folder: the field copy's share comes back.
        "drop_type_carrier_field_taken_out",
        r#"
struct Engine { rows: Vec<String> }

impl Drop for Engine {
    fn drop(&mut self) -> () {}
}

struct Folder { eng: Option<Frozen<Engine>> }

impl Drop for Folder {
    fn drop(&mut self) -> () {}
}

fn take(mut folder: Folder) -> Option<Engine> {
    let current = match folder.eng {
        Some(e) => e
        None => return None
    }
    folder.eng = None
    Some(current.get())
}

fn main() {
    for i in 0..20000 {
        let f = Folder { eng: Some(Frozen::new(Engine { rows: #[f"r{i}"] })) }
        let _ = take(f)
    }
    println("done")
}
"#,
    ),
    (
        // `and_then` lends the payload of a carrier read out of a field: the
        // field copy's share is given back at the call.
        "and_then_on_a_field_carrier",
        r#"
use std::sync::MutexCell

struct St { user: Option<String> = None }
struct Ctx { state: Option<MutexCell<St>> = None }

impl Ctx {
    fn user(&self) -> Option<String> { self.state.and_then(|s| s.with(|st| st.user)) }
}

fn main() {
    let mut n = 0
    for i in 0..20000 {
        let c = Ctx { state: Some(MutexCell::new(St { user: Some(f"u{i}") })) }
        if c.user().is_some() { n += 1 }
    }
    println(f"{n}")
}
"#,
    ),
    (
        // The payload of a scope-bound carrier copied into a binding: each
        // holds a share of its own and gives it back.
        "scope_bound_payload_copied_to_a_binding",
        r#"
struct Engine { rows: Vec<String> }

impl Drop for Engine {
    fn drop(&mut self) -> () {}
}

struct H { eng: Option<Frozen<Engine>> }

fn bind(h: H) -> i64 {
    match h.eng {
        Some(e) => {
            let kept = e
            kept.rows.len()
        }
        None => 0
    }
}

fn main() {
    let mut total = 0
    for i in 0..20000 {
        total += bind(H { eng: Some(Frozen::new(Engine { rows: #[f"r{i}"] })) })
    }
    println(f"{total}")
}
"#,
    ),
];

fn gnu_time_ok() -> bool {
    if !Path::new("/usr/bin/time").exists() {
        return false;
    }
    Command::new("/usr/bin/time")
        .arg("-v")
        .arg("true")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stderr).contains("Maximum resident set size"))
}

fn build_release(root: &Path, name: &str, source: &str) -> Option<PathBuf> {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join(format!("{name}.gos"));
    std::fs::write(&src, source).unwrap();
    let out = Command::new(gos_bin())
        .arg("build")
        .arg("--release")
        .arg(&src)
        .output()
        .expect("spawn gos build");
    if !out.status.success() {
        return None;
    }
    let bin = dir
        .join("target")
        .join("release")
        .join(format!("{name}{}", env::consts::EXE_SUFFIX));
    bin.exists().then_some(bin)
}

/// What a run left behind: peak RSS, reference-counted objects still live,
/// and the leak ledger's live `String` and `Vec` counts with the rest of the
/// ledger line.
struct Residue {
    rss_kb: u64,
    rc_live: u64,
    maps: u64,
    strings: u64,
    vecs: u64,
    ledger: String,
}

fn ledger_field(line: &str, name: &str) -> u64 {
    line.split_whitespace()
        .find_map(|word| word.strip_prefix(&format!("{name}=")))
        .and_then(|n| n.parse().ok())
        .unwrap_or(u64::MAX)
}

fn measure(bin: &Path) -> Residue {
    let out = Command::new("/usr/bin/time")
        .arg("-v")
        .arg(bin)
        .env("GOS_RC_DEBUG", "1")
        .env("GOS_LEAK_LEDGER", "1")
        .output()
        .expect("spawn /usr/bin/time");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "binary {} failed: {stderr}",
        bin.display()
    );
    let rss_kb = stderr
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("Maximum resident set size (kbytes):")
                .and_then(|rest| rest.trim().parse().ok())
        })
        .unwrap_or_else(|| panic!("no RSS line for {}", bin.display()));
    let rc_live = stderr
        .lines()
        .find_map(|line| line.strip_prefix("RC_LIVE_AT_EXIT="))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .unwrap_or(u64::MAX);
    let ledger = stderr
        .lines()
        .find(|line| line.starts_with("LEAK LEDGER"))
        .unwrap_or("")
        .to_string();
    let others_clear = ["aggr", "set", "deque"]
        .iter()
        .all(|name| ledger_field(&ledger, name) == 0);
    Residue {
        rss_kb,
        rc_live,
        strings: ledger_field(&ledger, "str"),
        maps: ledger_field(&ledger, "map"),
        vecs: if others_clear {
            ledger_field(&ledger, "vec")
        } else {
            u64::MAX
        },
        ledger,
    }
}

#[test]
fn leak_matrix_report() {
    if !gnu_time_ok() {
        // Linux CI is where this gate is required, so a missing measurement
        // there is a failure rather than a skip.
        assert!(
            !(cfg!(target_os = "linux") && env::var_os("CI").is_some()),
            "GNU /usr/bin/time -v is required for the leak gate on Linux CI"
        );
        eprintln!("skipping: GNU /usr/bin/time -v not available");
        return;
    }
    let dir = env::temp_dir().join(format!("gos-leak-matrix-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    // Each shape builds and runs as its own processes in its own files, and
    // peak RSS is per process, so shapes measure the same side by side.
    let residues = par_map_ordered(SHAPES, |(name, source)| {
        build_release(&dir, name, source).map(|bin| measure(&bin))
    });
    let mut failures = Vec::new();
    eprintln!("\n  leak matrix (cap {CAP_KB} KB)");
    for ((name, _), residue) in SHAPES.iter().zip(residues) {
        let Some(residue) = residue else {
            eprintln!("  {name:<28} BUILD FAIL");
            failures.push(format!("{name}: build failed"));
            continue;
        };
        let allowed = allowance(name);
        let ok = residue.rss_kb < CAP_KB
            && residue.rc_live <= allowed.nodes
            && ledger_field(&residue.ledger, "rc") <= allowed.nodes
            && residue.maps <= allowed.maps
            && residue.strings <= allowed.strings
            && residue.vecs <= allowed.vecs;
        eprintln!(
            "  {name:<28} {:>8} KB  rc_live={}  {}  {}",
            residue.rss_kb,
            residue.rc_live,
            residue.ledger,
            if ok { "ok" } else { "LEAK" }
        );
        if !ok {
            failures.push(format!(
                "{name}: rss {} KB, rc_live {}, {}",
                residue.rss_kb, residue.rc_live, residue.ledger
            ));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        failures.is_empty(),
        "leaking shapes:\n{}",
        failures.join("\n")
    );
}
