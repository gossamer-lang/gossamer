//! A comptime region inside a generic function.
//!
//! A region folds into the program's source text, which a generic function
//! has once for all of its instantiations. A region that folds the same for
//! every instantiation is fine; one whose result depends on the type
//! parameter has no single text to fold to and is refused at the region.

use std::path::{Path, PathBuf};
use std::process::Command;

fn gos_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_gos"))
}

fn workspace(tag: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("gos-comptime-generic-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create fixture dir");
    dir
}

fn run(dir: &Path, body: &str) -> (bool, String, String) {
    std::fs::write(dir.join("main.gos"), body).expect("write fixture");
    let out = Command::new(gos_binary())
        .current_dir(dir)
        .args(["run", "main.gos"])
        .output()
        .expect("run gos");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

const VARYING: &str = r#"struct User { id: i64, name: String }
struct Pt { x: i64 }

comptime fn names(fields: Vec<(String, String)>) -> String {
    let mut out = "\"\""
    for (n, t) in fields { out += " + \"" + n + ":" + t + ";\"" }
    out
}

fn describe<T>() -> String {
    codegen(names(typeInfo::<T>()))
}

fn main() {
    println(describe::<User>())
    println(describe::<Pt>())
}
"#;

const UNIFORM: &str = r#"struct User { id: i64, name: String }
struct Pt { x: i64 }

comptime fn banner() -> String { "\"fields of \"" }

fn describe<T>() -> String {
    let mut out = codegen(banner())
    for (n, _) in typeInfo::<T>() { out += n + " " }
    out
}

fn main() {
    println(describe::<User>())
    println(describe::<Pt>())
}
"#;

#[test]
fn a_codegen_region_that_differs_per_instantiation_is_refused() {
    let dir = workspace("varying");
    let (ok, stdout, stderr) = run(&dir, VARYING);
    assert!(
        !ok,
        "a region with two results must not run; stdout: {stdout}"
    );
    assert!(
        stdout.is_empty(),
        "nothing runs, so nothing prints: {stdout}"
    );
    assert!(
        stderr.contains("main.gos:11:5") && stderr.contains("type parameter"),
        "the error names the region and the cause: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_codegen_region_that_folds_alike_in_every_instantiation_runs() {
    let dir = workspace("uniform");
    let (ok, stdout, stderr) = run(&dir, UNIFORM);
    assert!(ok, "stderr: {stderr}");
    assert_eq!(stdout, "fields of id name \nfields of x \n");
    let _ = std::fs::remove_dir_all(&dir);
}

const TEST_MODULE_CALLER: &str = r#"use std::{encoding::json, errors}

fn decode<T>(text: String) -> Result<T, errors::Error> {
    json::decode::<T>(text)
}

fn main() {
    println("built")
}

#[cfg(test)]
mod tests {
    use std::errors

    struct Probe {
        n: i64
    }

    #[test]
    fn a_test_module_decodes_through_the_helper() -> Result<(), errors::Error> {
        let p = super::decode::<Probe>("{\"n\": 4}")?
        assert_eq(p.n, 4)
        Ok(())
    }
}
"#;

#[test]
fn a_helper_called_only_from_a_test_module_builds_with_and_without_tests() {
    let dir = workspace("test-module");
    let (ok, stdout, stderr) = run(&dir, TEST_MODULE_CALLER);
    assert!(ok, "stderr: {stderr}");
    assert_eq!(stdout, "built\n");
    let out = Command::new(gos_binary())
        .current_dir(&dir)
        .args(["test", "main.gos"])
        .output()
        .expect("run gos test");
    assert!(
        out.status.success(),
        "gos test: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
}
