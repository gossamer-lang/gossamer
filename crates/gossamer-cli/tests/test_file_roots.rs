#![allow(missing_docs)]

// How `gos test` builds each file under `tests/`: as a root of its own, beside
// the package, with the call stack `runtime::backtrace()` reports.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn gos_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_gos"))
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("file has a parent")).unwrap();
    std::fs::write(path, text).unwrap();
}

fn fresh(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("gos-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    root
}

fn gos_test(dir: &Path, extra: &[&str]) -> Output {
    Command::new(gos_bin())
        .current_dir(dir)
        .env("GOSSAMER_CACHE_DIR", dir.join(".cache"))
        .arg("test")
        .args(extra)
        .arg(".")
        .output()
        .expect("spawn gos test")
}

fn report(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// A test file named like a package module is a root of its own, so the other
/// test files neither inline it as a module nor lose the package module to it,
/// and each test runs once.
#[test]
fn a_test_file_named_like_a_package_module_hides_nothing() {
    let root = fresh("tests-named-like-module");
    write(
        &root.join("project.toml"),
        "[project]\nid = \"example.com/named\"\nversion = \"0.1.0\"\n",
    );
    write(
        &root.join("src/main.gos"),
        "use blog\n\nfn main() {\n    println(blog::name())\n}\n",
    );
    write(
        &root.join("src/blog/mod.gos"),
        "pub fn name() -> String { \"blog\" }\n",
    );
    write(
        &root.join("tests/blog.gos"),
        "use blog\n\n#[test]\nfn names_the_app() {\n    assert_eq(blog::name(), \"blog\")\n}\n",
    );
    write(
        &root.join("tests/other.gos"),
        "use blog\n\n#[test]\nfn another() {\n    assert_eq(blog::name().len(), 4)\n}\n",
    );
    let out = gos_test(&root, &[]);
    let text = report(&out);
    let _ = std::fs::remove_dir_all(&root);
    assert!(out.status.success(), "{text}");
    assert!(!text.contains("cannot find"), "{text}");
    for name in ["names_the_app", "another"] {
        assert_eq!(
            text.matches(&format!("PASS {name} ")).count(),
            1,
            "{name}: {text}"
        );
    }
}

/// A test file named like a dependency does not clash with it in the other
/// test files.
#[test]
fn a_test_file_named_like_a_dependency_does_not_clash_with_it() {
    let root = fresh("tests-named-like-dependency");
    write(
        &root.join("trace/project.toml"),
        "[project]\nid = \"example.com/trace\"\nversion = \"0.1.0\"\n\n[lib]\nname = \"trace\"\n",
    );
    write(
        &root.join("trace/src/lib.gos"),
        "pub fn level() -> i64 { 3 }\n",
    );
    write(
        &root.join("app/project.toml"),
        "[project]\nid = \"example.com/app\"\nversion = \"0.1.0\"\n\n[dependencies]\n\"example.com/trace\" = { path = \"../trace\" }\n",
    );
    write(&root.join("app/src/main.gos"), "fn main() {}\n");
    write(
        &root.join("app/tests/trace.gos"),
        "#[test]\nfn its_own_name() {\n    assert(true)\n}\n",
    );
    write(
        &root.join("app/tests/levels.gos"),
        "use trace\n\n#[test]\nfn reads_the_dependency() {\n    assert_eq(trace::level(), 3)\n}\n",
    );
    let out = gos_test(&root.join("app"), &[]);
    let text = report(&out);
    let _ = std::fs::remove_dir_all(&root);
    assert!(out.status.success(), "{text}");
    for name in ["its_own_name", "reads_the_dependency"] {
        assert_eq!(
            text.matches(&format!("PASS {name} ")).count(),
            1,
            "{name}: {text}"
        );
    }
}

/// `runtime::backtrace()` names the program's frames under `gos test` on
/// every tier, as it does under `gos run`.
#[test]
fn runtime_backtrace_names_the_test_s_frames() {
    let root = fresh("tests-backtrace");
    write(
        &root.join("project.toml"),
        "[project]\nid = \"example.com/bt\"\nversion = \"0.1.0\"\n\n[lib]\nname = \"bt\"\n",
    );
    write(
        &root.join("src/lib.gos"),
        "use std::{errors, runtime}\n\npub struct Failure {\n    pub trace: String\n}\n\nimpl From<errors::Error> for Failure {\n    fn from(e: errors::Error) -> Failure {\n        Failure { trace: runtime::backtrace() }\n    }\n}\n\nfn parse() -> Result<i64, errors::Error> {\n    Err(errors::new(\"bad\"))\n}\n\npub fn view() -> Result<i64, Failure> {\n    let n = parse()?\n    Ok(n)\n}\n",
    );
    write(
        &root.join("tests/bt.gos"),
        "use bt\n\n#[test]\nfn the_trace_names_the_view() {\n    match bt::view() {\n        Ok(_) => assert(false, \"no error\")\n        Err(f) => assert(f.trace.contains(\"at bt::view (lib.gos:\") && f.trace.contains(\"at bt::Failure::from (lib.gos:\"), f.trace)\n    }\n}\n",
    );
    let vm = gos_test(&root, &[]);
    let native = gos_test(&root, &["--native"]);
    let _ = std::fs::remove_dir_all(&root);
    assert!(vm.status.success(), "VM: {}", report(&vm));
    assert!(native.status.success(), "native: {}", report(&native));
}
