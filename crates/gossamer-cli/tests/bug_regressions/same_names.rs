/// Runs `src` on the VM, the forced JIT, and a native build, and checks each
/// prints `expected`.
fn assert_every_tier_prints(tag: &str, src: &str, expected: &str) {
    let dir = fresh_dir(tag);
    let path = write_source(&dir, tag, src);
    let scratch = dir.join("bin");
    std::fs::create_dir_all(&scratch).unwrap();
    let vm = run_vm(&path);
    let jit = Command::new(gos_bin())
        .arg("run")
        .env("GOSSAMER_JIT_THRESHOLD", "1")
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn forced JIT");
    let jit = run_with_timeout(jit);
    let bin = build_native(&path, &scratch);
    let native = bin.as_deref().map(run_native);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(vm.2, Some(0), "vm stderr: {}", vm.1);
    assert_eq!(vm.0, expected, "vm stdout");
    assert_eq!(jit.2, Some(0), "jit stderr: {}", jit.1);
    assert_eq!(jit.0, expected, "jit stdout");
    let native = native.expect("native build");
    assert_eq!(native.2, Some(0), "native stderr: {}", native.1);
    assert_eq!(native.0, expected, "native stdout");
}

#[test]
fn same_named_structs_and_variants_in_two_modules_keep_their_own_layouts() {
    assert_every_tier_prints(
        "same_named_layouts",
        r#"mod first {
    pub struct Game {
        pub a: i64 = 0
        pub n: i64 = 0
    }

    pub struct Wide {
        pub x: f64 = 0.0
        pub label: String = ""
        pub big: u64 = 0
    }

    pub struct Marker {
        pub id: i64
    }

    pub enum Shape {
        Pair(i64, i64)
        Single(i64)
    }
}

mod second {
    pub struct Game {
        pub n: i64 = 0
        pub b: i64 = 0
    }

    pub struct Wide {
        pub big: u64 = 0
        pub label: String = ""
        pub x: f64 = 0.0
    }

    pub struct Marker {}

    pub enum Shape {
        Pair(i64, i64, i64)
        Single(i64)
    }
}

fn first_of(s: first::Shape) -> i64 {
    match s {
        first::Shape::Pair(a, ..) => a
        first::Shape::Single(a) => a
    }
}

fn last_of(s: second::Shape) -> i64 {
    match s {
        second::Shape::Pair(.., c) => c
        second::Shape::Single(a) => a
    }
}

fn main() {
    let g = first::Game { n: 4252960 }
    let h = second::Game { b: 3 }
    println(f"{g.n} {g.a} {h.n} {h.b}")
    let w = first::Wide { big: 18446744073709551615, label: "one" }
    let v = second::Wide { x: 2.5, big: 9223372036854775808 }
    println(f"{w.x} {w.label} {w.big} {v.x} {v.label:?} {v.big}")
    println(f"{w:?}")
    println(f"{v:?}")
    let m = first::Marker { id: 4 }
    let e = second::Marker {}
    println(f"{m.id} {e:?}")
    println(f"{first_of(first::Shape::Pair(1, 2))} {last_of(second::Shape::Pair(1, 2, 3))}")
}
"#,
        "4252960 0 0 3\n\
         0 one 18446744073709551615 2.5 \"\" 9223372036854775808\n\
         Wide { x: 0.0, label: \"one\", big: 18446744073709551615 }\n\
         Wide { big: 9223372036854775808, label: \"\", x: 2.5 }\n\
         4 Marker {}\n\
         1 3\n",
    );
}

#[test]
fn a_trait_default_method_leaves_a_same_named_function_its_own() {
    assert_every_tier_prints("trait_default_beside_fn", r#"fn share(x: i64) -> i64 {
    return x
}

trait Page {
    fn title(&self) -> String
    fn share(&self) -> String {
        return self.title()
    }
}

struct A {}

impl Page for A {
    fn title(&self) -> String {
        return "a"
    }
}

struct B {}

impl Page for B {
    fn title(&self) -> String {
        return "b"
    }
}

fn main() {
    println("{}", share(1))
}
"#, "1\n");
    assert_every_tier_prints("trait_default_in_body", r#"trait Bench {
    fn limit(&self) -> i64
    fn twice(&self) -> i64 {
        self.limit() * 2
    }
}

fn twice(x: i64) -> i64 {
    x + 1000
}

struct S: Bench {
    n: i64

    fn limit(&self) -> i64 { self.n }
}

fn run<T: Bench>(b: T) -> i64 {
    b.twice()
}

fn main() {
    let s = S { n: 21 }
    println(f"{s.twice()} {run(s)} {twice(1)}")
}
"#, "42 42 1001\n");
}

#[test]
fn std_types_named_through_a_module_alias_are_the_std_types() {
    assert_every_tier_prints(
        "std_types_through_alias",
        r#"use {std::errors as errs, std::time as t, std::math::big as bg, std::encoding::json as j, std::sync as s, std::http as h}

struct Timed {
    took: t::Duration
    failure: Option<errs::Error> = None
}

fn wait(d: t::Duration) -> i64 { d.as_millis() as i64 }
fn fail(n: i64) -> Result<i64, errs::Error> { if n > 0 { Ok(n) } else { Err(errs::new("neg")) } }
fn grow(n: bg::Int) -> bg::Int { n * n }
fn field(v: j::Value) -> i64 { v.get("a").and_then(|x| x.as_i64()).unwrap_or(0) }
fn count(m: s::Map<String, i64>) -> i64 { m.get("k").unwrap_or(0) }
fn status(r: h::Response) -> i64 { r.status as i64 }
fn since(start: t::Instant) -> bool { start.elapsed().as_nanos() >= 0 }

fn main() {
    let timed = Timed { took: t::Duration::from_millis(5), failure: fail(-1).err() }
    let m: s::Map<String, i64> = s::Map::new()
    m.insert("k", 7)
    let failed = match timed.failure { Some(e) => e.message(), None => "none" }
    println(f"{wait(timed.took)} {fail(3).unwrap_or(0)} {failed}")
    println(f"{grow(bg::int_from_i64(1000000000000))} {field(j::parse("{\"a\": 4}").unwrap())} {count(m)}")
    println(f"{status(h::Response::text(201, "ok"))} {since(t::Instant::now())}")
}
"#,
        "5 3 neg\n1000000000000000000000000 4 7\n201 true\n",
    );
}

#[test]
fn errors_newf_through_an_alias_formats_its_arguments() {
    assert_every_tier_prints(
        "errors_newf_alias",
        r#"use std::errors as errs

mod late {
    pub fn fail() -> String {
        let e = problem::newf("late {} {}", 1, "two")
        e.message()
    }
    use std::errors as problem
}

mod mine {
    pub mod own {
        pub fn newf(a: String, b: i64) -> String { f"{a}:{b}" }
    }
    pub fn call() -> String { own::newf("x", 3) }
}

fn main() {
    let e = errs::newf("bad {} of {}", 3, "x")
    println(e)
    println(late::fail())
    println(mine::call())
    println(errors_free())
}

fn errors_free() -> String { "ok" }
"#,
        "bad 3 of x\nlate 1 two\nx:3\nok\n",
    );
}

#[test]
fn an_impl_on_a_std_handle_through_an_alias_is_found() {
    assert_every_tier_prints("impl_on_aliased_handle", r#"use std::fs as files

trait Named {
    fn label(&self) -> String
}

impl Named for files::File {
    fn label(&self) -> String { "a file" }
}

fn show<T: Named>(x: T) -> String { x.label() }

fn main() {
    let dir = files::TempDir::new("impl-alias").unwrap()
    let path = dir.join("note.txt")
    files::write(path, "x".bytes()).unwrap()
    let f = files::File::open(path).unwrap()
    println(f"{show(f)}")
}
"#, "a file\n");
}

#[test]
fn a_json_value_read_from_a_vec_into_an_option_has_a_handle_of_its_own() {
    assert_every_tier_prints("json_elem_in_option", r#"use std::encoding::json

fn first() -> Option<json::Value> {
    let xs: Vec<json::Value> = #[json::parse("{\"a\":1}").expect("j")]
    return Some(xs[0])
}

fn main() {
    let v = first().expect("v")
    println("{}", json::as_i64(json::get(v, "a").expect("a")).expect("n"))
    println(f"{first().is_some()}")
    let xs: Vec<json::Value> = #[json::parse("[2]").expect("j")]
    let o = Some(xs[0])
    let r: Result<json::Value, String> = Ok(xs[0])
    println(f"{o.is_some()} {r.is_ok()} {xs.len()}")
}
"#, "1\ntrue\ntrue true 1\n");
}
