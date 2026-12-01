//! LLVM idiom canary.
//!
//! Each fixture is a loop shape LLVM's mid-end recognises in the IR Gossamer
//! emits, and each check names the transform that recognition leaves in the
//! optimised module: a reflected CRC becomes a lookup table, a clearing loop
//! becomes `memset`, a byte reduction becomes vector adds. A newer LLVM major
//! can stop recognising a shape the lowerer emits (LLVM 23 lost the CRC table
//! until the lowerer changed its branch form), so the canary runs the release
//! mid-end of whatever `opt` the toolchain resolves (`GOS_LLVM_OPT` selects
//! another) over each fixture's unoptimised IR. A failure names the idiom
//! whose IR shape needs to change.
#![allow(missing_docs)]

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn gos_bin() -> PathBuf {
    PathBuf::from(env::var("CARGO_BIN_EXE_gos").expect("CARGO_BIN_EXE_gos"))
}

/// The `opt` a build resolves, with its LLVM major.
fn opt_tool() -> (PathBuf, Option<u32>) {
    gossamer_codegen_llvm::llvm_toolchain_status()
        .into_iter()
        .find(|status| status.tool == "opt")
        .and_then(|status| status.resolved.ok())
        .expect("the canary needs the `opt` a release build uses (set GOS_LLVM_OPT)")
}

/// The release mid-end's output for the program `source`, as textual IR.
fn optimised_ir(tag: &str, source: &str) -> String {
    let dir = env::temp_dir().join(format!("gos-idiom-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    let src = dir.join(format!("{tag}.gos"));
    std::fs::write(&src, source).expect("write source");
    let out = Command::new(gos_bin())
        .env("GOS_LLVM_DUMP", "1")
        .args(["build", "--release", "--out-dir"])
        .arg(&dir)
        .arg(&src)
        .output()
        .expect("spawn gos build");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "gos build --release failed for {tag}: {stderr}"
    );
    let unit = stderr
        .lines()
        .find_map(|line| line.trim_start().strip_prefix("llvm backend: IR at "))
        .map_or_else(
            || panic!("no `llvm backend: IR at` line for {tag}: {stderr}"),
            |path| PathBuf::from(path.trim()),
        );
    let ir_dir = unit.parent().expect("IR file has a directory");
    let (opt, _) = opt_tool();
    let mut text = String::new();
    for input in unoptimised_units(ir_dir) {
        let mut cmd = Command::new(&opt);
        cmd.arg("-passes=default<O3>");
        if env::consts::ARCH == "x86_64" {
            cmd.args(["-mcpu=x86-64-v3", "-mattr=+prefer-256-bit"]);
        }
        let optimised = cmd
            .arg("-S")
            .arg(&input)
            .arg("-o")
            .arg("-")
            .output()
            .expect("spawn opt");
        assert!(
            optimised.status.success(),
            "opt failed on {}: {}",
            input.display(),
            String::from_utf8_lossy(&optimised.stderr)
        );
        text.push_str(&String::from_utf8_lossy(&optimised.stdout));
    }
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(ir_dir.parent().unwrap_or(ir_dir));
    text
}

/// Every IR file a build rendered: its chunks when it partitioned, else the
/// single unit.
fn unoptimised_units(dir: &Path) -> Vec<PathBuf> {
    let mut chunks: Vec<PathBuf> = std::fs::read_dir(dir)
        .expect("read IR dir")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().is_some_and(|ext| ext == "ll")
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("chunk"))
        })
        .collect();
    chunks.sort();
    if chunks.is_empty() {
        chunks.push(dir.join("unit.ll"));
    }
    chunks
}

/// Whether `ir` holds a vector of `elem` lanes, any width.
fn has_vector_of(ir: &str, elem: &str) -> bool {
    let needle = format!(" x {elem}>");
    ir.match_indices(&needle).any(|(at, _)| {
        let lanes = ir[..at].rsplit('<').next().unwrap_or("");
        lanes.parse::<u32>().is_ok_and(|n| n >= 4)
    })
}

fn llvm_label() -> String {
    let (opt, major) = opt_tool();
    format!(
        "{} (LLVM {})",
        opt.display(),
        major.map_or("?".into(), |m| m.to_string())
    )
}

#[test]
fn a_reflected_crc_loop_becomes_a_lookup_table() {
    let ir = optimised_ir(
        "crc",
        r#"fn crc32(data: Vec<u8>) -> u32 {
    let mut crc: u32 = 0xFFFFFFFF
    for b in data {
        crc = crc ^ b as u32
        for _ in 0..8 {
            if crc & 1 != 0 { crc = (crc >> 1) ^ 0xEDB88320 } else { crc = crc >> 1 }
        }
    }
    crc ^ 0xFFFFFFFF
}

fn main() {
    println(crc32("hello world".as_bytes()))
}
"#,
    );
    assert!(
        ir.contains("@.crctable"),
        "{}: the reflected CRC loop kept its bit loop; no `@.crctable` in the optimised IR",
        llvm_label()
    );
}

#[test]
fn a_clearing_loop_becomes_memset() {
    let ir = optimised_ir(
        "fill",
        r"fn fill(xs: &mut Vec<i64>) {
    for i in 0..xs.len() { xs[i] = 0 }
}

fn main() {
    let mut zs: Vec<i64> = #[1; 64]
    fill(&mut zs)
    println(zs[3])
}
",
    );
    assert!(
        ir.contains("llvm.memset"),
        "{}: the clearing loop was not turned into `llvm.memset`",
        llvm_label()
    );
}

#[test]
fn a_wrapping_byte_sum_vectorises() {
    let ir = optimised_ir(
        "sum8",
        r#"fn sum8(xs: Vec<u8>) -> u8 {
    let mut t: u8 = 0
    for x in xs { t +%= x }
    t
}

fn main() {
    println(sum8("hello world".as_bytes()))
}
"#,
    );
    assert!(
        has_vector_of(&ir, "i8"),
        "{}: the wrapping `u8` sum was not vectorised (no `<N x i8>`)",
        llvm_label()
    );
}
