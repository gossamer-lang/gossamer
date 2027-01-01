//! Machine code a release build emits for checked arithmetic in a function
//! that owns a list: each check raises its own panic, so the path that never
//! panics loads nothing for a panic shared with the other checks.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]
#![allow(missing_docs)]

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const PROGRAM: &str = r"use std::env

fn main() {
    let n = env::args().len() as i64
    let mut out: Vec<i64> = #[]
    let mut acc = 1
    for v in [n, n + 1, n + 2, n + 3] {
        acc = acc - v
        acc = acc * (n + 1)
        acc = acc + 3
        out.push(acc)
    }
    println(out)
}
";

fn build_release(dir: &Path) -> PathBuf {
    fs::create_dir_all(dir).expect("create fixture directory");
    let source = dir.join("checked_sums.gos");
    fs::write(&source, PROGRAM).expect("write fixture");
    let output = Command::new(env!("CARGO_BIN_EXE_gos"))
        .args(["build", "--release", "--out-dir"])
        .arg(dir)
        .arg(&source)
        .output()
        .expect("run gos build --release");
    assert!(
        output.status.success(),
        "release build failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    dir.join("checked_sums")
}

/// The disassembled instructions of `symbol`, one per line.
fn disassembly_of(binary: &Path, symbol: &str) -> Vec<String> {
    let output = Command::new("objdump")
        .args(["-d", "--no-show-raw-insn"])
        .arg(binary)
        .output()
        .expect("run objdump");
    assert!(output.status.success(), "objdump failed");
    let text = String::from_utf8_lossy(&output.stdout);
    let header = format!("<{symbol}>:");
    text.lines()
        .skip_while(|line| !line.ends_with(&header))
        .skip(1)
        .take_while(|line| !line.trim().is_empty())
        .map(str::to_string)
        .collect()
}

#[test]
fn each_checked_operation_raises_a_panic_of_its_own() {
    let dir = env::temp_dir().join(format!("gos-panic-calls-codegen-{}", std::process::id()));
    let binary = build_release(&dir);
    let run = Command::new(&binary).output().expect("run the fixture");
    assert!(run.status.success(), "fixture failed");
    assert_eq!(String::from_utf8_lossy(&run.stdout), "#[4, 6, 7, 7]\n");
    let main = disassembly_of(&binary, "gos_main");
    let _ = fs::remove_dir_all(&dir);
    assert!(!main.is_empty(), "gos_main was not found");
    let panics = main
        .iter()
        .filter(|line| line.contains("call") && line.contains("<gos_rt_panic_check>"))
        .count();
    assert!(
        panics >= 3,
        "the subtraction, the multiplication and the addition each call the panic: {panics} calls\n{}",
        main.join("\n")
    );
}
