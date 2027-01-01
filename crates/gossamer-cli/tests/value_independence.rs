//! Every way to make one vector from another gives the new one elements of
//! its own.
//!
//! Each program below is one element type; each function in it makes `c` from
//! `a` one way, writes through `c`, and checks that `a` renders as it did. The
//! programs run on the VM, the JIT, and as release builds, agree line for
//! line, and leave nothing allocated at exit.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod common;

/// An element type: its spelling, a value of it made from `{}`, and writes
/// through the place `{}`.
struct Element {
    name: &'static str,
    ty: &'static str,
    make: &'static str,
    write: &'static str,
}

/// A way to make `c` from `a`, and the places of `c` written through. `ELEM`
/// stands for the element type and `MAKE` for a value of it.
struct Producer {
    name: &'static str,
    setup: &'static str,
    written: &'static [&'static str],
}

const ELEMENTS: &[Element] = &[
    Element {
        name: "row",
        ty: "Row",
        make: "mkrow({})",
        write: "{}.items.push(77)\n{}.items[0] = 78",
    },
    Element {
        name: "deep",
        ty: "Deep",
        make: "mkdeep({})",
        write: "{}.inner.row.items.push(77)\n{}.inner.tags[0] = \"z\"",
    },
    Element {
        name: "mrow",
        ty: "MRow",
        make: "mkm({})",
        write: "{}.m[\"k\"] = 77",
    },
    Element {
        name: "srow",
        ty: "SRow",
        make: "mks({})",
        write: "{}.s.insert(77)",
    },
    Element {
        name: "vec",
        ty: "Vec<i64>",
        make: "mkv({})",
        write: "{}.push(77)\n{}[0] = 78",
    },
    Element {
        name: "vvec",
        ty: "Vec<Vec<i64>>",
        make: "mkvv({})",
        write: "{}[0].push(77)",
    },
    Element {
        name: "map",
        ty: "Map<String, i64>",
        make: "mkmap({})",
        write: "{}[\"k\"] = 77",
    },
    Element {
        name: "set",
        ty: "Set<i64>",
        make: "mkset({})",
        write: "{}.insert(77)",
    },
    Element {
        name: "tup",
        ty: "(i64, Vec<i64>)",
        make: "({}, mkv(3))",
        write: "{}.1.push(77)",
    },
    Element {
        name: "mvec",
        ty: "Map<String, Vec<i64>>",
        make: "mkmv({})",
        write: "{}[\"k\"].push(77)",
    },
    Element {
        name: "result",
        ty: "Result<Row, String>",
        make: "mkres({})",
        write: "{} = Err(\"changed\")",
    },
    Element {
        name: "result_vec_error",
        ty: "Result<Row, Vec<i64>>",
        make: "mkresv({})",
        write: "{} = Err(#[7, 8])",
    },
    Element {
        name: "option",
        ty: "Option<Row>",
        make: "Some(mkrow({}))",
        write: "{} = None",
    },
];

const PRODUCERS: &[Producer] = &[
    Producer {
        name: "assign",
        setup: "let mut c = a",
        written: &["c[0]", "c[1]"],
    },
    Producer {
        name: "elem",
        setup: "let mut c = a[1]",
        written: &["c"],
    },
    Producer {
        name: "filter",
        setup: "let mut c = a.filter(|r| true)",
        written: &["c[0]", "c[1]"],
    },
    Producer {
        name: "map",
        setup: "let mut c = a.map(|r| r)",
        written: &["c[0]", "c[1]"],
    },
    Producer {
        name: "mapfn",
        setup: "let mut c = a.map(same)",
        written: &["c[0]", "c[1]"],
    },
    Producer {
        name: "maptup",
        setup: "let mut c = a.map(|r| (1, r))",
        written: &["c[0].1", "c[1].1"],
    },
    Producer {
        name: "mapvec",
        setup: "let mut c = a.map(|r| #[r])",
        written: &["c[0][0]", "c[1][0]"],
    },
    Producer {
        name: "slice",
        setup: "let mut c = a[0..2]",
        written: &["c[0]", "c[1]"],
    },
    Producer {
        name: "take",
        setup: "let mut c = a.take(2)",
        written: &["c[0]"],
    },
    Producer {
        name: "skip",
        setup: "let mut c = a.skip(1)",
        written: &["c[0]"],
    },
    Producer {
        name: "rev",
        setup: "let mut c = a.rev()",
        written: &["c[0]"],
    },
    Producer {
        name: "windows",
        setup: "let mut c = a.windows(2)",
        written: &["c[0][1]"],
    },
    Producer {
        name: "chunks",
        setup: "let mut c = a.chunks(2)",
        written: &["c[0][1]"],
    },
    Producer {
        name: "flatmap",
        setup: "let g = #[a, a]\nlet mut c = g.flat_map(|x| x)",
        written: &["c[0]", "c[3]"],
    },
    Producer {
        name: "collect",
        setup: "let mut c = a.iter().collect()",
        written: &["c[0]"],
    },
    Producer {
        name: "lazy",
        setup: "let mut c = a.iter().filter(|r| true).take(2).collect()",
        written: &["c[0]"],
    },
    Producer {
        name: "lazymap",
        setup: "let mut c = a.iter().map(|r| r).collect()",
        written: &["c[0]"],
    },
    Producer {
        name: "zip",
        setup: "let mut c = a.zip(a)",
        written: &["c[0].0", "c[0].1"],
    },
    Producer {
        name: "enumerate",
        setup: "let mut c = a.enumerate().collect()",
        written: &["c[0].1"],
    },
    Producer {
        name: "partition",
        setup: "let mut c, mut d = a.partition(|r| true)",
        written: &["c[0]"],
    },
    Producer {
        name: "takewhile",
        setup: "let mut c = a.take_while(|r| true)",
        written: &["c[0]"],
    },
    Producer {
        name: "extend",
        setup: "let mut c: Vec<ELEM> = #[]\nc.extend(a)",
        written: &["c[0]"],
    },
    Producer {
        name: "extend2",
        setup: "let mut c = #[MAKE]\nc.extend(a)",
        written: &["c[1]"],
    },
    Producer {
        name: "push",
        setup: "let mut c: Vec<ELEM> = #[]\nc.push(a[0])\nc.push(a[1])",
        written: &["c[0]", "c[1]"],
    },
    Producer {
        name: "forpush",
        setup: "let mut c: Vec<ELEM> = #[]\nfor r in a { c.push(r) }",
        written: &["c[0]", "c[1]"],
    },
    Producer {
        name: "foreachpush",
        setup: "let mut c: Vec<ELEM> = #[]\na.for_each(|r| c.push(r))",
        written: &["c[0]", "c[1]"],
    },
    Producer {
        name: "insert",
        setup: "let mut c = #[MAKE]\nc.insert(0, a[0]).unwrap()",
        written: &["c[0]"],
    },
    Producer {
        name: "store",
        setup: "let mut c = #[MAKE]\nc[0] = a[1]",
        written: &["c[0]"],
    },
    Producer {
        name: "tovec",
        setup: "let mut c = a.to_vec()",
        written: &["c[0]"],
    },
    Producer {
        name: "get",
        setup: "let mut c = a.get(0).unwrap()",
        written: &["c"],
    },
    Producer {
        name: "first",
        setup: "let mut c = a.first().unwrap()",
        written: &["c"],
    },
    Producer {
        name: "last",
        setup: "let mut c = a.last().unwrap()",
        written: &["c"],
    },
    Producer {
        name: "find",
        setup: "let mut c = a.iter().find(|r| true).unwrap()",
        written: &["c"],
    },
    Producer {
        name: "some",
        setup: "let o = Some(a)\nlet Some(mut c) = o else { return }",
        written: &["c[0]"],
    },
    Producer {
        name: "tuple",
        setup: "let p = (1, a)\nlet _, mut c = p",
        written: &["c[0]"],
    },
    Producer {
        name: "struct",
        setup: "let h = Holder { xs: a }\nlet mut c = h.xs",
        written: &["c[0]"],
    },
    Producer {
        name: "struct2",
        setup: "let mut c = Holder { xs: a }",
        written: &["c.xs[0]"],
    },
    Producer {
        name: "mapval",
        setup: "let m = {\"a\": a}\nlet mut c = m[\"a\"]",
        written: &["c[0]"],
    },
    Producer {
        name: "fold",
        setup: "let mut c = a.fold(MAKE, |acc, r| r)",
        written: &["c"],
    },
    Producer {
        name: "ifelse",
        setup: "let mut c = if a.len() > 5 { #[MAKE] } else { a }",
        written: &["c[0]"],
    },
    Producer {
        name: "blockret",
        setup: "let mut c = give(a)",
        written: &["c[0]"],
    },
    Producer {
        name: "elemret",
        setup: "let mut c = pick(a)",
        written: &["c"],
    },
    Producer {
        name: "param",
        setup: "let mut c = a\nedit(c)",
        written: &["c[0]"],
    },
    Producer {
        name: "copyslice",
        setup: "let mut c = #[MAKE, MAKE]\nc.copy_from_slice(a)",
        written: &["c[0]"],
    },
    Producer {
        name: "copywithin",
        setup: "let mut c = a\nc.copy_within(0, 1, 1)",
        written: &["c[1]"],
    },
    Producer {
        name: "swap",
        setup: "let mut c = a\nc.swap(0, 1)",
        written: &["c[0]"],
    },
    Producer {
        name: "resize",
        setup: "let mut c: Vec<ELEM> = #[]\nc.resize(2, a[0])",
        written: &["c[0]", "c[1]"],
    },
    Producer {
        name: "repeat",
        setup: "let mut c = #[a[0]; 2]",
        written: &["c[0]"],
    },
    Producer {
        name: "array",
        setup: "let mut c = [a[0], a[1]]",
        written: &["c[0]"],
    },
    Producer {
        name: "deque",
        setup: "let mut q = Deque::new()\nfor r in a { q.push_back(r) }\nlet mut c = q.pop_front().unwrap()",
        written: &["c"],
    },
    Producer {
        name: "chan",
        setup: "let tx, rx = sync::channel(8)\ntx.send(a[0])\nlet mut c = rx.recv().unwrap()",
        written: &["c"],
    },
    Producer {
        name: "sortby",
        setup: "let mut c = a\nc.sort_by(|x, y| 0)",
        written: &["c[0]"],
    },
    Producer {
        name: "assignover",
        setup: "let mut c = #[MAKE]\nc = a",
        written: &["c[0]"],
    },
    Producer {
        name: "fieldover",
        setup: "let mut c = Holder { xs: #[MAKE] }\nc.xs = a",
        written: &["c.xs[0]"],
    },
    Producer {
        name: "structover",
        setup: "let h = Holder { xs: a }\nlet mut c = Holder { xs: #[MAKE] }\nc = h",
        written: &["c.xs[0]"],
    },
    Producer {
        name: "capture",
        setup: "let f = || a\nlet mut c = f()",
        written: &["c[0]"],
    },
    Producer {
        name: "match",
        setup: "let mut c = match a.len() { 0 => #[MAKE], _ => a }",
        written: &["c[0]"],
    },
    Producer {
        name: "retained",
        setup: "let mut c = a\nc.retain(|r| true)",
        written: &["c[0]"],
    },
    Producer {
        name: "mutparam",
        setup: "let mut c = a\neditm(&mut c)",
        written: &["c[0]"],
    },
    Producer {
        name: "minby",
        setup: "let mut c = a.iter().max_by_key(|r| 1).unwrap()",
        written: &["c"],
    },
    Producer {
        name: "option",
        setup: "let mut c = a.map(|r| Some(r))[0].unwrap()",
        written: &["c"],
    },
    Producer {
        name: "fill",
        setup: "let mut c = #[MAKE, MAKE]\nc.fill(a[0])",
        written: &["c[0]"],
    },
    Producer {
        name: "extendslice",
        setup: "let mut c = #[MAKE]\nc.extend(a[0..1])",
        written: &["c[1]"],
    },
    Producer {
        name: "concat",
        setup: "let mut c = #[a, a].flatten()",
        written: &["c[0]"],
    },
    Producer {
        name: "reduce",
        setup: "let mut c = a.iter().reduce(|x, y| y).unwrap()",
        written: &["c"],
    },
    Producer {
        name: "minmax",
        setup: "let mut c = a.iter().min_by_key(|r| 1).unwrap()",
        written: &["c"],
    },
    Producer {
        name: "filtermap",
        setup: "let mut c = a.filter_map(|r| Some(r))",
        written: &["c[0]"],
    },
    Producer {
        name: "skipwhile",
        setup: "let mut c = a.skip_while(|r| false)",
        written: &["c[0]"],
    },
    Producer {
        name: "stepby",
        setup: "let mut c = a.iter().step_by(1).collect()",
        written: &["c[0]"],
    },
    Producer {
        name: "chain",
        setup: "let mut c = a.iter().chain(a.iter()).collect()",
        written: &["c[0]", "c[2]"],
    },
    Producer {
        name: "parmap",
        setup: "let mut c = a.par_map(|r| r)",
        written: &["c[0]"],
    },
    Producer {
        name: "parfilter",
        setup: "let mut c = a.par_filter(|r| true)",
        written: &["c[0]"],
    },
    Producer {
        name: "queue",
        setup: "let mut q = Queue::new()\nfor r in a { q.push(r) }\nlet mut c = q.pop().unwrap()",
        written: &["c"],
    },
    Producer {
        name: "stack",
        setup: "let mut q = Stack::new()\nfor r in a { q.push(r) }\nlet mut c = q.pop().unwrap()",
        written: &["c"],
    },
    Producer {
        name: "cell",
        setup: "let m = sync::MutexCell::new(a)\nlet mut c = m.get()",
        written: &["c[0]"],
    },
    Producer {
        name: "cellupd",
        setup: "let m = sync::MutexCell::new(a)\nm.update(|mut v| { v[0] = v[1]\nv })\nlet mut c = m.get()",
        written: &["c[0]"],
    },
    Producer {
        name: "frozen",
        setup: "let z = Frozen::new(a)\nlet mut c = z.get()",
        written: &["c[0]"],
    },
    Producer {
        name: "frozenel",
        setup: "let z = Frozen::new(Holder { xs: a })\nlet mut c = z.xs[0]",
        written: &["c"],
    },
    Producer {
        name: "question",
        setup: "let mut c = opt(a).unwrap_or(#[])",
        written: &["c[0]"],
    },
    Producer {
        name: "result",
        setup: "let mut c = match res(a) { Ok(v) => v, Err(_) => #[] }",
        written: &["c[0]"],
    },
    Producer {
        name: "orelse",
        setup: "let n: Option<Vec<ELEM>> = None\nlet mut c = n.unwrap_or(a)",
        written: &["c[0]"],
    },
    Producer {
        name: "mapins",
        setup: "let mut m: Map<i64, ELEM> = {}\nm[1] = a[0]\nlet mut c = m[1]",
        written: &["m[1]", "c"],
    },
    Producer {
        name: "maporins",
        setup: "let mut m: Map<i64, ELEM> = {}\nlet _ = m.or_insert(1, a[0])\nlet mut c = m[1]",
        written: &["m[1]", "c"],
    },
    Producer {
        name: "mapvals",
        setup: "let m = {1: a[0], 2: a[1]}\nlet mut c = m.values()",
        written: &["c[0]"],
    },
    Producer {
        name: "mapget",
        setup: "let m = {1: a[0]}\nlet mut c = m.get(1).unwrap()",
        written: &["c"],
    },
    Producer {
        name: "append",
        setup: "let mut c = #[MAKE]\nfor i in 0..a.len() { let r = a[i]\nc.push(r) }",
        written: &["c[1]"],
    },
    Producer {
        name: "assigned_if",
        setup: "let mut c = #[MAKE]\nc = if a.len() > 5 { #[MAKE] } else { a }",
        written: &["c[0]"],
    },
    Producer {
        name: "pushed_if",
        setup: "let mut c = #[MAKE]\nc.push(if a.len() > 5 { MAKE } else { a[1] })",
        written: &["c[1]"],
    },
    Producer {
        name: "self_assigned",
        setup: "let mut c = a\nc = c",
        written: &["c[0]"],
    },
    Producer {
        name: "method_filter",
        setup: "let h = Holder { xs: a }\nlet mut c = #[MAKE]\nc = h.every()",
        written: &["c[0]"],
    },
    Producer {
        name: "method_element",
        setup: "let h = Holder { xs: a }\nlet mut c = #[MAKE]\nc.push(h.at(1))",
        written: &["c[1]"],
    },
    Producer {
        name: "matched_field",
        setup: "let h = Holder { xs: a }\nlet mut c = match h.xs.len() { 0 => #[MAKE], _ => h.xs }",
        written: &["c[0]"],
    },
    Producer {
        name: "pushed_map_value",
        setup: "let m = {\"k\": a}\nlet mut c = #[#[MAKE]]\nc.push(m[\"k\"])",
        written: &["c[1][0]"],
    },
    Producer {
        name: "pushed_nested_map_value",
        setup: "let m = #[{\"k\": a}]\nlet mut c = #[#[MAKE]]\nc.push(m[0][\"k\"])",
        written: &["c[1][0]"],
    },
];

const DECLARATIONS: &str = r#"
use std::sync
struct Row { id: i64, items: Vec<i64> }
struct Inner { row: Row, tags: Vec<String> }
struct Deep { id: i64, inner: Inner }
struct MRow { id: i64, m: Map<String, i64> }
struct SRow { id: i64, s: Set<i64> }
struct Holder {
    xs: Vec<ELEM>

    fn every(&self) -> Vec<ELEM> { self.xs.filter(|r| true) }
    fn at(&self, i: i64) -> ELEM { self.xs[i] }
}
fn mkv(i: i64) -> Vec<i64> { #[i, i + 1] }
fn mkrow(i: i64) -> Row { Row { id: i, items: mkv(i) } }
fn mkdeep(i: i64) -> Deep { Deep { id: i, inner: Inner { row: mkrow(i), tags: #[f"t{i}"] } } }
fn mkm(i: i64) -> MRow { MRow { id: i, m: {"k": i} } }
fn mks(i: i64) -> SRow { SRow { id: i, s: #{i} } }
fn mkvv(i: i64) -> Vec<Vec<i64>> { #[mkv(i), mkv(i + 1)] }
fn mkmap(i: i64) -> Map<String, i64> { {"k": i} }
fn mkset(i: i64) -> Set<i64> { #{i} }
fn mkmv(i: i64) -> Map<String, Vec<i64>> { {"k": mkv(i)} }
fn mkres(i: i64) -> Result<Row, String> { if i == 2 { Err(f"error {i}") } else { Ok(mkrow(i)) } }
fn mkresv(i: i64) -> Result<Row, Vec<i64>> { if i == 2 { Err(mkv(i)) } else { Ok(mkrow(i)) } }
fn same(r: ELEM) -> ELEM { r }
fn give(v: Vec<ELEM>) -> Vec<ELEM> { v }
fn pick(v: Vec<ELEM>) -> ELEM { v[0] }
fn opt(v: Vec<ELEM>) -> Option<Vec<ELEM>> { Some(v) }
fn res(v: Vec<ELEM>) -> Result<Vec<ELEM>, String> { Ok(v) }
"#;

/// The program for one element type.
fn program(element: &Element) -> String {
    let make = |seed: &str| element.make.replace("{}", seed);
    let write = |place: &str| element.write.replace("{}", place);
    let mut text = DECLARATIONS.to_string();
    text.push_str(&format!(
        "fn edit(mut v: Vec<ELEM>) -> i64 {{\n{}\nv.len() }}\n\
         fn editm(v: &mut Vec<ELEM>) -> i64 {{\n{}\nv.len() }}\n",
        write("v[0]"),
        write("v[0]"),
    ));
    // A `Set`'s own order is unspecified, so its text is compared only with
    // itself.
    let shown = if element.ty.contains("Set") || element.ty == "SRow" {
        "println(\"written\")"
    } else {
        "println(f\"{c:?}\")"
    };
    for producer in PRODUCERS {
        let writes: Vec<String> = producer.written.iter().map(|place| write(place)).collect();
        text.push_str(&format!(
            "fn case_{name}() {{\n\
             let a: Vec<ELEM> = #[{one}, {two}]\n\
             let before = f\"{{a}}\"\n\
             {setup}\n\
             {writes}\n\
             let after = f\"{{a}}\"\n\
             println(if before == after {{ \"{name} kept\" }} else {{ f\"{name} CHANGED {{before}} to {{after}}\" }})\n\
             {shown}\n\
             }}\n",
            name = producer.name,
            one = make("1"),
            two = make("2"),
            setup = producer.setup.replace("MAKE", &make("9")),
            writes = writes.join("\n"),
        ));
    }
    text.push_str("fn main() {\n");
    for producer in PRODUCERS {
        text.push_str(&format!("case_{}()\n", producer.name));
    }
    text.push_str("}\n");
    text.replace("ELEM", element.ty)
}

fn gos() -> Command {
    Command::new(env!("CARGO_BIN_EXE_gos"))
}

fn stdout_of(output: &Output, what: &str) -> String {
    assert!(
        output.status.success(),
        "{what} failed: {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).expect("program output is UTF-8")
}

/// Builds `source` as a release executable and answers its path.
fn release_build(dir: &Path, source: &Path) -> PathBuf {
    let built = gos()
        .current_dir(dir)
        .args(["build", "--release", "--out-dir"])
        .arg(dir.join("out"))
        .arg(source)
        .output()
        .expect("run gos build");
    stdout_of(&built, "gos build --release");
    let stem = source.file_stem().expect("source has a name");
    common::native_executable(&dir.join("out"), &stem.to_string_lossy())
}

/// Runs `text` on the VM, the JIT, and as a release build, checks that the
/// three print the same, and answers what they print.
fn same_on_every_tier(name: &str, text: &str) -> String {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create the work directory");
    let source = dir.join(format!("{name}.gos"));
    std::fs::write(&source, text).expect("write the program");
    let vm = gos()
        .arg("run")
        .arg(&source)
        .env("GOS_JIT", "0")
        .output()
        .expect("run on the VM");
    let vm = stdout_of(&vm, &format!("{name} on the VM"));
    let jit = gos()
        .arg("run")
        .arg(&source)
        .env("GOS_RC_CHECK", "1")
        .output()
        .expect("run on the JIT");
    assert_eq!(
        stdout_of(&jit, &format!("{name} on the JIT")),
        vm,
        "{name}: JIT"
    );
    let binary = release_build(&dir, &source);
    let native = Command::new(&binary)
        .env("GOS_LEAK_LEDGER", "1")
        .env("GOS_RC_CHECK", "1")
        .output()
        .expect("run the release build");
    assert_eq!(
        stdout_of(&native, &format!("{name} release build")),
        vm,
        "{name}: release"
    );
    let ledger = String::from_utf8_lossy(&native.stderr).into_owned();
    let ledger = ledger
        .lines()
        .find(|line| line.starts_with("LEAK LEDGER"))
        .unwrap_or_else(|| panic!("{name}: no leak ledger in {ledger}"));
    assert!(
        ledger
            .split_whitespace()
            .filter_map(|part| part.split_once('='))
            .all(|(_, live)| live == "0"),
        "{name}: values left at exit: {ledger}"
    );
    let _ = std::fs::remove_dir_all(&dir);
    vm
}

#[test]
fn a_vector_made_from_another_has_elements_of_its_own() {
    let failures: Vec<String> = common::par_map_ordered(ELEMENTS, |element| {
        let name = format!("independent_{}", element.name);
        let printed = same_on_every_tier(&name, &program(element));
        printed
            .lines()
            .filter(|line| line.contains("CHANGED"))
            .map(|line| format!("{}: {line}", element.name))
            .collect::<Vec<_>>()
    })
    .into_iter()
    .flatten()
    .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn a_predicate_comparing_remainders_answers_the_same_on_every_tier() {
    let printed = same_on_every_tier(
        "remainder_predicates",
        r#"
struct Row { id: i64, name: String }
fn main() {
    let k = 3
    let rows = #[1, 2, 3, 4].map(|i| Row { id: i, name: f"r{i}" })
    let xs = #[1, 2, 3, 4]
    println(f"{rows.filter(|r| r.id % 2 == k % 2).map(|r| r.name)}")
    println(f"{xs.filter(|x| x % 2 == k % 2)} {xs.partition(|x| x % 2 == k % 2)}")
    println(f"{xs.all(|x| x % 2 == k % 2)} {xs.any(|x| x % 2 == k % 2 && x > 3)}")
    println(f"{xs.count(|x| x % 2 == k % 2)} {xs.take_while(|x| x % 2 == k % 2)}")
    println(f"{xs.iter().filter(|x| x % 2 == k % 2).count()}")
}
"#,
    );
    assert_eq!(
        printed,
        "#[\"r1\", \"r3\"]\n#[1, 3] (#[1, 3], #[2, 4])\nfalse false\n2 #[1]\n2\n"
    );
}

#[test]
fn a_copied_struct_and_the_vectors_made_from_it_outlive_their_source() {
    let printed = same_on_every_tier(
        "outlives_source",
        r#"
struct Row { name: String, items: Vec<i64> }
struct Table { rows: Vec<Row>, grid: Vec<i64> }
fn mk(i: i64) -> Row { Row { name: f"row number {i} with a long name", items: #[i, i + 1] } }
fn windows() -> Vec<Vec<Row>> { let a = #[mk(1), mk(2)]
    a.windows(2) }
fn chunks() -> Vec<Vec<Row>> { let a = #[mk(3), mk(4)]
    a.chunks(1) }
fn taken() -> Vec<Row> { let a = #[mk(5), mk(6)]
    a.take(1) }
fn churn() -> i64 { let mut n = 0
    for i in 0..50 { n += #[mk(i + 100), mk(i + 200)].len() }
    n }
fn main() {
    let a, b, c = windows(), chunks(), taken()
    println(churn())
    println(f"{a} {b} {c}")
    let mut t = Table { rows: #[mk(7)], grid: #[1] }
    let mut u = t
    t = u
    t = t
    u.grid.push(2)
    u.rows[0].items.push(9)
    println(f"{t} {u}")
}
"#,
    );
    assert!(printed.starts_with("100\n"), "{printed}");
    assert!(
        printed.contains("items: #[7, 8] }], grid: #[1] } Table"),
        "{printed}"
    );
}

#[test]
fn a_replaced_result_frees_the_old_value_and_keeps_the_new_one() {
    same_on_every_tier(
        "replaced_results",
        r#"
use std::errors
struct H { x: i64 }
struct B { r: Result<H, errors::Error> }
fn one_v1(i: i64) -> i64 { let mut v: Vec<Result<H, errors::Error>> = #[Err(errors::new(f"e{i}"))]
    v[0] = Ok(H { x: i })
    v.len() }
fn one_v3(i: i64) -> i64 { let mut v: Vec<Result<H, errors::Error>> = #[Ok(H { x: i })]
    v[0] = Err(errors::new(f"f{i}"))
    v[0] = Ok(H { x: 4 })
    v.len() }
fn one_b1(i: i64) -> i64 { let mut b = B { r: Err(errors::new(f"h{i}")) }
    b.r = Ok(H { x: i })
    if b.r.is_ok() { 1 } else { 0 } }
fn one_b2(i: i64) -> i64 { let mut b = B { r: Err(errors::new(f"h{i}")) }
    b.r = Err(errors::new(f"k{i}"))
    if b.r.is_ok() { 1 } else { 0 } }
fn one_c1(i: i64) -> i64 { let mut v: Vec<Result<H, String>> = #[Err(f"e{i}"), Ok(H { x: i })]
    v[0] = v[1]
    v[1] = Err(f"q{i}")
    v[0] = v[1]
    let mut a = [Ok(H { x: 1 }), Err(f"w{i}")]
    a[1] = Ok(H { x: 2 })
    a[0] = Err(f"u{i}")
    v.push(a[0])
    v.len() }
struct CN1 { b: B, t: (i64, Result<H, String>) }
fn wrap_n1(r: Result<H, errors::Error>) -> B { B { r } }
fn one_n1(i: i64) -> i64 { let b = wrap_n1(Err(errors::new(f"a{i}")))
    let c = CN1 { b, t: (i, Err(f"b{i}")) }
    let d = c
    let e = wrap_n1(Ok(H { x: i }))
    let mut v = #[d, CN1 { b: e, t: (2, Ok(H { x: 2 })) }]
    v[0] = v[1]
    v[1] = d
    let s = Some(d)
    (if v[0].b.r.is_ok() { 1 } else { 0 }) + (if s.unwrap().b.r.is_err() { 1 } else { 0 }) }
fn one_n2(i: i64) -> i64 { let mut v: Vec<Result<H, Vec<i64>>> = #[Err(#[i])]
    v[0] = Ok(H { x: i })
    v[0] = Err(#[1, 2])
    v[0] = Err(#[3])
    let mut r: Result<H, Vec<i64>> = Err(#[i])
    #[1].for_each(|x| r = Ok(H { x }))
    v.len() + (if r.is_ok() { 1 } else { 0 }) }
fn one_q2(i: i64) -> i64 { let mut b = B { r: Err(errors::new(f"h{i}")) }
    b.r = Ok(H { x: i })
    b.r = Err(errors::new(f"k{i}"))
    if b.r.is_ok() { 1 } else { 0 } }
fn one_q3(i: i64) -> i64 { let mut v: Vec<Result<H, String>> = #[Err(f"e{i}"), Ok(H { x: i })]
    v[0] = v[1]
    v.len() }
fn one_q5(i: i64) -> i64 { let mut a = [Ok(H { x: 1 }), Err(f"w{i}")]
    a[0] = Err(f"u{i}")
    a.len() }
fn put_d1(r: &mut Result<H, errors::Error>, i: i64) { *r = Ok(H { x: i }) }
fn bad_d1(r: &mut Result<H, errors::Error>, i: i64) { *r = Err(errors::new(f"z{i}")) }
fn one_d1(i: i64) -> i64 { let mut r: Result<H, errors::Error> = Err(errors::new(f"h{i}"))
    put_d1(&mut r, i)
    bad_d1(&mut r, i)
    put_d1(&mut r, i + 1)
    match r { Ok(h) => h.x, Err(_) => 0 } }
fn closure(i: i64) -> i64 { let mut found: Result<H, errors::Error> = Err(errors::new(f"e{i}"))
    #[i].for_each(|x| found = Ok(H { x }))
    match found { Ok(h) => h.x, Err(_) => 0 } }
fn pick(i: i64) -> Result<H, String> { if i % 2 == 0 { Ok(H { x: i }) } else { Err(f"p{i}") } }
fn from_array(i: i64) -> i64 { let mut a = [pick(i), pick(i + 1)]
    let n = match a[0] { Ok(h) => h.x, Err(e) => e.len() }
    a[1] = pick(i + 2)
    n + (match a[1] { Ok(h) => h.x, Err(e) => e.len() }) }
fn main() {
    let mut n = 0
    for i in 0..200 { n += closure(i) + from_array(i) + one_v1(i) + one_v3(i) + one_b1(i) + one_b2(i) + one_c1(i) + one_n1(i) + one_n2(i) + one_q2(i) + one_q3(i) + one_q5(i) + one_d1(i) }
    println(n)
}
"#,
    );
}

/// A type and an expression making one from `i`.
type Kind = (&'static str, &'static str, &'static str);

const KINDS: &[Kind] = &[
    ("string", "String", "f\"a long enough text {i}\""),
    ("vec", "Vec<i64>", "#[i, 2, 3]"),
    ("strings", "Vec<String>", "#[f\"text {i}\", \"b\"]"),
    ("map", "Map<String, i64>", "{f\"key {i}\": i}"),
    ("row", "Row", "Row { s: f\"row text {i}\", v: #[i] }"),
    ("node", "Tree", "Tree::Node(f\"node text {i}\", i)"),
    (
        "choice",
        "Choice",
        "if i % 2 == 0 { Choice::A(#[i]) } else { Choice::B(f\"b {i}\") }",
    ),
    (
        "option",
        "Option<Row>",
        "Some(Row { s: f\"some text {i}\", v: #[i] })",
    ),
    ("option_vec", "Option<Vec<i64>>", "Some(#[i])"),
    (
        "result",
        "Result<Row, String>",
        "if i % 2 == 0 { Ok(Row { s: \"ok\", v: #[i] }) } else { Err(f\"error {i}\") }",
    ),
    ("tuple", "(i64, Vec<i64>)", "(i, #[i])"),
    ("pair", "[Vec<i64>; 2]", "[#[i], #[i, 1]]"),
    ("handle", "Owner", "Owner { s: f\"owner text {i}\" }"),
];

const KIND_TYPES: &str = r"
struct Row { s: String, v: Vec<i64> }
enum Tree { Leaf, Node(String, i64) }
enum Choice { A(Vec<i64>), B(String) }
struct Owner: Drop { s: String
    fn drop(&mut self) {} }
fn mk(i: i64) -> TYPE { MAKE }
";

/// Builds `KIND_TYPES` and `body` for each kind not in `skip`, and checks that
/// every tier prints the same and frees everything.
fn every_kind_agrees(test: &str, skip: &[&str], body: &str) {
    let kinds: Vec<Kind> = KINDS
        .iter()
        .copied()
        .filter(|(name, _, _)| !skip.contains(name))
        .collect();
    common::par_map_ordered(&kinds, |(name, ty, make)| {
        let program = format!("{KIND_TYPES}{body}")
            .replace("TYPE", ty)
            .replace("MAKE", make);
        same_on_every_tier(&format!("{test}_{name}"), &program);
    });
}

#[test]
fn a_field_of_a_drop_type_can_be_replaced_through_a_reference() {
    every_kind_agrees(
        "drop_field",
        &[],
        r#"
struct Holder: Drop { f: TYPE, n: i64
    fn refill(&mut self, i: i64) { self.f = mk(i) }
    fn local(&mut self, i: i64) { let v = mk(i)
        self.f = v
        self.n += 1 }
    fn arg(&mut self, v: TYPE) { self.f = v }
    fn take(&mut self, i: i64) -> TYPE { let old = self.f
        self.f = mk(i)
        old }
    fn maybe(&mut self, i: i64) -> i64 { if i % 2 == 0 { self.f = mk(i)
            return 1 }
        self.f = self.f
        0 }
    fn drop(&mut self) { self.n = 0 }
}
fn free(d: &mut Holder, i: i64) { d.f = mk(i) }
fn set(f: &mut TYPE, i: i64) { *f = mk(i) }
struct Outer { d: Holder }
fn one(i: i64, show: bool) {
    let mut d = Holder { f: mk(i), n: 0 }
    let e = d
    d.refill(i + 1)
    let a = e.f
    d.local(i + 3)
    let mut v = mk(i + 4)
    d.arg(v)
    v = mk(i + 5)
    let c = d.take(i + 6)
    let g = d.f
    let h = d.maybe(i) + d.maybe(i + 1)
    free(&mut d, i + 7)
    let j = d.f
    set(&mut d.f, i + 8)
    let k = e.f
    let mut o = Outer { d }
    o.d.f = mk(i + 9)
    d.f = o.d.f
    if show { println(f"{a:?} {v:?} {c:?} {g:?} {h} {j:?} {k:?} {e.f:?} {e.n}") }
}
fn main() { for i in 0..50 { one(i, i == 0 || i == 49) } }
"#,
    );
}

#[test]
fn a_parameter_stored_through_a_local_outlives_the_call() {
    every_kind_agrees(
        "stored_local",
        &[],
        r#"
struct P { f: TYPE }
struct O { p: P }
struct R { f: Vec<TYPE> }
struct D: Drop { f: TYPE
    fn drop(&mut self) {} }
enum E { A(TYPE) }
fn field(p: &mut P, v: TYPE) { let a = v
    p.f = a }
fn field_twice(p: &mut P, v: TYPE) { let b = v
    let mut a = b
    p.f = a
    p.f = a }
fn nested(o: &mut O, v: TYPE) { let a = v
    o.p.f = a }
fn whole(p: &mut P, v: TYPE) { let a = v
    *p = P { f: a } }
fn variant(e: &mut E, v: TYPE) { let a = v
    *e = E::A(a) }
fn items(r: &mut R, v: TYPE) { let a = v
    r.f[0] = a
    r.f.push(a)
    let _ = r.f.insert(0, a) }
fn pair(t: &mut (TYPE, i64), v: TYPE) { let a = v
    t.0 = a }
fn array(x: &mut [TYPE; 2], v: TYPE) { let a = v
    x[1] = a }
fn owned(d: &mut D, v: TYPE) { let a = v
    d.f = a }
fn replace(t: &mut TYPE, v: TYPE) { let a = v
    *t = a }
fn nested_field(i: i64) -> TYPE { let mut o = O { p: P { f: mk(0) } }
    nested(&mut o, mk(i))
    o.p.f }
fn element(i: i64) -> TYPE { let mut r = R { f: #[mk(0)] }
    items(&mut r, mk(i))
    r.f[2] }
fn array_element(i: i64) -> TYPE { let mut x = [mk(0), mk(1)]
    array(&mut x, mk(i))
    x[1] }
fn fill(i: i64) -> Vec<TYPE> {
    let mut p = P { f: mk(0) }
    field(&mut p, mk(i))
    let mut q = P { f: mk(0) }
    field_twice(&mut q, mk(i + 1))
    let mut w = P { f: mk(0) }
    whole(&mut w, mk(i + 2))
    let mut e = E::A(mk(0))
    variant(&mut e, mk(i + 3))
    let mut t = (mk(0), 1)
    pair(&mut t, mk(i + 4))
    let mut d = D { f: mk(0) }
    owned(&mut d, mk(i + 5))
    let mut r = mk(0)
    replace(&mut r, mk(i + 6))
    let held = match e { E::A(x) => x }
    #[p.f, q.f, w.f, held, t.0, d.f, r, nested_field(i + 7), element(i + 8), array_element(i + 9)]
}
fn main() { let mut all = #[]
    for i in 0..4 { all.push(fill(i * 10)) }
    let reused = (0..50).map(|i| mk(i + 1000)).collect()
    println(f"{all:?} {reused.len()}") }
"#,
    );
}

#[test]
fn an_element_of_a_fixed_array_can_be_replaced() {
    every_kind_agrees(
        "array_element",
        &["handle"],
        r#"
struct Holder { a: [TYPE; 2], n: i64 }
fn put(p: &mut [TYPE; 2], i: i64, v: TYPE) { p[i] = v }
fn field(h: &mut Holder, i: i64, v: TYPE) { h.a[i] = v
    h.n += 1 }
fn made(i: i64, mut v: TYPE) -> [TYPE; 2] { let mut a = [mk(1), mk(2)]
    a[i % 2] = v
    v = mk(9)
    a }
fn one(i: i64, show: bool) {
    let mut a = [mk(i), mk(i + 1)]
    a[1] = mk(i + 2)
    let b = a
    a[0] = b[1]
    a[1] = a[0]
    a[i % 2] = a[i % 2]
    let mut v = mk(i + 3)
    put(&mut a, 1, v)
    v = mk(i + 4)
    let mut h = Holder { a, n: 0 }
    field(&mut h, 0, v)
    h.a[1] = h.a[0]
    let c = h.a[0]
    for j in 0..2 { h.a[j] = mk(i + j) }
    let d = made(i, v)
    if show { println(f"{a:?} {b:?} {c:?} {v:?} {h:?} {d:?}") }
}
fn main() { for i in 0..50 { one(i, i < 2) } }
"#,
    );
}

#[test]
fn callbacks_take_optional_elements_by_value() {
    same_on_every_tier(
        "optional_elements",
        r"
struct Row { x: i64, v: Vec<i64> }
fn row(i: i64) -> Option<Row> { if i % 3 == 0 { None } else { Some(Row { x: i, v: #[i] }) } }
fn one(i: i64) -> i64 {
    let a = #[row(i), row(i + 1), row(i + 2)]
    let kept = a.fold(row(1), |acc, r| if r.is_some() { r } else { acc })
    let last = a.reduce(|acc, r| if r.is_some() { r } else { acc })
    let lazy = a.iter().map(|r| r).collect()
    let some = a.filter_map(|r| Some(r))
    let mut got = a.get(0).unwrap()
    got = None
    let first = match kept { Some(r) => r.x, None => 0 }
    let second = match last { Some(Some(r)) => r.x + r.v.len(), _ => 0 }
    first + second + lazy.len() + some.filter(|r| r.is_some()).len() + a.filter(|r| r.is_some()).len()
}
fn main() { let mut n = 0
    for i in 0..60 { n += one(i) }
    println(n) }
",
    );
}

#[test]
fn a_returned_element_outlives_the_vector_of_drop_values() {
    same_on_every_tier(
        "returned_drop_element",
        r#"
struct Owner: Drop { s: String
    fn drop(&mut self) { println(f"drop {self.s}") } }
fn tail(i: i64) -> Owner { let p = #[Owner { s: f"a{i}" }, Owner { s: f"b{i}" }]
    p[1] }
fn bound(i: i64) -> Owner { let p = #[Owner { s: f"c{i}" }, Owner { s: f"d{i}" }]
    let a = p[1]
    a }
fn branch(i: i64) -> Owner { let p = #[Owner { s: f"e{i}" }, Owner { s: f"f{i}" }]
    if i > 1 { p[1] } else { p[0] } }
fn main() { let a = tail(1)
    let b = bound(2)
    let c = branch(1)
    let d = branch(2)
    println(f"{a} {b} {c} {d}") }
"#,
    );
}

/// The program every table type runs: one stored in, read out of, replaced
/// in, and passed through an `Option` or a `Result`.
const TABLES_IN_CARRIERS: &str = r#"
use std::sync
struct Q { f: Option<TABLE>, n: i64 }
fn mk(i: i64) -> TABLE { MAKE }
fn mo(i: i64) -> Option<TABLE> { Some(mk(i)) }
fn rd(q: Q) -> i64 { if let Some(m) = q.f { m.len() } else { 0 } }
fn rs(q: &mut Q) { if let Some(m) = q.f { q.n += m.len() } }
fn get(q: Q) -> Option<TABLE> { q.f }
fn junk() -> i64 { let j = (0..20).map(|i| mk(i + 100)).collect()
    j.len() }
fn keep(q: &mut Q, m: TABLE) { q.f = Some(m) }
fn keepl(q: &mut Q, m: TABLE) { let a = m
    q.f = Some(a) }
fn pick(o: Option<TABLE>) -> TABLE { match o { Some(m) => m, None => mk(0) } }
fn pass(o: Option<TABLE>) -> Option<TABLE> { o }
fn tryit(o: Option<TABLE>) -> Option<i64> { let m = o?
    Some(m.len()) }
fn res(i: i64) -> Result<TABLE, String> { if i > 1 { Ok(mk(i)) } else { Err("no") } }
enum En { A(Option<TABLE>), B }
fn case_literal_read_twice() { let q = Q { f: Some(mk(1)), n: 0 }
    let a = rd(q)
    let z = junk()
    println(f"{a} {rd(q)} {q.f:?}") }
fn case_iflet_twice() { let q = Q { f: mo(1), n: 0 }
    if let Some(m) = q.f { println(m.len()) }
    let z = junk()
    if let Some(m) = q.f { println(f"{m}") } }
fn case_store_call() { let mut q = Q { f: None, n: 0 }
    q.f = mo(2)
    let z = junk()
    println(f"{q.f:?}") }
fn case_store_some() { let mut q = Q { f: None, n: 0 }
    let m = mk(3)
    q.f = Some(m)
    let z = junk()
    println(f"{q.f:?} {m}") }
fn case_mutate() { let mut q = Q { f: mo(1), n: 0 }
    let r = q
    if let Some(mut m) = q.f { WRITE_m
        q.f = Some(m) }
    let z = junk()
    println(f"{q.f.unwrap().len()} {r.f:?}") }
fn case_copy() { let q = Q { f: mo(1), n: 0 }
    let mut r = q
    r.f = mo(4)
    let z = junk()
    println(f"{q.f:?} {r.f:?}") }
fn case_unwrap() { let q = Q { f: mo(1), n: 0 }
    let a = q.f.unwrap()
    let z = junk()
    println(f"{a} {q.f:?}") }
fn case_mutself() { let mut q = Q { f: mo(1), n: 0 }
    rs(&mut q)
    rs(&mut q)
    let z = junk()
    println(f"{q}") }
fn case_getter() { let q = Q { f: mo(1), n: 0 }
    let a = get(q)
    let b = get(q)
    let z = junk()
    println(f"{a:?} {b:?} {q.f:?}") }
fn case_local() { let o = mo(1)
    let p = o
    if let Some(m) = o { println(m.len()) }
    let z = junk()
    println(f"{o:?} {p:?}") }
fn case_vec() { let mut v = #[mo(1), None]
    v[1] = mo(2)
    v[0] = v[1]
    let z = junk()
    println(f"{v:?}") }
fn case_structs() { let v = (0..3).map(|i| Q { f: mo(i), n: i }).collect()
    let w = v.filter(|q| q.n > 0)
    let z = junk()
    println(f"{v} {w}") }
fn case_keep() { let mut q = Q { f: None, n: 0 }
    let mut m = mk(3)
    keep(&mut q, m)
    WRITE_m
    let z = junk()
    println(f"{q.f:?} {m.len()}") }
fn case_keepl() { let mut q = Q { f: mo(1), n: 0 }
    let mut m = mk(3)
    keepl(&mut q, m)
    WRITE_m
    let z = junk()
    println(f"{q.f:?} {m.len()}") }
fn case_someloc() { let mut m = mk(1)
    let o = Some(m)
    WRITE_m
    let z = junk()
    println(f"{o:?} {m.len()}") }
fn case_mutpay() { let o = mo(1)
    if let Some(mut m) = o { WRITE_m
        println(m.len()) }
    let z = junk()
    println(f"{o:?}") }
fn case_mutunw() { let o = mo(1)
    let mut m = o.unwrap()
    WRITE_m
    let z = junk()
    println(f"{o:?} {m.len()}") }
fn case_pick() { let o = mo(1)
    let mut a = pick(o)
    WRITE_a
    let b = pick(None)
    let z = junk()
    println(f"{o:?} {a.len()} {b}") }
fn case_pass() { let o = mo(1)
    let p = pass(o)
    let z = junk()
    println(f"{o:?} {p:?} {tryit(o):?} {tryit(None):?}") }
fn case_res() { let a = res(1)
    let b = res(2)
    let mut v = #[a, b]
    v[0] = b
    v[1] = a
    v.push(b)
    let z = junk()
    println(f"{a:?} {b:?} {v:?}")
    if let Ok(m) = v[0] { println(m.len()) } }
fn case_arr() { let mut v = [mo(1), None]
    v[1] = mo(2)
    v[0] = v[1]
    let w = v
    v[1] = None
    let z = junk()
    println(f"{v:?} {w:?}") }
fn case_loop() { let mut o: Option<TABLE> = None
    for i in 0..5 { o = mo(i) }
    let mut p = o
    for i in 0..3 { if let Some(m) = p { p = Some(m) } }
    let z = junk()
    println(f"{o:?} {p:?}") }
fn case_unwrapor() { let a = mo(1).unwrap_or(mk(5))
    let n: Option<TABLE> = None
    let b = n.unwrap_or(mk(6))
    let o = mo(7)
    let d = o.unwrap_or(mk(8))
    let z = junk()
    println(f"{a} {b} {d} {o:?}") }
fn case_okor() { let a = mo(1).ok_or("x")
    let n: Option<TABLE> = None
    let b = n.ok_or("y")
    let z = junk()
    println(f"{a:?} {b:?} {a.ok():?}") }
fn case_mapmap() { let mut t = {1: mk(1)}
    t[2] = mk(2)
    let g = t.get(1)
    let h = t.remove(2)
    let z = junk()
    println(f"{g:?} {h:?} {t}")
    if let Some(m) = t.get(1) { println(m.len()) } }
fn case_mapopt() { let mut t = {1: mo(1)}
    t[2] = None
    t[1] = mo(3)
    let g = t[1]
    let z = junk()
    println(f"{g:?} {t}") }
fn case_chan() { let tx, rx = sync::channel(4)
    tx.send(mk(1))
    tx.send(mk(2))
    let a = rx.recv()
    let z = junk()
    println(f"{a:?}")
    if let Some(m) = rx.recv() { println(m) } }
fn case_tupleopt() { let t = (mo(1), 3)
    let u = t
    let a, b = t
    let z = junk()
    println(f"{u:?} {a:?} {b}") }
fn case_enumopt() { let e = En::A(mo(1))
    let g = e
    let z = junk()
    println(f"{e} {g}")
    match e { En::A(o) => println(f"{o:?}"), En::B => {} } }
fn case_clos() { let o = mo(1)
    let f = || o.is_some()
    let g = || match o { Some(m) => m.len(), None => 0 }
    let z = junk()
    println(f"{f()} {g()} {o:?}") }
fn main() { for _ in 0..2 {
    case_literal_read_twice()
    case_iflet_twice()
    case_store_call()
    case_store_some()
    case_mutate()
    case_copy()
    case_unwrap()
    case_mutself()
    case_getter()
    case_local()
    case_vec()
    case_structs()
    case_keep()
    case_keepl()
    case_someloc()
    case_mutpay()
    case_mutunw()
    case_pick()
    case_pass()
    case_res()
    case_arr()
    case_loop()
    case_unwrapor()
    case_okor()
    case_mapmap()
    case_mapopt()
    case_chan()
    case_tupleopt()
    case_enumopt()
    case_clos()
} }
"#;

#[test]
fn a_table_in_an_option_or_a_result_is_shared_and_freed_once() {
    let tables = [
        (
            "map",
            "Map<String, i64>",
            "{f\"key number {i}\": i}",
            "{}[\"more\"] = 1",
        ),
        ("set", "Set<i64>", "#{i}", "let _ = {}.insert(77)"),
        (
            "deque",
            "Deque<i64>",
            "Deque::from([i, 1])",
            "{}.push_back(7)",
        ),
        (
            "heap",
            "MinHeap<i64>",
            "MinHeap::from([i, 1])",
            "{}.push(7)",
        ),
    ];
    common::par_map_ordered(&tables, |(name, ty, make, write)| {
        let text = TABLES_IN_CARRIERS
            .replace("TABLE", ty)
            .replace("MAKE", make)
            .replace("WRITE_m", &write.replace("{}", "m"))
            .replace("WRITE_a", &write.replace("{}", "a"));
        same_on_every_tier(&format!("carried_{name}"), &text);
    });
}

#[test]
fn an_element_returned_out_of_a_local_collection_outlives_it() {
    let program = r#"
struct Row { s: String, v: Vec<i64> }
fn f1(i: i64) -> Option<String> { let r = #[Some(f"a long enough text {i}"), None]
    r[0] }
fn f2(i: i64) -> Option<Vec<i64>> { let r = #[Some(#[i, i]), None]
    r[0] }
fn f3(i: i64) -> Option<Map<i64, i64>> { let r = #[Some({i: i}), None]
    r[0] }
fn f4(i: i64) -> Option<Row> { let r = #[Some(Row { s: f"long text here {i}", v: #[i, i] }), None]
    r[0] }
fn f5(i: i64) -> Result<Vec<i64>, String> { let r = #[Ok(#[i, i]), Err("x")]
    if i > 1 { r[0] } else { r[1] } }
fn f6(i: i64) -> Option<Vec<i64>> { let r = #[Some(#[i, i]), None]
    let a = r[0]
    a }
fn f7(i: i64) -> Option<Vec<i64>> { let r = #[Some(#[i, i]), None]
    r.first().unwrap() }
fn f8(i: i64) -> Option<String> { let m = {1: Some(f"a long enough text {i}")}
    m[1] }
fn f9(i: i64) -> Option<Vec<i64>> { let r = #[Some(#[i, i]), None]
    for x in r { if x.is_some() { return x } }
    None }
fn jk() -> i64 { let a = (0..30).map(|i| f"aaaaaaaaaaaaaaaaaaaa {i}").collect()
    let b = (0..30).map(|i| #[i, i]).collect()
    a.len() + b.len() }
fn main() { let a = (f1(1), f2(2), f3(3), f4(4), f5(5), f5(1), f6(6), f7(7), f8(8), f9(9))
    let j = jk()
    println(f"{a} {j}") }
"#;
    let tables = [
        ("map", "Map<i64, i64>", "{i: i}"),
        ("set", "Set<i64>", "#{i}"),
        ("deque", "Deque<i64>", "Deque::from([i])"),
        ("heap", "MinHeap<i64>", "MinHeap::from([i])"),
    ];
    common::par_map_ordered(&tables, |(name, ty, make)| {
        let text = program
            .replace("Map<i64, i64>", ty)
            .replace("Some({i: i})", &format!("Some({make})"));
        same_on_every_tier(&format!("returned_{name}"), &text);
    });
}

#[test]
fn a_replaced_enum_parameter_leaves_the_callers_value_alone() {
    let recursive = r#"
enum Tree { Leaf, Node(String, i64), Two(Tree, Tree) }
fn mk(i: i64) -> Tree { Tree::Node(f"node text {i}", i) }
fn num(v: Tree) -> i64 { match v { Tree::Node(s, n) => n + s.len(), Tree::Leaf => 0, Tree::Two(a, b) => num(a) } }
fn r1(i: i64) -> i64 { let mut a = mk(1)
    let mut b = mk(i)
    a = b
    b = mk(9)
    num(a) }
fn p2(v: Tree) -> Tree { let a = v
    a }
fn r2(i: i64) -> i64 { let v = mk(i)
    num(p2(v)) + num(v) }
fn p3(mut v: Tree) -> Tree { let a = v
    v = mk(9)
    a }
fn r3(i: i64) -> i64 { let v = mk(i)
    num(p3(v)) + num(v) }
fn p4(mut v: Tree) -> Tree { v = mk(9)
    v }
fn r4(i: i64) -> i64 { let v = mk(i)
    num(p4(v)) + num(v) }
fn p5(mut v: Tree) -> i64 { v = mk(9)
    3 }
fn r5(i: i64) -> i64 { let v = mk(i)
    p5(v) + num(v) }
fn p6(v: Tree) -> Tree { let mut a = mk(1)
    a = v
    a }
fn r6(i: i64) -> i64 { let v = mk(i)
    num(p6(v)) + num(v) }
fn p7(mut v: Tree) -> i64 { let w = v
    for k in 0..3 { v = mk(k) }
    num(w) + num(v) }
fn r7(i: i64) -> i64 { let v = mk(i)
    p7(v) + num(v) }
fn set(t: &mut Tree) { *t = mk(4) }
fn p8(mut v: Tree) -> Tree { let w = v
    set(&mut v)
    if num(v) > 3 { v = mk(6) }
    w }
fn r8(i: i64) -> i64 { let v = mk(i)
    num(p8(v)) + num(v) }
fn main() { let mut n = 0
    for i in 0..2000 { n += r1(i) + r2(i) + r3(i) + r4(i) + r5(i) + r6(i) + r7(i) + r8(i) }
    println(n) }
"#;
    let flat = recursive
        .replace(", Two(Tree, Tree)", "")
        .replace(", Tree::Two(a, b) => num(a)", "");
    same_on_every_tier("replaced_parameter_recursive", recursive);
    same_on_every_tier("replaced_parameter_flat", &flat);
}

/// `text` with each `MK(a)` and `RD(a)` replaced by `make` and `read` applied
/// to `a`, and `TY` by `ty`.
fn expand(text: &str, ty: &str, make: &str, read: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = [rest.find("MK("), rest.find("RD(")]
        .into_iter()
        .flatten()
        .min()
    {
        let template = if rest[at..].starts_with("MK(") {
            make
        } else {
            read
        };
        let start = at + 3;
        let mut depth = 1;
        let len = rest[start..]
            .find(|c| {
                depth += i32::from(c == '(') - i32::from(c == ')');
                depth == 0
            })
            .expect("balanced call");
        let arg = expand(&rest[start..start + len], ty, make, read);
        out.push_str(&rest[..at]);
        out.push('(');
        out.push_str(&template.replace('@', &arg));
        out.push(')');
        rest = &rest[start + len + 1..];
    }
    out.push_str(rest);
    out.replace("TY", ty)
}

/// Each type with its imports, its helpers, its spelling, how to make one from
/// a number, and how to read a number back.
const REPLACEABLE: &[(&str, &str, &str, &str, &str, &str)] = &[
    (
        "frozen",
        r"",
        r"",
        r"Frozen<Row>",
        r"Frozen::new(Row { n: @, v: #[@] })",
        r"@.n + @.v.len()",
    ),
    (
        "frozenint",
        r"",
        r"",
        r"Frozen<i64>",
        r"Frozen::new(@)",
        r"@.get()",
    ),
    (
        "cell",
        r"use std::sync
",
        r"",
        r"sync::MutexCell<i64>",
        r"sync::MutexCell::new(@)",
        r"@.get()",
    ),
    (
        "cellrow",
        r"use std::sync
",
        r"",
        r"sync::MutexCell<Row>",
        r"sync::MutexCell::new(Row { n: @, v: #[@] })",
        r"@.get().n",
    ),
    (
        "atomic",
        r"use std::sync
",
        r"",
        r"sync::AtomicI64",
        r"sync::AtomicI64::new(@)",
        r"@.load()",
    ),
    (
        "builder",
        r"use std::bytes
",
        r#"fn mkb(i: i64) -> bytes::Builder { let mut b = bytes::Builder::new()
 for _ in 0..i { b.write("x") }
 b }
"#,
        r"bytes::Builder",
        r"mkb(@)",
        r"@.len()",
    ),
    (
        "pattern",
        r"use std::regex
",
        r#"fn mkp(i: i64) -> regex::Pattern { if i == 5 { regex::compile("a5") } else { regex::compile("b") } }
"#,
        r"regex::Pattern",
        r"mkp(@)",
        r#"(if @.is_match("a5") { 1 } else { 0 })"#,
    ),
    (
        "dropty",
        r"",
        r"",
        r"D",
        r"D { n: @, v: #[@] }",
        r"@.n + @.v.len()",
    ),
    (
        "set",
        r"",
        r"",
        r"Set<i64>",
        r"#{@, 77}",
        r"@.len() + (if @.contains(5) { 10 } else { 0 })",
    ),
    (
        "queue",
        r"",
        r"",
        r"Queue<i64>",
        r"Queue::from([@, 7])",
        r"@.len() + @.peek().unwrap()",
    ),
    (
        "heap",
        r"",
        r"",
        r"MinHeap<i64>",
        r"MinHeap::from([@, 70])",
        r"@.len() + @.peek().unwrap()",
    ),
    ("map", r"", r"", r"Map<i64, i64>", r"{1: @}", r"@[1]"),
    ("vec", r"", r"", r"Vec<i64>", r"#[@]", r"@[0]"),
    (
        "string",
        r"",
        r"",
        r"String",
        r#"f"a long text to count {@}""#,
        r"@.len()",
    ),
    ("row", r"", r"", r"Row", r"Row { n: @, v: #[@] }", r"@.n"),
    ("tree", r"", r"", r"T", r"T::N(@, T::L)", r"@.num()"),
    (
        "json",
        r"use std::encoding::json
",
        r"",
        r"json::Value",
        r#"json::parse(f"{@}").unwrap()"#,
        r"@.as_i64().unwrap()",
    ),
    (
        "err",
        r"use std::errors
",
        r"",
        r"errors::Error",
        r#"errors::new(f"text {@}")"#,
        r"@.message().len()",
    ),
    (
        "resp",
        r"use std::http
",
        r"",
        r"http::Response",
        r#"http::Response::text(@ as i64 + 200, "x")"#,
        r"@.status as i64",
    ),
    (
        "tx",
        r"use std::sync
",
        r"fn mkrx(i: i64) -> sync::Receiver<i64> { let tx, rx = sync::channel(64)
 for k in 0..20 { tx.send(i + k) }
 rx }
",
        r"sync::Receiver<i64>",
        r"mkrx(@)",
        r"@.recv().unwrap()",
    ),
];

/// Replaces a value through a `&mut` parameter, in every place one can lie.
const REPLACED_THROUGH_REFERENCE: &str = r"
struct Row { n: i64, v: Vec<i64> }
struct D { n: i64, v: Vec<i64> }
impl Drop for D { fn drop(&mut self) { } }
enum T { L, N(i64, T) }
impl T { fn num(self) -> i64 { match self { T::N(a, b) => a, T::L => 0 } } }
struct Q { f: TY, n: i64 }
fn set(f: &mut TY, i: i64) { *f = MK(i) }
fn par(f: &mut TY, v: TY) { *f = v }
fn both(f: &mut TY, i: i64) -> i64 { let a = RD(f)
    *f = MK(i)
    a + RD(f) }
fn fwd(f: &mut TY, i: i64) -> i64 { let a = RD(f)
    set(f, i)
    a * 10 + RD(f) }
fn cond(f: &mut TY, i: i64) { if i % 2 == 0 { *f = MK(i) } }
fn copy(f: &mut TY) -> TY { *f }
fn inq(q: &mut Q, i: i64) -> i64 { q.f = MK(i)
    set(&mut q.f, i + 1)
    RD(q.f) }
fn case_set() { let mut a = MK(1)
 let b = a
 set(&mut a, 5)
 println(RD(a))
 println(RD(b)) }
fn case_par() { let mut a = MK(1)
 let b = MK(2)
 par(&mut a, b)
 println(RD(a))
 println(RD(b)) }
fn case_both() { let mut a = MK(1)
 println(both(&mut a, 5))
 println(RD(a)) }
fn case_fwd() { let mut a = MK(1)
 println(fwd(&mut a, 5))
 println(RD(a)) }
fn case_cond() { let mut a = MK(1)
 for i in 2..6 { cond(&mut a, i) }
 println(RD(a)) }
fn case_copy() { let mut a = MK(1)
 let c = copy(&mut a)
 set(&mut a, 3)
 println(RD(c))
 println(RD(a)) }
fn case_field() { let mut q = Q { f: MK(1), n: 2 }
 println(inq(&mut q, 5))
 set(&mut q.f, 8)
 println(RD(q.f)) }
fn case_elem() { let mut v = #[MK(1), MK(2)]
 set(&mut v[1], 5)
 println(RD(v[1]))
 println(RD(v[0])) }
fn case_arr() { let mut v = [MK(1), MK(2)]
 set(&mut v[0], 5)
 println(RD(v[1]))
 println(RD(v[0])) }
fn case_clos() { let mut a = MK(1)
 let g = |i| a = MK(i)
 g(5)
 println(RD(a)) }
fn case_loop() { let mut a = MK(1)
 for i in 0..4 { set(&mut a, i + 2)
 let z = RD(a) }
 println(RD(a)) }
fn main() { for _ in 0..2 {
    case_set()
    case_par()
    case_both()
    case_fwd()
    case_cond()
    case_copy()
    case_field()
    case_elem()
    case_arr()
    case_clos()
    case_loop()
} }
";

#[test]
fn a_value_replaced_through_a_reference_reaches_the_callers_variable() {
    common::par_map_ordered(REPLACEABLE, |&(name, imports, helpers, ty, make, read)| {
        let body = format!("{helpers}{REPLACED_THROUGH_REFERENCE}");
        let text = format!("{imports}{}", expand(&body, ty, make, read));
        same_on_every_tier(&format!("replaced_{name}"), &text);
    });
}

const OPTION_THROUGH_REFERENCE: &str = r#"
struct Row { n: i64, v: Vec<i64> }
struct Dd: Drop { n: i64
    fn drop(&mut self) {} }
enum T { L, N(i64, T) }
impl T { fn num(self) -> i64 { match self { T::N(a, b) => a, T::L => 0 } } }
fn mk(i: i64) -> TYPE { MAKE }
fn h(f: &mut Option<TYPE>) -> i64 { let v = f.unwrap()
    READ }
fn g(f: &mut Option<TYPE>) -> Option<TYPE> { *f }
fn t_unwrap(f: &mut Option<TYPE>) -> i64 { let v = f.unwrap()
    READ }
fn o_unwrap(i: i64) { let mut a = Some(mk(i))
    let k = a
    let r = t_unwrap(&mut a)
    println(r)
    println(a.is_some())
    let v = k.unwrap()
    println(READ) }
fn t_unwrapor(f: &mut Option<TYPE>) -> i64 { let v = f.unwrap_or(mk(3))
    READ }
fn o_unwrapor(i: i64) { let mut a = Some(mk(i))
    let k = a
    let r = t_unwrapor(&mut a)
    println(r)
    println(a.is_some())
    let v = k.unwrap()
    println(READ) }
fn t_expect(f: &mut Option<TYPE>) -> i64 { let v = f.expect("x")
    READ }
fn o_expect(i: i64) { let mut a = Some(mk(i))
    let k = a
    let r = t_expect(&mut a)
    println(r)
    println(a.is_some())
    let v = k.unwrap()
    println(READ) }
fn t_let(f: &mut Option<TYPE>) -> i64 { let o = *f
    let v = o.unwrap()
    READ }
fn o_let(i: i64) { let mut a = Some(mk(i))
    let k = a
    let r = t_let(&mut a)
    println(r)
    println(a.is_some())
    let v = k.unwrap()
    println(READ) }
fn t_match(f: &mut Option<TYPE>) -> i64 { match *f { Some(v) => READ, None => 0 } }
fn o_match(i: i64) { let mut a = Some(mk(i))
    let k = a
    let r = t_match(&mut a)
    println(r)
    println(a.is_some())
    let v = k.unwrap()
    println(READ) }
fn t_matchr(f: &mut Option<TYPE>) -> i64 { match f { Some(v) => READ, None => 0 } }
fn o_matchr(i: i64) { let mut a = Some(mk(i))
    let k = a
    let r = t_matchr(&mut a)
    println(r)
    println(a.is_some())
    let v = k.unwrap()
    println(READ) }
fn t_iflet(f: &mut Option<TYPE>) -> i64 { if let Some(v) = *f { READ } else { 0 } }
fn o_iflet(i: i64) { let mut a = Some(mk(i))
    let k = a
    let r = t_iflet(&mut a)
    println(r)
    println(a.is_some())
    let v = k.unwrap()
    println(READ) }
fn t_letelse(f: &mut Option<TYPE>) -> i64 { let Some(v) = *f else { return 0 }
    READ }
fn o_letelse(i: i64) { let mut a = Some(mk(i))
    let k = a
    let r = t_letelse(&mut a)
    println(r)
    println(a.is_some())
    let v = k.unwrap()
    println(READ) }
fn t_thenset(f: &mut Option<TYPE>) -> i64 { let v = f.unwrap()
    *f = None
    READ }
fn o_thenset(i: i64) { let mut a = Some(mk(i))
    let k = a
    let r = t_thenset(&mut a)
    println(r)
    println(a.is_some())
    let v = k.unwrap()
    println(READ) }
fn t_thensome(f: &mut Option<TYPE>) -> i64 { let v = f.unwrap()
    *f = Some(mk(8))
    READ }
fn o_thensome(i: i64) { let mut a = Some(mk(i))
    let k = a
    let r = t_thensome(&mut a)
    println(r)
    println(a.is_some())
    let v = k.unwrap()
    println(READ) }
fn t_map(f: &mut Option<TYPE>) -> i64 { let r = f.map(|v| READ)
    r.unwrap() }
fn o_map(i: i64) { let mut a = Some(mk(i))
    let k = a
    let r = t_map(&mut a)
    println(r)
    println(a.is_some())
    let v = k.unwrap()
    println(READ) }
fn t_isome(f: &mut Option<TYPE>) -> i64 { if f.is_some() { 1 } else { 0 } }
fn o_isome(i: i64) { let mut a = Some(mk(i))
    let k = a
    let r = t_isome(&mut a)
    println(r)
    println(a.is_some())
    let v = k.unwrap()
    println(READ) }
fn t_take(f: &mut Option<TYPE>) -> i64 { let o = *f
    *f = None
    match o { Some(v) => READ, None => 0 } }
fn o_take(i: i64) { let mut a = Some(mk(i))
    let k = a
    let r = t_take(&mut a)
    println(r)
    println(a.is_some())
    let v = k.unwrap()
    println(READ) }
fn t_okor(f: &mut Option<TYPE>) -> i64 { let v = f.ok_or("no").unwrap()
    READ }
fn o_okor(i: i64) { let mut a = Some(mk(i))
    let k = a
    let r = t_okor(&mut a)
    println(r)
    println(a.is_some())
    let v = k.unwrap()
    println(READ) }
fn t_andthen(f: &mut Option<TYPE>) -> i64 { let v = f.and_then(|v| Some(v)).unwrap()
    READ }
fn o_andthen(i: i64) { let mut a = Some(mk(i))
    let k = a
    let r = t_andthen(&mut a)
    println(r)
    println(a.is_some())
    let v = k.unwrap()
    println(READ) }
fn t_orelse(f: &mut Option<TYPE>) -> i64 { let v = f.or(Some(mk(2))).unwrap()
    READ }
fn o_orelse(i: i64) { let mut a = Some(mk(i))
    let k = a
    let r = t_orelse(&mut a)
    println(r)
    println(a.is_some())
    let v = k.unwrap()
    println(READ) }
fn t_filter(f: &mut Option<TYPE>) -> i64 { let o = f.filter(|v| READ > 100)
    if o.is_some() { 1 } else { 0 } }
fn o_filter(i: i64) { let mut a = Some(mk(i))
    let k = a
    let r = t_filter(&mut a)
    println(r)
    println(a.is_some())
    let v = k.unwrap()
    println(READ) }
fn t_filter2(f: &mut Option<TYPE>) -> i64 { let o = f.filter(|v| READ < 100)
    let v = o.unwrap()
    READ }
fn o_filter2(i: i64) { let mut a = Some(mk(i))
    let k = a
    let r = t_filter2(&mut a)
    println(r)
    println(a.is_some())
    let v = k.unwrap()
    println(READ) }
fn t_fwd(f: &mut Option<TYPE>) -> i64 { let a = h(f)
    let v = f.unwrap()
    a + READ }
fn o_fwd(i: i64) { let mut a = Some(mk(i))
    let k = a
    let r = t_fwd(&mut a)
    println(r)
    println(a.is_some())
    let v = k.unwrap()
    println(READ) }
fn t_ret(f: &mut Option<TYPE>) -> i64 { let o = g(f)
    let v = o.unwrap()
    READ }
fn o_ret(i: i64) { let mut a = Some(mk(i))
    let k = a
    let r = t_ret(&mut a)
    println(r)
    println(a.is_some())
    let v = k.unwrap()
    println(READ) }
fn main() { for i in 1..4 {
    o_unwrap(i)
    o_unwrapor(i)
    o_expect(i)
    o_let(i)
    o_match(i)
    o_matchr(i)
    o_iflet(i)
    o_letelse(i)
    o_thenset(i)
    o_thensome(i)
    o_map(i)
    o_isome(i)
    o_take(i)
    o_okor(i)
    o_andthen(i)
    o_orelse(i)
    o_filter(i)
    o_filter2(i)
    o_fwd(i)
    o_ret(i)
} }
"#;

#[test]
fn an_option_read_through_a_reference_keeps_its_payload() {
    let program = OPTION_THROUGH_REFERENCE;
    let payloads = [
        ("vec", r"Vec<i64>", r"#[i, i]", r"v[0]"),
        ("str", r"String", r#"f"some longer text {i}""#, r"v.len()"),
        ("row", r"Row", r"Row { n: i, v: #[i] }", r"v.n + v.v[0]"),
        ("map", r"Map<i64, i64>", r"{1: i}", r"v[1]"),
        ("tree", r"T", r"T::N(i, T::L)", r"v.num()"),
        (
            "frozen",
            r"Frozen<Row>",
            r"Frozen::new(Row { n: i, v: #[i] })",
            r"v.n",
        ),
        ("drop", r"Dd", r"Dd { n: i }", r"v.n"),
        ("int", r"i64", r"i", r"v"),
    ];
    common::par_map_ordered(&payloads, |(name, ty, make, read)| {
        let text = program
            .replace("TYPE", ty)
            .replace("MAKE", make)
            .replace("READ", read);
        same_on_every_tier(&format!("option_reference_{name}"), &text);
    });
}

const ENUM_PAYLOADS: &str = r"
use std::sync
struct RM { m: Map<String, i64>, n: i64 }
struct D: Drop { m: Map<i64, i64>
    fn drop(&mut self) { } }
fn mkf(i: i64) -> Fn(i64) -> i64 { |k| k + i }
ENUM
struct H { e: E, n: i64 }
fn mk(i: i64) -> TYPE { MAKE }
fn rd(e: E) -> i64 { match e { E::A(x) => READ, _ => 0 } }
fn put(p: &mut E, v: TYPE) { *p = E::A(v) }
fn out(e: E) -> TYPE { match e { E::A(x) => x, _ => mk(1) } }
fn fill(i: i64) -> TYPE { let mut p = E::A(mk(0))
    let v = mk(i)
    put(&mut p, v)
    out(p) }
fn one(i: i64) -> i64 { let v = mk(3)
    let mut e = E::A(v)
    let f = e
    e = E::A(mk(3))
    let g = #[e, f, E::B]
    let h = H { e: f, n: 1 }
    let x = fill(3)
    let j = (0..20).map(|k| mk(k)).collect()
    let a = READ
    let mut m = {1: e}
    m[2] = f
    put(&mut e, mk(3))
    a + rd(e) + rd(f) + rd(g[0]) + rd(g[1]) + rd(h.e) + rd(m[1]) + rd(m[2]) + j.len() MORE }
fn main() { let mut n = 0
    for i in 0..40 { n += one(i) }
    println(n) }
";

#[test]
fn an_enum_owns_the_payload_it_holds() {
    let program = ENUM_PAYLOADS;
    let payloads = [
        (
            "map",
            r"Map<String, i64>",
            r#"{f"key {i}": i}"#,
            r#"x[f"key {3}"]"#,
        ),
        ("set", r"Set<i64>", r"#{i, 50}", r"x.len()"),
        ("deque", r"Deque<i64>", r"Deque::from([i, 2])", r"x.len()"),
        (
            "heap",
            r"MinHeap<i64>",
            r"MinHeap::from([i, 9])",
            r"x.len()",
        ),
        ("vec", r"Vec<i64>", r"#[i, 1]", r"x[0]"),
        (
            "optmap",
            r"Option<Map<String, i64>>",
            r#"Some({f"key {i}": i})"#,
            r"x.unwrap().len()",
        ),
        (
            "rowmap",
            r"RM",
            r#"RM { m: {f"key {i}": i}, n: i }"#,
            r"x.m.len()",
        ),
        ("tup", r"(Map<i64, i64>, i64)", r"({i: i}, i)", r"x.0.len()"),
        (
            "frozen",
            r"Frozen<Vec<i64>>",
            r"Frozen::new(#[i])",
            r"x.get().len()",
        ),
        ("vecmap", r"Vec<Map<i64, i64>>", r"#[{i: i}]", r"x[0].len()"),
        ("drop", r"D", r"D { m: {i: i} }", r"x.m.len()"),
        (
            "cell",
            r"sync::MutexCell<i64>",
            r"sync::MutexCell::new(i)",
            r"x.get()",
        ),
        ("fn", r"Fn(i64) -> i64", r"mkf(i)", r"x(1)"),
    ];
    let shapes = [
        ("flat", "enum E { A(TY), B }", ""),
        (
            "recursive",
            "enum E { A(TY), B, R(E, E) }",
            "+ (match E::R(e, f) { E::R(a, b) => rd(a) + rd(b), _ => 0 })",
        ),
        (
            "inline",
            "enum E { A(TY), B, C(E, TY) }",
            "+ (match E::C(e, v) { E::C(a, x) => rd(a) + READ, _ => 0 })",
        ),
    ];
    let cases: Vec<(String, String)> = payloads
        .iter()
        .flat_map(|(name, ty, make, read)| {
            shapes.iter().map(move |(shape, declared, more)| {
                let text = program
                    .replace("MORE", more)
                    .replace("ENUM", declared)
                    .replace("TYPE", ty)
                    .replace("TY", ty)
                    .replace("MAKE", make)
                    .replace("READ", read);
                (format!("payload_{name}_{shape}"), text)
            })
        })
        .collect();
    common::par_map_ordered(&cases, |(name, text)| same_on_every_tier(name, text));
}

const PRINT_AND_COMPARE: &[(&str, &str)] = &[
    (
        "frozen_values",
        r#"#[derive(PartialOrd, Ord)]
struct Row { n: i64, v: Vec<i64> }
struct H { f: Frozen<Row>, n: i64 }
enum E { A(Frozen<Row>), B }
#[derive(PartialOrd, Ord)]
struct O { f: Frozen<Row>, n: i64 }
fn fz(i: i64) -> Frozen<Row> { Frozen::new(Row { n: i, v: #[2] }) }
fn main() { let f = fz(1)
    let g = fz(1)
    let k = fz(2)
    println(f"{f == g} {f == k} {f != k} {f < k}")
    println(f"{#[f] == #[g]} {#[f] == #[k]} {(f, 1) == (g, 1)} {(f, 1) == (k, 1)} {Some(f) == Some(g)}")
    println(#[f].contains(g))
    println(f"{H { f, n: 1 } == H { f: g, n: 1 }} {H { f, n: 1 } == H { f: k, n: 1 }} {E::A(f) == E::A(g)} {E::A(f) == E::A(k)} {E::A(f) == E::B}")
    println(f"{O { f, n: 1 } < O { f: k, n: 0 }} {O { f: k, n: 1 } < O { f, n: 0 }}")
    let mut xs = #[O { f: k, n: 1 }, O { f, n: 2 }]
    xs.sort()
    println(xs)
    println(f"{Frozen::new(#[1, 2]) == Frozen::new(#[1, 2])} {#[Frozen::new(3)] == #[Frozen::new(3)]} {#[Frozen::new("a")] == #[Frozen::new("b")]}")
    let d = Deque::from([f])
    println(f"{d} {E::A(f)} {H { f, n: 2 }}")
    println(#[f].join(", ")) }
"#,
    ),
    (
        "drop_order",
        r#"struct Own: Drop { s: i64
    fn drop(&mut self) { println(f"drop {self.s}") } }
fn f() { let a = [Own { s: 1 }, Own { s: 2 }]
    { let b = [Own { s: 3 }]
      println("inner") }
    println("end f") }
fn g() { let a = #[Own { s: 4 }]
    { let b = (Own { s: 5 }, 1)
      println("inner") }
    println("end g") }
fn main() { f()
    println("main")
    g()
    println("main2")
    h()
    println("main3") }
struct Z { a: [Own; 2], n: i64 }
fn mk(i: i64) -> Own { Own { s: i } }
fn h() { let z = Z { a: [mk(10), mk(11)], n: 0 }
    { let b = z.a
      println("inner2") }
    let m = {1: mk(12)}
    { let v = #[[mk(14)], [mk(15)]]
      println("inner3") }
    let k = [mk(16); 2]
    for x in [mk(17), mk(18)] { println(x.s) }
    println(f"{[mk(19)]}")
    println("end h") }
"#,
    ),
    (
        "deque_text",
        r#"fn main() { let d = Deque::from(["a", "b"])
    println(f"{d} {Deque::from([1.5])} {Stack::from(["x"])} {Queue::from([#[1]])} {MinHeap::from([2.5])} {Set::from(["q"])}")
    let mut e = Deque::new()
    e.push_back("z")
    println(e) }
"#,
    ),
    (
        "callable_references",
        r#"fn mk(i: i64) -> Fn(i64) -> i64 { |x| x + i }
fn set(f: &mut Fn(i64) -> i64, i: i64) { *f = mk(i) }
fn run(f: &mut Fn(i64) -> i64) -> i64 { f(3) }
fn both(f: &mut Fn(i64) -> i64) -> i64 { let a = f(1)
    *f = mk(50)
    a + f(1) }
fn apply(g: Fn(&mut i64), n: &mut i64) { g(n) }
enum T { L, N(i64, T) }
fn grow(t: &mut T) { *t = T::N(5, T::L) }
fn via(g: Fn(&mut T), t: &mut T) { g(t) }
fn main() { let mut a = mk(1)
    let b = a
    println(run(&mut a))
    set(&mut a, 10)
    println(f"{a(1)} {b(1)} {run(&mut a)} {both(&mut a)} {a(0)}")
    let mut n = 4
    apply(|k| *k += 2, &mut n)
    println(n)
    let mut t = T::L
    via(grow, &mut t)
    println(f"{t}")
    let mut g = grow
    two(&mut g, &mut t)
    println(f"{t}")
    let mut s = "a"
    vs(setr, &mut s)
    println(s) }
fn two(g: &mut Fn(&mut T), t: &mut T) { g(t)
    *g = |x| *x = T::N(9, T::L)
    g(t) }
fn setr(r: &mut String) { *r = f"{r}!" }
fn vs(g: Fn(&mut String), s: &mut String) { g(s) }
"#,
    ),
    (
        "map_option_insert",
        r#"struct Row { s: String, v: Vec<i64> }
fn mk(i: i64) -> Option<Row> { Some(Row { s: f"hello there my good friend {i}", v: #[i] }) }
fn put(p: &mut Map<i64, Option<Row>>, v: Option<Row>) { p.insert(2, v) }
fn put2(p: &mut Map<i64, Option<Row>>, v: Option<Row>) { p[2] = v }
fn a1() -> i64 { let mut p = {1: mk(0)}
    put(&mut p, mk(1))
    p.len() }
fn a2() -> i64 { let mut p = {1: mk(0)}
    put2(&mut p, mk(1))
    p.len() }
fn a3() -> i64 { let mut p = {1: mk(0)}
    let v = mk(2)
    p.insert(3, v)
    p[4] = v
    p.len() }
fn a4() -> i64 { let mut p = {1: mk(0)}
    let k = p[1]
    if k.is_some() { 1 } else { 0 } }
fn main() { println(f"{a1()} {a2()} {a3()} {a4()}") }
"#,
    ),
    (
        "stored_handles",
        r#"use std::{errors, sync}
fn d1() -> i64 { let mut v = #[errors::new("one longer text")]
    v[0].message().len() }
fn d2() -> i64 { let mut v = #[errors::new("one longer text")]
    v[0] = errors::new("long other text")
    v.len() }
fn d3() -> i64 { let mut v = #[errors::new("one longer text")]
    let e = errors::new("long other text")
    v[0] = e
    e.message().len() }
fn d4() -> i64 { let mut v = #[errors::new("one longer text"), errors::new("longer text")]
    let a = v.pop()
    v.len() }
fn d5() -> i64 { let mut m = {1: errors::new("one longer text")}
    m[1] = errors::new("another text")
    m.len() }
fn d6() -> i64 { let mut e = errors::new("one longer text")
    e = errors::new("another text")
    e.message().len() }
fn main() { println(f"{d1()} {d2()} {d3()} {d4()} {d5()} {d6()} {d7()} {d8()} {d9()} {e1()} {e2()} {e3()} {e4()} {e5()} {e6()} {e7()} {e8()}") }
enum T { L, N(i64, T) }
fn d7() -> i64 { let m = {1: sync::MutexCell::new(4)}
    m[1].get() }
fn d8() -> i64 { let m = {"a": #{1, 2}}
    m["a"].len() }
fn d9() -> i64 { let m = {"a": T::N(3, T::L)}
    match m["a"] { T::N(a, b) => a, T::L => 0 } }
fn e1() -> i64 { let m = {"a": Deque::from([1, 2])}
    m["a"].len() }
fn e2() -> i64 { let m = {"a": Frozen::new(#[1, 2, 3])}
    m["a"].get().len() }
fn e3() -> i64 { let m = {"a": |x: i64| x + 1}
    let f = m["a"]
    f(2) }
fn e4() -> i64 { let m = {"a": MinHeap::from([4, 2])}
    m["a"].len() }
fn e5() -> i64 { let o = Some(#[3]).filter(|v| v.len() > 3)
    if o.is_some() { 1 } else { 0 } }
fn e6() -> i64 { let o = Some(#[3]).filter(|v| v.len() > 0)
    o.unwrap()[0] }
fn e7() -> i64 { let a: Option<Vec<i64>> = Some(#[3])
    a.or_else(|| Some(#[4])).unwrap()[0] }
fn e8() -> i64 { let a = {"x": errors::new("one longer text")}
    a["x"].message().len() }
"#,
    ),
    (
        "option_in_enum",
        r#"enum E { A(Option<Map<String, i64>>), B, R(E, E) }
fn mk(i: i64) -> Option<Map<String, i64>> { Some({f"key {i}": i}) }
fn out(e: E) -> Option<Map<String, i64>> { match e { E::A(x) => x, _ => mk(1) } }
fn rd(e: E) -> i64 { match e { E::A(x) => x.unwrap().len(), _ => 0 } }
fn f1() -> i64 { let p = E::A(mk(0))
    if out(p).is_some() { 1 } else { 0 } }
fn f2() -> i64 { let mut e = E::A(mk(2))
    let f = e
    (match E::R(e, f) { E::R(a, b) => rd(a) + rd(b), _ => 0 }) }
fn f3() -> i64 { rd(E::A(mk(1))) }
fn f4() -> i64 { let v = mk(3)
    let e = E::A(v)
    rd(e) + v.unwrap().len() }
fn main() { println(f"{f1()} {f2()} {f3()} {f4()}") }
"#,
    ),
];

#[test]
fn values_in_containers_enums_and_calls_print_and_compare_alike() {
    let printed = common::par_map_ordered(PRINT_AND_COMPARE, |(name, text)| {
        same_on_every_tier(name, text)
    });
    assert!(
        printed[0].contains("Deque [Row { n: 1, v: #[2] }]"),
        "{}",
        printed[0]
    );
    assert!(
        printed[1].starts_with("inner\ndrop 3\nend f\ndrop 1\ndrop 2\n"),
        "{}",
        printed[1]
    );
    assert!(
        printed[2].starts_with("Deque [\"a\", \"b\"] Deque [1.5]"),
        "{}",
        printed[2]
    );
}

const LOOP_BINDINGS: &str = r#"
struct Row { a: i64, b: Vec<i64> }
enum T { L, N(i64, T) }
impl T { fn num(self) -> i64 { match self { T::N(a, b) => a, T::L => 0 } } }
struct S { n: i64, v: TYPE }
fn mk(i: i64) -> TYPE { MAKE }
fn f_ret_tup(xs: Vec<(i64, TYPE)>) -> TYPE { 
    for (n, v) in xs { if n > 1 { return v } }
    mk(0) }
fn t_ret_tup() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_ret_tup(a)
    println(f"ret {a:?} {r:?}")
    let mut v = r
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_edit_tup(xs: Vec<(i64, TYPE)>) -> i64 { let mut t = 0
    for (n, mut v) in xs { WRITES
        t += READS }
    t }
fn t_edit_tup() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_edit_tup(a)
    println(f"edit {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_push_tup(xs: Vec<(i64, TYPE)>) -> Vec<TYPE> { let mut out = #[]
    for (n, v) in xs { out.push(v) }
    out }
fn t_push_tup() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_push_tup(a)
    println(f"push {a:?} {r:?}")
    let mut q = r
    let mut v = q[0]
    WRITES
    q[1] = v
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_last_tup(xs: Vec<(i64, TYPE)>) -> TYPE { let mut last = mk(0)
    for (n, v) in xs { last = v }
    last }
fn t_last_tup() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_last_tup(a)
    println(f"last {a:?} {r:?}")
    let mut v = r
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_brk_tup(xs: Vec<(i64, TYPE)>) -> TYPE { let mut last = mk(0)
    for (n, v) in xs { last = v
        break }
    last }
fn t_brk_tup() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_brk_tup(a)
    println(f"brk {a:?} {r:?}")
    let mut v = r
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_inmap_tup(xs: Vec<(i64, TYPE)>) -> Map<i64, TYPE> { let mut m = {}
    for (n, v) in xs { m[n] = v }
    m }
fn t_inmap_tup() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_inmap_tup(a)
    println(f"inmap {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_st_tup(xs: Vec<(i64, TYPE)>) -> Vec<S> { let mut out = #[]
    for (n, v) in xs { out.push(S { n, v }) }
    out }
fn t_st_tup() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_st_tup(a)
    println(f"st {a:?} {r:?}")
    let mut q = r
    let mut v = q[0].v
    WRITES
    q[1].v = v
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_tp_tup(xs: Vec<(i64, TYPE)>) -> (i64, TYPE) { let mut out = (0, mk(0))
    for (n, v) in xs { out = (n, v) }
    out }
fn t_tp_tup() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_tp_tup(a)
    println(f"tp {a:?} {r:?}")
    let z, w = r
    let mut v = w
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_two_tup(xs: Vec<(i64, TYPE)>) -> i64 { let mut t = 0
    for (n, v) in xs { let w = v
        t += READS
        if n == 9 { t += 1 } }
    t }
fn t_two_tup() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_two_tup(a)
    println(f"two {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_some_tup(xs: Vec<(i64, TYPE)>) -> Option<TYPE> { let mut o = None
    for (n, v) in xs { o = Some(v) }
    o }
fn t_some_tup() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_some_tup(a)
    println(f"some {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_ret_rec(xs: Vec<S>) -> TYPE { 
    for S { n, v } in xs { if n > 1 { return v } }
    mk(0) }
fn t_ret_rec() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_ret_rec(a)
    println(f"ret {a:?} {r:?}")
    let mut v = r
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_edit_rec(xs: Vec<S>) -> i64 { let mut t = 0
    for S { n, v: mut v } in xs { WRITES
        t += READS }
    t }
fn t_edit_rec() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_edit_rec(a)
    println(f"edit {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_push_rec(xs: Vec<S>) -> Vec<TYPE> { let mut out = #[]
    for S { n, v } in xs { out.push(v) }
    out }
fn t_push_rec() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_push_rec(a)
    println(f"push {a:?} {r:?}")
    let mut q = r
    let mut v = q[0]
    WRITES
    q[1] = v
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_last_rec(xs: Vec<S>) -> TYPE { let mut last = mk(0)
    for S { n, v } in xs { last = v }
    last }
fn t_last_rec() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_last_rec(a)
    println(f"last {a:?} {r:?}")
    let mut v = r
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_brk_rec(xs: Vec<S>) -> TYPE { let mut last = mk(0)
    for S { n, v } in xs { last = v
        break }
    last }
fn t_brk_rec() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_brk_rec(a)
    println(f"brk {a:?} {r:?}")
    let mut v = r
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_inmap_rec(xs: Vec<S>) -> Map<i64, TYPE> { let mut m = {}
    for S { n, v } in xs { m[n] = v }
    m }
fn t_inmap_rec() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_inmap_rec(a)
    println(f"inmap {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_st_rec(xs: Vec<S>) -> Vec<S> { let mut out = #[]
    for S { n, v } in xs { out.push(S { n, v }) }
    out }
fn t_st_rec() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_st_rec(a)
    println(f"st {a:?} {r:?}")
    let mut q = r
    let mut v = q[0].v
    WRITES
    q[1].v = v
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_tp_rec(xs: Vec<S>) -> (i64, TYPE) { let mut out = (0, mk(0))
    for S { n, v } in xs { out = (n, v) }
    out }
fn t_tp_rec() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_tp_rec(a)
    println(f"tp {a:?} {r:?}")
    let z, w = r
    let mut v = w
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_two_rec(xs: Vec<S>) -> i64 { let mut t = 0
    for S { n, v } in xs { let w = v
        t += READS
        if n == 9 { t += 1 } }
    t }
fn t_two_rec() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_two_rec(a)
    println(f"two {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_some_rec(xs: Vec<S>) -> Option<TYPE> { let mut o = None
    for S { n, v } in xs { o = Some(v) }
    o }
fn t_some_rec() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_some_rec(a)
    println(f"some {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_ret_let(xs: Vec<(i64, TYPE)>) -> TYPE { 
    for el in xs { let n, v = el
        if n > 1 { return v } }
    mk(0) }
fn t_ret_let() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_ret_let(a)
    println(f"ret {a:?} {r:?}")
    let mut v = r
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_edit_let(xs: Vec<(i64, TYPE)>) -> i64 { let mut t = 0
    for el in xs { let n, mut v = el
        WRITES
        t += READS }
    t }
fn t_edit_let() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_edit_let(a)
    println(f"edit {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_push_let(xs: Vec<(i64, TYPE)>) -> Vec<TYPE> { let mut out = #[]
    for el in xs { let n, v = el
        out.push(v) }
    out }
fn t_push_let() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_push_let(a)
    println(f"push {a:?} {r:?}")
    let mut q = r
    let mut v = q[0]
    WRITES
    q[1] = v
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_last_let(xs: Vec<(i64, TYPE)>) -> TYPE { let mut last = mk(0)
    for el in xs { let n, v = el
        last = v }
    last }
fn t_last_let() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_last_let(a)
    println(f"last {a:?} {r:?}")
    let mut v = r
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_brk_let(xs: Vec<(i64, TYPE)>) -> TYPE { let mut last = mk(0)
    for el in xs { let n, v = el
        last = v
        break }
    last }
fn t_brk_let() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_brk_let(a)
    println(f"brk {a:?} {r:?}")
    let mut v = r
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_inmap_let(xs: Vec<(i64, TYPE)>) -> Map<i64, TYPE> { let mut m = {}
    for el in xs { let n, v = el
        m[n] = v }
    m }
fn t_inmap_let() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_inmap_let(a)
    println(f"inmap {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_st_let(xs: Vec<(i64, TYPE)>) -> Vec<S> { let mut out = #[]
    for el in xs { let n, v = el
        out.push(S { n, v }) }
    out }
fn t_st_let() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_st_let(a)
    println(f"st {a:?} {r:?}")
    let mut q = r
    let mut v = q[0].v
    WRITES
    q[1].v = v
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_tp_let(xs: Vec<(i64, TYPE)>) -> (i64, TYPE) { let mut out = (0, mk(0))
    for el in xs { let n, v = el
        out = (n, v) }
    out }
fn t_tp_let() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_tp_let(a)
    println(f"tp {a:?} {r:?}")
    let z, w = r
    let mut v = w
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_two_let(xs: Vec<(i64, TYPE)>) -> i64 { let mut t = 0
    for el in xs { let n, v = el
        let w = v
        t += READS
        if n == 9 { t += 1 } }
    t }
fn t_two_let() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_two_let(a)
    println(f"two {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_some_let(xs: Vec<(i64, TYPE)>) -> Option<TYPE> { let mut o = None
    for el in xs { let n, v = el
        o = Some(v) }
    o }
fn t_some_let() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_some_let(a)
    println(f"some {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_ret_nest(xs: Vec<((i64, TYPE), i64)>) -> TYPE { 
    for ((n, v), z) in xs { if n > 1 { return v } }
    mk(0) }
fn t_ret_nest() { let mut a = #[]
    for i in 1..4 { a.push(((i, mk(i)), 3)) }
    let r = f_ret_nest(a)
    println(f"ret {a:?} {r:?}")
    let mut v = r
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_edit_nest(xs: Vec<((i64, TYPE), i64)>) -> i64 { let mut t = 0
    for ((n, mut v), z) in xs { WRITES
        t += READS }
    t }
fn t_edit_nest() { let mut a = #[]
    for i in 1..4 { a.push(((i, mk(i)), 3)) }
    let r = f_edit_nest(a)
    println(f"edit {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_push_nest(xs: Vec<((i64, TYPE), i64)>) -> Vec<TYPE> { let mut out = #[]
    for ((n, v), z) in xs { out.push(v) }
    out }
fn t_push_nest() { let mut a = #[]
    for i in 1..4 { a.push(((i, mk(i)), 3)) }
    let r = f_push_nest(a)
    println(f"push {a:?} {r:?}")
    let mut q = r
    let mut v = q[0]
    WRITES
    q[1] = v
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_last_nest(xs: Vec<((i64, TYPE), i64)>) -> TYPE { let mut last = mk(0)
    for ((n, v), z) in xs { last = v }
    last }
fn t_last_nest() { let mut a = #[]
    for i in 1..4 { a.push(((i, mk(i)), 3)) }
    let r = f_last_nest(a)
    println(f"last {a:?} {r:?}")
    let mut v = r
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_brk_nest(xs: Vec<((i64, TYPE), i64)>) -> TYPE { let mut last = mk(0)
    for ((n, v), z) in xs { last = v
        break }
    last }
fn t_brk_nest() { let mut a = #[]
    for i in 1..4 { a.push(((i, mk(i)), 3)) }
    let r = f_brk_nest(a)
    println(f"brk {a:?} {r:?}")
    let mut v = r
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_inmap_nest(xs: Vec<((i64, TYPE), i64)>) -> Map<i64, TYPE> { let mut m = {}
    for ((n, v), z) in xs { m[n] = v }
    m }
fn t_inmap_nest() { let mut a = #[]
    for i in 1..4 { a.push(((i, mk(i)), 3)) }
    let r = f_inmap_nest(a)
    println(f"inmap {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_st_nest(xs: Vec<((i64, TYPE), i64)>) -> Vec<S> { let mut out = #[]
    for ((n, v), z) in xs { out.push(S { n, v }) }
    out }
fn t_st_nest() { let mut a = #[]
    for i in 1..4 { a.push(((i, mk(i)), 3)) }
    let r = f_st_nest(a)
    println(f"st {a:?} {r:?}")
    let mut q = r
    let mut v = q[0].v
    WRITES
    q[1].v = v
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_tp_nest(xs: Vec<((i64, TYPE), i64)>) -> (i64, TYPE) { let mut out = (0, mk(0))
    for ((n, v), z) in xs { out = (n, v) }
    out }
fn t_tp_nest() { let mut a = #[]
    for i in 1..4 { a.push(((i, mk(i)), 3)) }
    let r = f_tp_nest(a)
    println(f"tp {a:?} {r:?}")
    let z, w = r
    let mut v = w
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_two_nest(xs: Vec<((i64, TYPE), i64)>) -> i64 { let mut t = 0
    for ((n, v), z) in xs { let w = v
        t += READS
        if n == 9 { t += 1 } }
    t }
fn t_two_nest() { let mut a = #[]
    for i in 1..4 { a.push(((i, mk(i)), 3)) }
    let r = f_two_nest(a)
    println(f"two {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_some_nest(xs: Vec<((i64, TYPE), i64)>) -> Option<TYPE> { let mut o = None
    for ((n, v), z) in xs { o = Some(v) }
    o }
fn t_some_nest() { let mut a = #[]
    for i in 1..4 { a.push(((i, mk(i)), 3)) }
    let r = f_some_nest(a)
    println(f"some {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_ret_fld(xs: Vec<S>) -> TYPE { 
    for el in xs { let v = el.v
        let n = el.n
        if n > 1 { return v } }
    mk(0) }
fn t_ret_fld() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_ret_fld(a)
    println(f"ret {a:?} {r:?}")
    let mut v = r
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_edit_fld(xs: Vec<S>) -> i64 { let mut t = 0
    for el in xs { let mut v = el.v
        let n = el.n
        WRITES
        t += READS }
    t }
fn t_edit_fld() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_edit_fld(a)
    println(f"edit {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_push_fld(xs: Vec<S>) -> Vec<TYPE> { let mut out = #[]
    for el in xs { let v = el.v
        let n = el.n
        out.push(v) }
    out }
fn t_push_fld() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_push_fld(a)
    println(f"push {a:?} {r:?}")
    let mut q = r
    let mut v = q[0]
    WRITES
    q[1] = v
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_last_fld(xs: Vec<S>) -> TYPE { let mut last = mk(0)
    for el in xs { let v = el.v
        let n = el.n
        last = v }
    last }
fn t_last_fld() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_last_fld(a)
    println(f"last {a:?} {r:?}")
    let mut v = r
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_brk_fld(xs: Vec<S>) -> TYPE { let mut last = mk(0)
    for el in xs { let v = el.v
        let n = el.n
        last = v
        break }
    last }
fn t_brk_fld() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_brk_fld(a)
    println(f"brk {a:?} {r:?}")
    let mut v = r
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_inmap_fld(xs: Vec<S>) -> Map<i64, TYPE> { let mut m = {}
    for el in xs { let v = el.v
        let n = el.n
        m[n] = v }
    m }
fn t_inmap_fld() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_inmap_fld(a)
    println(f"inmap {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_st_fld(xs: Vec<S>) -> Vec<S> { let mut out = #[]
    for el in xs { let v = el.v
        let n = el.n
        out.push(S { n, v }) }
    out }
fn t_st_fld() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_st_fld(a)
    println(f"st {a:?} {r:?}")
    let mut q = r
    let mut v = q[0].v
    WRITES
    q[1].v = v
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_tp_fld(xs: Vec<S>) -> (i64, TYPE) { let mut out = (0, mk(0))
    for el in xs { let v = el.v
        let n = el.n
        out = (n, v) }
    out }
fn t_tp_fld() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_tp_fld(a)
    println(f"tp {a:?} {r:?}")
    let z, w = r
    let mut v = w
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_two_fld(xs: Vec<S>) -> i64 { let mut t = 0
    for el in xs { let v = el.v
        let n = el.n
        let w = v
        t += READS
        if n == 9 { t += 1 } }
    t }
fn t_two_fld() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_two_fld(a)
    println(f"two {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_some_fld(xs: Vec<S>) -> Option<TYPE> { let mut o = None
    for el in xs { let v = el.v
        let n = el.n
        o = Some(v) }
    o }
fn t_some_fld() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_some_fld(a)
    println(f"some {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_ret_idx(xs: Vec<S>) -> TYPE { 
    for k in 0..xs.len() { let v = xs[k].v
        let n = xs[k].n
        if n > 1 { return v } }
    mk(0) }
fn t_ret_idx() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_ret_idx(a)
    println(f"ret {a:?} {r:?}")
    let mut v = r
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_edit_idx(xs: Vec<S>) -> i64 { let mut t = 0
    for k in 0..xs.len() { let mut v = xs[k].v
        let n = xs[k].n
        WRITES
        t += READS }
    t }
fn t_edit_idx() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_edit_idx(a)
    println(f"edit {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_push_idx(xs: Vec<S>) -> Vec<TYPE> { let mut out = #[]
    for k in 0..xs.len() { let v = xs[k].v
        let n = xs[k].n
        out.push(v) }
    out }
fn t_push_idx() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_push_idx(a)
    println(f"push {a:?} {r:?}")
    let mut q = r
    let mut v = q[0]
    WRITES
    q[1] = v
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_last_idx(xs: Vec<S>) -> TYPE { let mut last = mk(0)
    for k in 0..xs.len() { let v = xs[k].v
        let n = xs[k].n
        last = v }
    last }
fn t_last_idx() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_last_idx(a)
    println(f"last {a:?} {r:?}")
    let mut v = r
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_brk_idx(xs: Vec<S>) -> TYPE { let mut last = mk(0)
    for k in 0..xs.len() { let v = xs[k].v
        let n = xs[k].n
        last = v
        break }
    last }
fn t_brk_idx() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_brk_idx(a)
    println(f"brk {a:?} {r:?}")
    let mut v = r
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_inmap_idx(xs: Vec<S>) -> Map<i64, TYPE> { let mut m = {}
    for k in 0..xs.len() { let v = xs[k].v
        let n = xs[k].n
        m[n] = v }
    m }
fn t_inmap_idx() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_inmap_idx(a)
    println(f"inmap {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_st_idx(xs: Vec<S>) -> Vec<S> { let mut out = #[]
    for k in 0..xs.len() { let v = xs[k].v
        let n = xs[k].n
        out.push(S { n, v }) }
    out }
fn t_st_idx() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_st_idx(a)
    println(f"st {a:?} {r:?}")
    let mut q = r
    let mut v = q[0].v
    WRITES
    q[1].v = v
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_tp_idx(xs: Vec<S>) -> (i64, TYPE) { let mut out = (0, mk(0))
    for k in 0..xs.len() { let v = xs[k].v
        let n = xs[k].n
        out = (n, v) }
    out }
fn t_tp_idx() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_tp_idx(a)
    println(f"tp {a:?} {r:?}")
    let z, w = r
    let mut v = w
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_two_idx(xs: Vec<S>) -> i64 { let mut t = 0
    for k in 0..xs.len() { let v = xs[k].v
        let n = xs[k].n
        let w = v
        t += READS
        if n == 9 { t += 1 } }
    t }
fn t_two_idx() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_two_idx(a)
    println(f"two {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_some_idx(xs: Vec<S>) -> Option<TYPE> { let mut o = None
    for k in 0..xs.len() { let v = xs[k].v
        let n = xs[k].n
        o = Some(v) }
    o }
fn t_some_idx() { let mut a = #[]
    for i in 1..4 { a.push(S { n: i, v: mk(i) }) }
    let r = f_some_idx(a)
    println(f"some {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_ret_plain(xs: Vec<TYPE>) -> TYPE { 
    for v in xs { let n = 2
        if n > 1 { return v } }
    mk(0) }
fn t_ret_plain() { let mut a = #[]
    for i in 1..4 { a.push(mk(i)) }
    let r = f_ret_plain(a)
    println(f"ret {a:?} {r:?}")
    let mut v = r
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_edit_plain(xs: Vec<TYPE>) -> i64 { let mut t = 0
    for mut v in xs { let n = 2
        WRITES
        t += READS }
    t }
fn t_edit_plain() { let mut a = #[]
    for i in 1..4 { a.push(mk(i)) }
    let r = f_edit_plain(a)
    println(f"edit {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_push_plain(xs: Vec<TYPE>) -> Vec<TYPE> { let mut out = #[]
    for v in xs { let n = 2
        out.push(v) }
    out }
fn t_push_plain() { let mut a = #[]
    for i in 1..4 { a.push(mk(i)) }
    let r = f_push_plain(a)
    println(f"push {a:?} {r:?}")
    let mut q = r
    let mut v = q[0]
    WRITES
    q[1] = v
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_last_plain(xs: Vec<TYPE>) -> TYPE { let mut last = mk(0)
    for v in xs { let n = 2
        last = v }
    last }
fn t_last_plain() { let mut a = #[]
    for i in 1..4 { a.push(mk(i)) }
    let r = f_last_plain(a)
    println(f"last {a:?} {r:?}")
    let mut v = r
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_brk_plain(xs: Vec<TYPE>) -> TYPE { let mut last = mk(0)
    for v in xs { let n = 2
        last = v
        break }
    last }
fn t_brk_plain() { let mut a = #[]
    for i in 1..4 { a.push(mk(i)) }
    let r = f_brk_plain(a)
    println(f"brk {a:?} {r:?}")
    let mut v = r
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_inmap_plain(xs: Vec<TYPE>) -> Map<i64, TYPE> { let mut m = {}
    for v in xs { let n = 2
        m[n] = v }
    m }
fn t_inmap_plain() { let mut a = #[]
    for i in 1..4 { a.push(mk(i)) }
    let r = f_inmap_plain(a)
    println(f"inmap {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_st_plain(xs: Vec<TYPE>) -> Vec<S> { let mut out = #[]
    for v in xs { let n = 2
        out.push(S { n, v }) }
    out }
fn t_st_plain() { let mut a = #[]
    for i in 1..4 { a.push(mk(i)) }
    let r = f_st_plain(a)
    println(f"st {a:?} {r:?}")
    let mut q = r
    let mut v = q[0].v
    WRITES
    q[1].v = v
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_tp_plain(xs: Vec<TYPE>) -> (i64, TYPE) { let mut out = (0, mk(0))
    for v in xs { let n = 2
        out = (n, v) }
    out }
fn t_tp_plain() { let mut a = #[]
    for i in 1..4 { a.push(mk(i)) }
    let r = f_tp_plain(a)
    println(f"tp {a:?} {r:?}")
    let z, w = r
    let mut v = w
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_two_plain(xs: Vec<TYPE>) -> i64 { let mut t = 0
    for v in xs { let n = 2
        let w = v
        t += READS
        if n == 9 { t += 1 } }
    t }
fn t_two_plain() { let mut a = #[]
    for i in 1..4 { a.push(mk(i)) }
    let r = f_two_plain(a)
    println(f"two {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_some_plain(xs: Vec<TYPE>) -> Option<TYPE> { let mut o = None
    for v in xs { let n = 2
        o = Some(v) }
    o }
fn t_some_plain() { let mut a = #[]
    for i in 1..4 { a.push(mk(i)) }
    let r = f_some_plain(a)
    println(f"some {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_ret_enum(xs: Vec<(i64, TYPE)>) -> TYPE { 
    for (k, (n, v)) in xs.iter().enumerate() { if n > 1 { return v } }
    mk(0) }
fn t_ret_enum() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_ret_enum(a)
    println(f"ret {a:?} {r:?}")
    let mut v = r
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_edit_enum(xs: Vec<(i64, TYPE)>) -> i64 { let mut t = 0
    for (k, (n, mut v)) in xs.iter().enumerate() { WRITES
        t += READS }
    t }
fn t_edit_enum() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_edit_enum(a)
    println(f"edit {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_push_enum(xs: Vec<(i64, TYPE)>) -> Vec<TYPE> { let mut out = #[]
    for (k, (n, v)) in xs.iter().enumerate() { out.push(v) }
    out }
fn t_push_enum() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_push_enum(a)
    println(f"push {a:?} {r:?}")
    let mut q = r
    let mut v = q[0]
    WRITES
    q[1] = v
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_last_enum(xs: Vec<(i64, TYPE)>) -> TYPE { let mut last = mk(0)
    for (k, (n, v)) in xs.iter().enumerate() { last = v }
    last }
fn t_last_enum() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_last_enum(a)
    println(f"last {a:?} {r:?}")
    let mut v = r
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_brk_enum(xs: Vec<(i64, TYPE)>) -> TYPE { let mut last = mk(0)
    for (k, (n, v)) in xs.iter().enumerate() { last = v
        break }
    last }
fn t_brk_enum() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_brk_enum(a)
    println(f"brk {a:?} {r:?}")
    let mut v = r
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_inmap_enum(xs: Vec<(i64, TYPE)>) -> Map<i64, TYPE> { let mut m = {}
    for (k, (n, v)) in xs.iter().enumerate() { m[n] = v }
    m }
fn t_inmap_enum() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_inmap_enum(a)
    println(f"inmap {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_st_enum(xs: Vec<(i64, TYPE)>) -> Vec<S> { let mut out = #[]
    for (k, (n, v)) in xs.iter().enumerate() { out.push(S { n, v }) }
    out }
fn t_st_enum() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_st_enum(a)
    println(f"st {a:?} {r:?}")
    let mut q = r
    let mut v = q[0].v
    WRITES
    q[1].v = v
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_tp_enum(xs: Vec<(i64, TYPE)>) -> (i64, TYPE) { let mut out = (0, mk(0))
    for (k, (n, v)) in xs.iter().enumerate() { out = (n, v) }
    out }
fn t_tp_enum() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_tp_enum(a)
    println(f"tp {a:?} {r:?}")
    let z, w = r
    let mut v = w
    WRITES
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_two_enum(xs: Vec<(i64, TYPE)>) -> i64 { let mut t = 0
    for (k, (n, v)) in xs.iter().enumerate() { let w = v
        t += READS
        if n == 9 { t += 1 } }
    t }
fn t_two_enum() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_two_enum(a)
    println(f"two {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn f_some_enum(xs: Vec<(i64, TYPE)>) -> Option<TYPE> { let mut o = None
    for (k, (n, v)) in xs.iter().enumerate() { o = Some(v) }
    o }
fn t_some_enum() { let mut a = #[]
    for i in 1..4 { a.push((i, mk(i))) }
    let r = f_some_enum(a)
    println(f"some {a:?} {r:?}")
    let v = 1
    println(f"{a:?} {r:?} {v:?}")
    a[1] = a[0]
    println(f"{a:?} {r:?}") }
fn main() { for _ in 0..2 {
    t_ret_tup()
    t_edit_tup()
    t_push_tup()
    t_last_tup()
    t_brk_tup()
    t_inmap_tup()
    t_st_tup()
    t_tp_tup()
    t_two_tup()
    t_some_tup()
    t_ret_rec()
    t_edit_rec()
    t_push_rec()
    t_last_rec()
    t_brk_rec()
    t_inmap_rec()
    t_st_rec()
    t_tp_rec()
    t_two_rec()
    t_some_rec()
    t_ret_let()
    t_edit_let()
    t_push_let()
    t_last_let()
    t_brk_let()
    t_inmap_let()
    t_st_let()
    t_tp_let()
    t_two_let()
    t_some_let()
    t_ret_nest()
    t_edit_nest()
    t_push_nest()
    t_last_nest()
    t_brk_nest()
    t_inmap_nest()
    t_st_nest()
    t_tp_nest()
    t_two_nest()
    t_some_nest()
    t_ret_fld()
    t_edit_fld()
    t_push_fld()
    t_last_fld()
    t_brk_fld()
    t_inmap_fld()
    t_st_fld()
    t_tp_fld()
    t_two_fld()
    t_some_fld()
    t_ret_idx()
    t_edit_idx()
    t_push_idx()
    t_last_idx()
    t_brk_idx()
    t_inmap_idx()
    t_st_idx()
    t_tp_idx()
    t_two_idx()
    t_some_idx()
    t_ret_plain()
    t_edit_plain()
    t_push_plain()
    t_last_plain()
    t_brk_plain()
    t_inmap_plain()
    t_st_plain()
    t_tp_plain()
    t_two_plain()
    t_some_plain()
    t_ret_enum()
    t_edit_enum()
    t_push_enum()
    t_last_enum()
    t_brk_enum()
    t_inmap_enum()
    t_st_enum()
    t_tp_enum()
    t_two_enum()
    t_some_enum()
} }
"#;

#[test]
fn a_loop_binding_is_a_value_of_its_own() {
    let program = LOOP_BINDINGS;
    let kinds = [
        ("vec", r"Vec<i64>", r"#[i, i + 1]", r"v.push(7)", r"v.len()"),
        (
            "str",
            r"String",
            r#"f"some longer text {i}""#,
            r#"v += "more""#,
            r"v.len()",
        ),
        ("map", r"Map<i64, i64>", r"{i: 1}", r"v[99] = 1", r"v.len()"),
        (
            "set",
            r"Set<i64>",
            r"#{i, 50}",
            r"let _ = v.insert(99)",
            r"v.len()",
        ),
        (
            "deque",
            r"Deque<i64>",
            r"Deque::from([i, 2])",
            r"v.push_back(9)",
            r"v.len()",
        ),
        (
            "row",
            r"Row",
            r"Row { a: i, b: #[i] }",
            r"v.b.push(5)",
            r"v.b.len() + v.a",
        ),
        (
            "opt",
            r"Option<Vec<i64>>",
            r"Some(#[i])",
            r"v = None",
            r"(if v.is_some() { v.unwrap().len() } else { 0 })",
        ),
        ("tree", r"T", r"T::N(i, T::L)", r"v = T::L", r"v.num()"),
        (
            "frozen",
            r"Frozen<Row>",
            r"Frozen::new(Row { a: i, b: #[i] })",
            r"v = Frozen::new(Row { a: 9, b: #[] })",
            r"v.a",
        ),
        (
            "vv",
            r"Vec<Vec<i64>>",
            r"#[#[i]]",
            r"v[0].push(3)",
            r"v[0].len() + v.len()",
        ),
    ];
    common::par_map_ordered(&kinds, |(name, ty, make, write, read)| {
        let text = program
            .replace("TYPE", ty)
            .replace("MAKE", make)
            .replace("WRITES", write)
            .replace("READS", read);
        same_on_every_tier(&format!("looped_{name}"), &text);
    });
}

#[test]
fn a_value_read_through_a_frozen_one_outlives_the_call_that_built_it() {
    let program = r#"
struct Ends { a: Vec<i64>, b: String }
struct Opt { ends: Option<Ends> }
struct Opt2 { ends: Option<Ends>, n: i64 }
fn e() -> Ends { Ends { a: #[1, 2], b: f"long text here {3}" } }
fn f1() -> Frozen<Opt> { Frozen::new(Opt { ends: Some(e()) }) }
fn f2() -> Frozen<Opt2> { Frozen::new(Opt2 { ends: Some(e()), n: 4 }) }
fn f3(o: Opt) -> Frozen<Opt> { Frozen::new(o) }
fn k1() -> i64 { let f = f1()
    if let Some(x) = f.ends { x.a.len() } else { 0 } }
fn k2() -> i64 { let f = f2()
    if let Some(x) = f.ends { x.a.len() } else { 0 } }
fn k3() -> i64 { let f = f3(Opt { ends: Some(e()) })
    if let Some(x) = f.ends { x.a.len() } else { 0 } }
fn k4() -> i64 { let f = f1()
    let g = f.get()
    if let Some(x) = g.ends { x.a.len() } else { 0 } }
fn main() { println(f"{k1()} {k2()} {k3()} {k4()}") }
"#;
    same_on_every_tier("frozen_answer", program);
}

#[test]
fn a_vector_field_returned_through_a_match_arm_outlives_its_struct() {
    let program = r#"
struct Parsed { pairs: Vec<(String, String)>, items: Vec<i64> }
fn parse(n: i64) -> Parsed {
    Parsed { pairs: #[(f"key {n}", f"value {n}")], items: #[n, n + 1] }
}
fn pairs_of(kind: String, n: i64) -> Vec<(String, String)> {
    match kind {
        "parse" => parse(n).pairs
        _ => #[]
    }
}
fn items_of(n: i64) -> Vec<i64> {
    let items = if n > 0 { parse(n).items } else { #[] }
    items
}
fn main() {
    let a = pairs_of("parse", 1)
    let b = pairs_of("none", 2)
    let c = items_of(3)
    let other = #[(f"x {4}", f"y {5}")]
    println(f"{a} {b} {c} {other}")
}
"#;
    same_on_every_tier("returned_field_vector", program);
}

#[test]
fn a_carrier_read_through_a_frozen_value_keeps_its_handles_after_ok_or() {
    let program = r#"
use std::{errors, sync}

struct Pool { idle: sync::Sender<i64>, out: sync::Receiver<i64> }

struct Site { name: String, pool: Option<Pool> }

struct Held { pool: Pool }

enum Chosen { Folder(String), Database(Held) }

struct Ctx { site: Frozen<Site> }

fn site() -> Frozen<Site> {
    let tx, rx = sync::channel_unbounded()
    Frozen::new(Site { name: "s", pool: Some(Pool { idle: tx, out: rx }) })
}

fn ok_or_enum(ctx: Ctx) -> Result<Chosen, errors::Error> {
    let pool = ctx.site.pool.ok_or(errors::new("none"))?
    Ok(Chosen::Database(Held { pool }))
}
fn match_enum(ctx: Ctx) -> Result<Chosen, errors::Error> {
    let Some(pool) = ctx.site.pool else { return Err(errors::new("none")) }
    Ok(Chosen::Database(Held { pool }))
}
fn ok_or_struct(ctx: Ctx) -> Result<Held, errors::Error> {
    let pool = ctx.site.pool.ok_or(errors::new("none"))?
    Ok(Held { pool })
}
fn ok_or_only(ctx: Ctx) -> Result<i64, errors::Error> {
    let pool = ctx.site.pool.ok_or(errors::new("none"))?
    pool.idle.send(1)
    Ok(pool.out.recv().unwrap_or(0))
}
fn match_struct(ctx: Ctx) -> Result<Held, errors::Error> {
    let Some(pool) = ctx.site.pool else { return Err(errors::new("none")) }
    Ok(Held { pool })
}

fn main() {
    let ctx = Ctx { site: site() }
    let mut n = 0
    for _ in 0..200 {
        n += ok_or_enum(ctx).is_ok() as i64
        n += match_enum(ctx).is_ok() as i64
        n += ok_or_struct(ctx).is_ok() as i64
        n += match_struct(ctx).is_ok() as i64
        n += ok_or_only(ctx).is_ok() as i64
    }
    if let Some(p) = ctx.site.pool { p.idle.send(7); println(f"{n} {p.out.recv():?}") }
}
"#;
    same_on_every_tier("frozen_ok_or_handles", program);
}

#[test]
fn a_tuple_built_from_a_loop_element_has_vectors_of_its_own() {
    let program = r#"
fn mkv(i: i64) -> Vec<i64> { #[i, i + 1] }
fn main() {
    let a: Vec<(i64, Vec<i64>)> = #[(1, mkv(3)), (2, mkv(3))]
    let mut e: Vec<(i64, Vec<i64>)> = #[]
    for (n, v) in a { e.push((n, v)) }
    e[0].1.push(91)
    let mut f: Vec<(i64, Vec<i64>)> = #[]
    for p in a { f.push((p.0, p.1)) }
    f[0].1.push(92)
    let mut g: Vec<(i64, Vec<i64>)> = #[]
    let x = a[1].1
    g.push((5, x))
    g[0].1.push(93)
    let vv = mkv(7)
    let mut h: Vec<(i64, Vec<i64>)> = #[]
    h.push((6, vv))
    h[0].1.push(94)
    let mut k: Vec<Vec<i64>> = #[]
    for (n, v) in a { k.push(v) }
    k[0].push(95)
    println(f"{a} {vv}")
}
"#;
    same_on_every_tier("tuple_from_loop_element", program);
}

#[test]
fn a_vector_taken_from_an_element_of_a_dying_list_is_a_value_of_its_own() {
    let program = r#"
struct Store { items: Vec<(i64, Vec<i64>)> }
fn mkv(i: i64) -> Vec<i64> { #[i, i + 1] }
fn get(s: Store) -> Vec<(i64, Vec<i64>)> { s.items }
fn pick(s: Store, want: i64) -> Vec<i64> {
    let all = get(s)
    for e in all {
        let n, v = e
        if n == want { return v }
    }
    #[]
}
fn pick_list(items: Vec<(i64, Vec<i64>)>, want: i64) -> Vec<i64> {
    let all = items
    for e in all {
        let n, v = e
        if n == want { return v }
    }
    #[]
}
fn fresh(want: i64) -> Vec<i64> {
    let all = #[(1, mkv(1)), (2, mkv(2))].map(|p| p)
    for e in all {
        let n, v = e
        if n == want { return v }
    }
    #[]
}
fn main() {
    let s = Store { items: #[(1, mkv(1)), (2, mkv(2))] }
    let mut a = pick(s, 1)
    a.push(90)
    let mut b = pick_list(s.items, 2)
    b.push(91)
    let mut c = fresh(2)
    c.push(92)
    let big = Store { items: (0..20).map(|i| (i, mkv(i))).collect() }
    let mut d = pick(big, 7)
    d.push(93)
    println(f"{s.items} {a} {b} {c} {d} {big.items[7]}")
}
"#;
    same_on_every_tier("taken_from_dying_list", program);
    let resolve = r#"
use std::env
enum Match { Found(i64, Vec<(String, String)>), Missing }
fn routes(n: i64) -> Vec<(i64, Vec<(String, String)>)> {
    let mut found: Vec<(i64, Vec<(String, String)>)> = #[]
    for i in 0..n { found.push((i, #[(f"id", f"{i}")])) }
    found
}
fn resolve(n: i64, want: i64) -> Match {
    let candidates = routes(n)
    for candidate in candidates {
        let i, captures = candidate
        if i == want { return Match::Found(i, captures) }
    }
    Match::Missing
}
fn main() {
    let mut total = 0
    for _ in 0..2000 {
        match resolve(3, 1) { Match::Found(i, c) => total += i + c.len(), Match::Missing => {} }
    }
    println(f"{total}")
}
"#;
    same_on_every_tier("taken_from_dying_candidates", resolve);
}

#[test]
fn a_table_a_function_returns_out_of_a_map_is_a_value_of_its_own() {
    let program = r#"
fn set_of(outer: Map<String, Set<i64>>, k: String) -> Option<Set<i64>> { outer.get(k) }
fn map_of(outer: Map<i64, Map<String, i64>>, k: i64) -> Option<Map<String, i64>> { outer.get(k) }
fn main() {
    let mut so: Map<String, Set<i64>> = Map::new()
    so.insert("a", #{1})
    let mut mo: Map<i64, Map<String, i64>> = Map::new()
    mo.insert(1, {"x": 1})
    for _ in 0..3 {
        if let Some(mut s) = set_of(so, "a") { s.insert(5); println(f"{s.len()}") }
        if let Some(s) = set_of(so, "a") { println(f"{s.len()}") }
        if let Some(mut m) = map_of(mo, 1) { m.insert("y", 2); println(f"{m.len()}") }
        if let Some(m) = map_of(mo, 1) { println(f"{m}") }
    }
    println(f"{so} {mo}")
}
"#;
    let out = same_on_every_tier("table_returned_out_of_a_map", program);
    let round = "2\n1\n2\n{\"x\": 1}\n";
    assert_eq!(
        out,
        format!("{}{}", round.repeat(3), "{\"a\": #{1}} {1: {\"x\": 1}}\n")
    );
}

#[test]
fn a_map_built_with_capacity_keeps_the_vectors_its_values_hold() {
    let program = r#"
struct User { id: i64, name: String, tags: Vec<String>, score: i64 }
fn build(count: i64) -> Map<String, User> {
    let mut users = Map::with_capacity(count)
    for i in 0..count {
        let name = f"user{i}"
        users[f"user{i}"] = User { id: i, name, tags: #[f"t{i}"], score: i }
    }
    users
}
fn work(users: Frozen<Map<String, User>>, keys: Frozen<Vec<String>>) -> i64 {
    let user = users.get("user1").expect("user")
    user.tags.len() + user.score + keys.len()
}
fn main() {
    let users = Frozen::new(build(2))
    let keys = Frozen::new((0..10).map(|i| f"user{i}").collect::<Vec<String>>())
    println(work(users, keys))
    let mut plain: Map<i64, Vec<i64>> = Map::with_capacity(4)
    for i in 0..4 { plain[i] = #[i, i] }
    println(f"{plain[3]}")
}
"#;
    let out = same_on_every_tier("map_built_with_capacity", program);
    assert_eq!(out, "12\n#[3, 3]\n");
}

#[test]
fn a_lazy_map_answering_carriers_gives_back_each_element() {
    let program = r#"
struct Fail { status: i64, message: String }
fn res(i: i64) -> Result<i64, String> { if i == 2 { Err(f"m{i}") } else { Ok(i) } }
fn opt(i: i64) -> Option<Fail> { if i == 2 { Some(Fail { status: 1, message: f"m{i}" }) } else { None } }
fn both(i: i64) -> Result<i64, Fail> { if i == 2 { Err(Fail { status: 1, message: f"m{i}" }) } else { Ok(i) } }
fn main() {
    let mut total = 0
    let mut keep: Vec<String> = #[]
    let a = (1..4).map(|i| res(i))
    for r in a { match r { Ok(v) => total += v, Err(e) => keep.push(e) } }
    let b = (1..4).map(|i| opt(i))
    for r in b { if let Some(f) = r { total += f.status } }
    let c = (1..4).map(|i| both(i))
    for r in c { match r { Ok(v) => total += v, Err(f) => keep.push(f.message) } }
    let d = (1..4).map(|i| res(i))
    let mut n = 0
    for _ in d { n += 1 }
    println(f"{total} {keep} {n}")
}
"#;
    let out = same_on_every_tier("lazy_map_of_carriers", program);
    assert_eq!(out, "9 #[\"m2\", \"m2\"] 3\n");
}

/// A carrier a closure answers keeps its payload when a match takes it apart
/// and builds a new carrier from it, and the closure's own carrier gives back
/// its share: the vector, map, and struct payloads stay alive and none leaks.
#[test]
fn a_carrier_a_closure_answers_is_rebuilt_from_its_payload() {
    let program = r#"
struct P { tags: Vec<String>, n: i64 }
fn vec_of(f: Fn() -> Result<Vec<String>, String>) -> Result<Vec<String>, String> {
    let r = f()
    match r { Ok(v) => Ok(v), Err(e) => Err(e) }
}
fn map_of(f: Fn() -> Result<Map<String, i64>, String>) -> Result<Map<String, i64>, String> {
    let r = f()
    match r { Ok(v) => Ok(v), Err(e) => Err(e) }
}
fn opt_of(f: Fn() -> Option<Vec<i64>>) -> Option<Vec<i64>> {
    let r = f()
    match r { Some(v) => Some(v), None => None }
}
fn struct_of(f: Fn() -> Result<P, String>) -> Result<P, String> {
    let r = f()
    match r { Ok(v) => Ok(v), Err(e) => Err(e) }
}
fn main() {
    let tag = "x"
    let a = vec_of(|| Ok(#[tag, "y"]))
    let m = (|| -> Result<Map<String, i64>, String> { Ok({"k": 1}) })()
    let b = map_of(|| Ok({"j": 2}))
    let c = opt_of(|| Some(#[3, 4]))
    let d = struct_of(|| Ok(P { tags: #["t"], n: 5 }))
    println(f"{a:?} {m:?} {b:?} {c:?} {d:?}")
}
"#;
    let out = same_on_every_tier("closure_carrier_rebuilt", program);
    assert_eq!(
        out,
        "Ok(#[\"x\", \"y\"]) Ok({\"k\": 1}) Ok({\"j\": 2}) Some(#[3, 4]) Ok(P { tags: #[\"t\"], n: 5 })\n"
    );
}

/// A `Frozen` map is read from several goroutines without a lock, a value
/// bound from it shares what it holds instead of copying it, and the frozen
/// copy keeps its entries when the map it was made from changes; a value read
/// out of a map the body writes later still takes a copy of its own.
#[test]
fn a_frozen_map_is_shared_by_its_readers_and_kept_apart_from_writes() {
    let program = r#"
struct User { name: String, tags: Vec<String> }
struct Config { routes: Map<String, i64>, title: String }

fn count(users: Frozen<Map<String, User>>, cfg: Frozen<Config>, k: String) -> i64 {
    let user = users.get(k).expect("user")
    let tags = users[k].tags
    user.tags.len() + tags.len() + cfg.routes.get("a").unwrap_or(0)
}

fn main() {
    let mut users: Map<String, User> = {}
    users["a"] = User { name: "a", tags: #["x", "y"] }
    users["b"] = User { name: "b", tags: #["z"] }
    let frozen = Frozen::new(users)
    let cfg = Frozen::new(Config { routes: {"a": 10}, title: "t" })
    let workers = (0..4).map(|i| spawn(|| count(frozen, cfg, if i % 2 == 0 { "a" } else { "b" }))).collect::<Vec<_>>()
    let mut total = 0
    for w in workers { total += w.join().expect("worker") }
    users["a"].tags.push("w")
    println(f"{total} {users["a"].tags.len()} {frozen.get("a").expect("a").tags.len()}")

    let mut m: Map<String, User> = {}
    m["a"] = User { name: "a", tags: #["x"] }
    let u = m.get("a").unwrap()
    m["a"].tags.push("y")
    println(f"{u.tags.len()} {m["a"].tags.len()}")
}
"#;
    let out = same_on_every_tier("frozen_map_readers", program);
    assert_eq!(out, "52 3 2\n1 2\n");
}

#[test]
fn a_collection_from_a_branch_or_a_loop_is_a_copy_and_is_freed() {
    let programs = [
        (
            "from_branches",
            include_str!("../../../feature-testing-examples/collections_from_branches.gos"),
        ),
        (
            "with_a_fallback",
            include_str!("../../../feature-testing-examples/tables_with_a_fallback.gos"),
        ),
    ];
    common::par_map_ordered(&programs, |(name, text)| {
        same_on_every_tier(name, text);
    });
}

#[test]
fn a_panic_inside_a_callback_ends_its_goroutine_and_leaks_nothing() {
    same_on_every_tier(
        "panics_inside_callbacks",
        include_str!("../../../feature-testing-examples/panics_inside_callbacks.gos"),
    );
}

#[test]
fn a_panic_frees_the_iterator_in_use() {
    same_on_every_tier(
        "iterators_freed_after_a_panic",
        include_str!("../../../feature-testing-examples/iterators_freed_after_a_panic.gos"),
    );
}

#[test]
fn a_result_is_a_key_on_every_tier_and_leaks_nothing() {
    same_on_every_tier(
        "results_as_keys",
        include_str!("../../../feature-testing-examples/results_as_keys.gos"),
    );
}

#[test]
fn a_row_replaced_in_a_loop_is_freed_beside_a_value_with_drop() {
    same_on_every_tier(
        "loops_over_fields_and_results",
        include_str!("../../../feature-testing-examples/loops_over_fields_and_results.gos"),
    );
}

#[test]
fn ranges_compared_in_place_leak_nothing() {
    same_on_every_tier(
        "range_equality_in_place",
        include_str!("../../../feature-testing-examples/range_equality_in_place.gos"),
    );
}
