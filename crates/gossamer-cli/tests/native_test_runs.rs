//! `gos test --native` runs a package's tests from native executables and
//! reports them as the VM run does: the same tests pass and fail, for the
//! same reasons, with the same tally.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn gos_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_gos"))
}

fn package(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gos-native-tests-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (file, text) in [
        (
            "project.toml",
            "[project]\nid = \"example.com/suite\"\nversion = \"0.1.0\"\n\n[lib]\nname = \"suite\"\n\n\
             [[bin]]\nname = \"tool\"\n",
        ),
        (
            "src/lib.gos",
            "pub mod shapes\n\n\
             // Doubles `n`.\n//\n// ```\n// assert_eq(double(4), 8)\n// ```\n\
             pub fn double(n: i64) -> i64 { n * 2 }\n\n\
             // A fence whose check fails.\n//\n// ```\n// assert_eq(double(1), 3)\n// ```\n\
             pub fn one() -> i64 { 1 }\n\n\
             // A fence that does not check.\n//\n// ```\n// let x: i64 = \"text\"\n// ```\n\
             pub fn two() -> i64 { 2 }\n\n\
             #[cfg(test)]\nmod tests {\n    use std::{errors, process, testing, time}\n\n    \
             #[test]\n    fn doubles() { assert_eq(super::double(2), 4) }\n\n    \
             #[test]\n    fn panics() {\n        println(\"about to panic\")\n        panic(\"kaput\")\n    }\n\n    \
             #[test]\n    fn answers_err() -> Result<(), errors::Error> { Err(errors::new(\"bad\")) }\n\n    \
             #[test]\n    fn answers_ok() -> Result<(), errors::Error> { Ok(()) }\n\n    \
             #[test]\n    fn asserts_nothing() { println(\"only prints\") }\n\n    \
             #[test]\n    fn records_a_failed_check() {\n        let _ = testing::check(false, \"left wrong\")\n        assert(true)\n    }\n\n    \
             #[test]\n    #[test_case(2, 4)]\n    #[test_case(3, 9)]\n    fn squares(n: i64, want: i64) { assert_eq(n * n, want) }\n\n    \
             #[test]\n    fn aborts() { process::abort() }\n\n    \
             #[test]\n    #[timeout(\"300ms\")]\n    fn overruns() {\n        time::sleep(time::Duration::from_secs(30))\n        assert(true)\n    }\n\n    \
             #[test]\n    fn runs_after_the_others() { assert(true) }\n}\n",
        ),
        (
            "src/shapes.gos",
            "pub fn sides(name: String) -> i64 {\n    if name == \"square\" { 4 } else { 0 }\n}\n\n\
             #[cfg(test)]\nmod tests {\n    #[test]\n    fn a_square_has_four_sides() { assert_eq(super::sides(\"square\"), 4) }\n}\n",
        ),
        (
            "src/bin/tool.gos",
            "use suite\n\nfn main() {\n    println(f\"tool {suite::double(21)}\")\n}\n\n\
             fn twice() {\n    main()\n    main()\n}\n\n\
             #[cfg(test)]\nmod tests {\n    #[test]\n    fn main_still_runs() {\n        super::twice()\n        assert(true)\n    }\n}\n",
        ),
    ] {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().expect("a file has a folder"))
            .expect("create folder");
        std::fs::write(path, text).expect("write fixture");
    }
    dir
}

fn gos(dir: &Path, args: &[&str]) -> Output {
    Command::new(gos_binary())
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run gos")
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Each reported test as `PASS name` or `FAIL name`, sorted.
fn outcomes(report: &str) -> Vec<String> {
    let mut found: Vec<String> = report
        .lines()
        .filter_map(|line| {
            let line = line.trim_start();
            let (verdict, rest) = line.split_once(' ')?;
            if verdict != "PASS" && verdict != "FAIL" {
                return None;
            }
            let name = match rest.strip_prefix("doc-test ") {
                Some(doc) => format!(
                    "doc-test {}",
                    doc.split([' ', ':']).take(2).collect::<Vec<_>>().join(":")
                ),
                None => rest.split([' ', ':']).next()?.to_string(),
            };
            Some(format!("{verdict} {name}"))
        })
        .collect();
    found.sort();
    found
}

fn summary(report: &str) -> String {
    report
        .lines()
        .find(|line| line.starts_with("test: "))
        .unwrap_or_default()
        .to_string()
}

#[test]
fn native_runs_pass_and_fail_the_tests_the_vm_run_does() {
    let dir = package("parity");
    let vm = gos(&dir, &["test"]);
    let native = gos(&dir, &["test", "--native"]);
    let (vm, native) = (text(&vm), text(&native));
    assert_eq!(
        outcomes(&native),
        outcomes(&vm),
        "vm:\n{vm}\nnative:\n{native}"
    );
    assert_eq!(
        summary(&native),
        summary(&vm),
        "vm:\n{vm}\nnative:\n{native}"
    );
    assert!(
        summary(&native).starts_with("test: 8 passed, 8 failed, "),
        "{native}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_native_failure_says_why_as_the_vm_run_does() {
    let dir = package("reasons");
    let out = gos(&dir, &["test", "--native"]);
    assert!(!out.status.success());
    let report = text(&out);
    for expected in [
        "FAIL panics: panic: kaput",
        "about to panic",
        "FAIL answers_err: returned Err: bad",
        "FAIL asserts_nothing: made no assertions",
        "FAIL records_a_failed_check: 1 assertion(s) failed - check: left wrong",
        "FAIL aborts: the test program ended during the test",
        "FAIL overruns: timeout after 300ms",
        "PASS runs_after_the_others",
        "PASS main_still_runs",
        "tool 42\ntool 42",
        "PASS a_square_has_four_sides",
        "(compile)",
    ] {
        assert!(
            report.contains(expected),
            "missing {expected:?} in:\n{report}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fail_fast_stops_a_native_run_at_its_first_failure() {
    let dir = package("fail-fast");
    let out = gos(
        &dir,
        &[
            "test",
            "--native",
            "--fail-fast",
            "--run",
            "doubles|panics|squares",
        ],
    );
    let report = text(&out);
    assert!(report.contains("PASS doubles"), "{report}");
    assert!(report.contains("FAIL panics"), "{report}");
    assert!(!report.contains("squares"), "{report}");
    let _ = std::fs::remove_dir_all(&dir);
}
