//! The thread that returns freed memory after the allocator's purge delay
//! starts only once a program frees a large block. A program that frees none
//! stays on one thread, so the C libraries it calls keep the single-threaded
//! fast paths of their locks.

#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::Command;

fn gos_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_gos"))
}

/// Reports the thread count, which counts a thread from its creation, and
/// whether a thread named for the purger exists.
const REPORT: &str = r#"
fn threads() -> String {
    let status = fs::read_to_string("/proc/self/status").unwrap_or("")
    for line in status.lines() {
        if line.starts_with("Threads:") {
            return line.trim_start_matches("Threads:").trim()
        }
    }
    "?"
}

fn purger() -> bool {
    let Ok(tasks) = fs::read_dir("/proc/self/task") else { return false }
    for task in tasks {
        let name = fs::read_to_string(f"{task.path}/comm").unwrap_or("")
        if name.trim() == "gos-purge" {
            return true
        }
    }
    false
}
"#;

/// Frees no large block.
const QUIET: &str = r#"
use std::fs

fn main() {
    let mut total = 0
    for i in 0..1000 {
        let s = f"small string {i}"
        total += s.byte_len()
    }
    println(f"total {total} threads {threads()} purger {purger()}")
}
"#;

/// Builds and frees, three times over, a string body large enough to be
/// mapped.
const LARGE: &str = r#"
use std::fs

fn build() -> i64 {
    let mut s = String::new()
    for _ in 0..65536 {
        s += "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde\n"
    }
    s.byte_len()
}

fn main() {
    let before = threads().to_i64().unwrap_or(0)
    let mut n = 0
    for _ in 0..3 {
        n += build()
    }
    let after = threads().to_i64().unwrap_or(0)
    println(f"built {n} started a thread {after > before}")
}
"#;

fn write_program(dir: &Path, name: &str, body: &str) -> PathBuf {
    std::fs::create_dir_all(dir).expect("create the test folder");
    let source = dir.join(format!("{name}.gos"));
    std::fs::write(&source, format!("{body}\n{REPORT}")).expect("write the program");
    source
}

fn stdout_of(output: std::process::Output, what: &str) -> String {
    assert!(
        output.status.success(),
        "{what} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn run(source: &Path, args: &[&str]) -> String {
    let output = Command::new(gos_bin())
        .arg("run")
        .args(args)
        .arg(source)
        .output()
        .expect("spawn gos run");
    stdout_of(output, &format!("gos run {args:?}"))
}

fn build_and_run(source: &Path, release: bool) -> String {
    let mut build = Command::new(gos_bin());
    build.arg("build");
    if release {
        build.arg("--release");
    }
    let output = build.arg(source).output().expect("spawn gos build");
    stdout_of(output, &format!("gos build (release={release})"));
    let profile = if release { "release" } else { "debug" };
    let stem = source.file_stem().expect("a file name");
    let bin = source
        .parent()
        .expect("a folder")
        .join("target")
        .join(profile)
        .join(stem);
    let output = Command::new(&bin).output().expect("run the built program");
    stdout_of(output, &bin.display().to_string())
}

fn scratch(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("gos-purge-{name}-{}", std::process::id()))
}

#[test]
fn a_compiled_program_that_frees_no_large_block_runs_one_thread() {
    let dir = scratch("quiet");
    let source = write_program(&dir, "quiet", QUIET);
    for release in [false, true] {
        assert_eq!(
            build_and_run(&source, release),
            "total 15890 threads 1 purger false",
            "release={release}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_vm_starts_no_purger_for_a_program_that_frees_no_large_block() {
    let dir = scratch("quiet-vm");
    let source = write_program(&dir, "quiet", QUIET);
    for args in [&["--no-jit"][..], &[][..]] {
        let out = run(&source, args);
        assert!(out.ends_with("purger false"), "{args:?}: {out}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn freeing_a_large_string_starts_the_purger_on_every_tier() {
    let dir = scratch("large");
    let source = write_program(&dir, "large", LARGE);
    let expected = "built 12582912 started a thread true";
    assert_eq!(run(&source, &["--no-jit"]), expected, "vm");
    assert_eq!(run(&source, &[]), expected, "vm + jit");
    for release in [false, true] {
        assert_eq!(
            build_and_run(&source, release),
            expected,
            "release={release}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
