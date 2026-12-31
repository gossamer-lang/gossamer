//! Each kind of value, stored, passed, and returned in each way a program can,
//! prints the same on the VM, the JIT, and in a native build.

use std::path::{Path, PathBuf};
use std::process::Command;

const DECLARATIONS: &str = r#"
enum Num { N(i64), Z }
struct Counted { n: i64 }
impl Drop for Counted { fn drop(&mut self) { println(f"drop {self.n}") } }
struct OneWord { a: String }
struct TwoWords { a: String, n: i64 }
struct Nested { v: Vec<i64>, s: TwoWords }
enum Shape { Dot(i64, String), Empty }
enum List { Cons(i64, List), Nil }
enum Text { Is(String), Num(i64), Empty }
enum Level { Lo, Hi }
#[derive(Debug, PartialEq)]
enum Either<X, Y> { Left(X, i64), Right(Y) }
#[derive(Debug, PartialEq)]
struct Tagged<X> { x: X, n: i64 }
"#;

/// A name, a type, and an expression that builds a value of it.
const VALUES: &[(&str, &str, &str)] = &[
    ("integer", "i64", "7"),
    ("float", "f64", "2.5"),
    ("character", "char", "'c'"),
    ("wide", "i128", "170141183460469231731687303715884105727"),
    ("string", "String", r#"f"a{1}b""#),
    ("list", "Vec<i64>", "#[1, 2]"),
    ("map", "Map<String, i64>", r#"{"k": 1}"#),
    ("set", "Set<i64>", "#{5}"),
    ("tuple", "(i64, String)", r#"(1, "p")"#),
    ("option", "Option<String>", r#"Some("o")"#),
    ("json", "json::Value", r#"json::parse("[1]").unwrap()"#),
    ("counted", "Counted", "Counted { n: 4 }"),
    ("one_word", "OneWord", r#"OneWord { a: "p" }"#),
    ("two_words", "TwoWords", r#"TwoWords { a: "p", n: 3 }"#),
    (
        "nested",
        "Nested",
        r#"Nested { v: #[1, 2], s: TwoWords { a: "q", n: 4 } }"#,
    ),
    ("inline_enum", "Num", "Num::N(4)"),
    ("flat_enum", "Shape", r#"Shape::Dot(1, "x")"#),
    (
        "recursive_enum",
        "List",
        "List::Cons(1, List::Cons(2, List::Nil))",
    ),
    ("case_enum", "Text", r#"Text::Is("t")"#),
    ("fieldless_enum", "Level", "Level::Hi"),
];

/// A name, the type a method returns, and its body. `$T` is the value's type
/// and `$V` builds another value of it.
const USES: &[(&str, &str, &str)] = &[
    ("in_tuple", "($T, i64)", "(self, 1)"),
    ("in_list", "Vec<$T>", "#[self]"),
    ("in_array", "[$T; 1]", "[self]"),
    ("in_option", "Option<$T>", "Some(self)"),
    ("in_result", "Result<$T, String>", "Ok(self)"),
    ("in_map", "Map<i64, $T>", "{1: self}"),
    ("in_enum", "Wrapped", "Wrapped::Is(self)"),
    ("in_struct", "Holder", "Holder { x: self, n: 1 }"),
    ("pushed", "Vec<$T>", "let mut v = #[]\n v.push(self)\n v"),
    (
        "inserted",
        "Map<i64, $T>",
        "let mut m = {}\n m[1] = self\n m",
    ),
    ("bound", "$T", "let a = self\n a"),
    ("returned", "$T", "self"),
    (
        "matched",
        "Option<$T>",
        "match (self, 1) {\n (a, 1) => Some(a)\n _ => None }",
    ),
    ("repeated", "Vec<$T>", "#[self; 2]"),
    ("passed", "$T", "hand(self)"),
    ("passed_generic", "Vec<$T>", "wrap(self)"),
    (
        "sent",
        "Option<$T>",
        "let tx, rx = channel(1)\n tx.send(self)\n rx.recv()",
    ),
    ("assigned", "$T", "let mut a: $T = $V\n a = self\n a"),
    (
        "field_assigned",
        "Holder",
        "let mut h = Holder { x: $V, n: 2 }\n h.x = self\n h",
    ),
    (
        "element_assigned",
        "Vec<$T>",
        "let mut h: Vec<$T> = #[$V, $V]\n h[0] = self\n h",
    ),
    ("returned_early", "$T", "if 2 > 1 { return self }\n $V"),
    ("captured", "$T", "let f = || self\n f()"),
    ("cloned", "$T", "self.clone()"),
    ("broken_out", "$T", "loop { break self }"),
    ("in_cell", "$T", "MutexCell::new(self).get()"),
    (
        "in_nested",
        "Vec<($T, Option<$T>)>",
        "#[(self, Some(self))]",
    ),
    ("compared", "bool", "Some(self) == Some($V)"),
    ("chosen", "$T", "if 1 < 2 { self } else { self }"),
    (
        "in_generic_enum",
        "(Either<$T, String>, Either<String, $T>)",
        "(Either::Left(self, 9), Either::Right(self))",
    ),
    (
        "in_generic_struct",
        "Tagged<$T>",
        "Tagged { x: self, n: 9 }",
    ),
    (
        "matched_generic_enum",
        "Vec<$T>",
        "let e: Either<$T, $T> = Either::Left(self, 9)\n match e {\n Either::Left(x, _) => #[x, x]\n Either::Right(y) => #[y] }",
    ),
    (
        "generic_compared",
        "(bool, bool)",
        "let a: Either<$T, String> = Either::Left(self, 9)\n let b: Either<$T, String> = Either::Left($V, 9)\n (a == b, Tagged { x: self, n: 1 } == Tagged { x: $V, n: 2 })",
    ),
    (
        "read_then_replaced",
        "($T, $T, i64)",
        "let mut a: $T = self\n (a, a, { a = $V; 1 })",
    ),
];

/// A program that uses `value` in every way.
fn program(name: &str, ty: &str, value: &str) -> String {
    use std::fmt::Write as _;
    let mut methods = String::new();
    let mut bodies = String::new();
    let mut calls = String::new();
    for (label, answer, body) in USES {
        // A value with `impl Drop` has no `clone()`.
        if name == "counted" && *label == "cloned" {
            continue;
        }
        let answer = answer.replace("$T", ty);
        let body = body.replace("$T", ty).replace("$V", value);
        let _ = writeln!(methods, "    fn {label}(&self) -> {answer}");
        let _ = writeln!(bodies, "    fn {label}(&self) -> {answer} {{\n {body}\n }}");
        let _ = writeln!(
            calls,
            "    println(f\"{label} {{x.{label}():?}} {{x.{label}():?}} {{x:?}}\")"
        );
    }
    format!(
        "use std::sync::{{channel, MutexCell}}\nuse std::encoding::json\n{DECLARATIONS}\n\
         enum Wrapped {{ Is({ty}), No }}\nstruct Holder {{ x: {ty}, n: i64 }}\n\
         trait Uses {{\n{methods}}}\nimpl Uses for {ty} {{\n{bodies}}}\n\
         fn hand(v: {ty}) -> {ty} {{ v }}\nfn wrap<X>(v: X) -> Vec<X> {{ #[v] }}\n\
         fn main() {{\n    let x: {ty} = {value}\n{calls}}}\n"
    )
}

/// What `gos` prints for `file`, failing the test when it reports an error.
fn output(file: &Path, args: &[&str], env: &[(&str, &str)]) -> String {
    let run = Command::new(env!("CARGO_BIN_EXE_gos"))
        .args(args)
        .arg(file)
        .envs(env.iter().copied())
        .output()
        .expect("gos starts");
    assert!(
        run.status.success(),
        "{} {args:?} {env:?} failed:\n{}{}",
        file.display(),
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    String::from_utf8_lossy(&run.stdout).into_owned()
}

fn compare_tiers(name: &str, ty: &str, value: &str, dir: &Path) {
    let file: PathBuf = dir.join(format!("{name}.gos"));
    std::fs::write(&file, program(name, ty, value)).expect("the program is written");
    let vm = output(&file, &["run"], &[("GOS_JIT", "0")]);
    let jit = output(
        &file,
        &["run"],
        &[
            ("GOSSAMER_JIT_THRESHOLD", "1"),
            ("GOSSAMER_JIT_PROMOTE_ALL", "1"),
        ],
    );
    let native = output(&file, &["run", "--native"], &[]);
    assert_eq!(vm, jit, "{name}: the JIT prints something else than the VM");
    assert_eq!(
        vm, native,
        "{name}: a native build prints something else than the VM"
    );
}

#[test]
fn every_kind_of_value_prints_the_same_on_every_tier() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("value-shape-matrix-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a temporary folder");
    for (name, ty, value) in VALUES {
        compare_tiers(name, ty, value, &dir);
    }
    std::fs::remove_dir_all(&dir).expect("the temporary folder is removed");
}
