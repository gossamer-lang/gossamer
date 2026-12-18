//! `env::package_root()` and package-wide comptime confinement.
//!
//! A comptime read is confined to the source doing the reading's
//! directory by default, which makes an asset beside the manifest
//! unreachable from a module. With the package root in force, a module
//! anywhere in the package reaches `public/` through the metadata, and
//! a path that escapes the package is still refused.

use std::path::{Path, PathBuf};
use std::process::Command;

fn gos_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_gos"))
}

struct Checked {
    ok: bool,
    output: String,
}

fn check(dir: &Path, file: &str) -> Checked {
    let out = Command::new(gos_binary())
        .current_dir(dir)
        .arg("check")
        .arg(file)
        .output()
        .expect("run gos check");
    Checked {
        ok: out.status.success(),
        output: format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    }
}

fn workspace(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gos-comptime-package-root-{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create fixture dir");
    dir
}

fn write(dir: &Path, name: &str, body: &str) {
    let path = dir.join(name);
    std::fs::create_dir_all(path.parent().expect("fixture path has a parent"))
        .expect("create fixture parent");
    std::fs::write(path, body).expect("write fixture");
}

const MANIFEST: &str = "[project]\nid = \"example.com/root\"\nversion = \"0.1.0\"\n";

#[test]
fn a_module_reads_an_asset_beside_the_manifest() {
    let dir = workspace("read");
    write(&dir, "project.toml", MANIFEST);
    write(&dir, "public/logo.txt", "DIG");
    write(
        &dir,
        "src/main.gos",
        "fn main() { println(\"{}\", widgets::logo()) }\n",
    );
    write(
        &dir,
        "src/widgets.gos",
        r#"use {std::env, std::fs}

pub fn logo() -> String {
    comptime { fs::read_to_string(env::package_root() + "/public/logo.txt").unwrap() }
}
"#,
    );
    let checked = check(&dir, "src/main.gos");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(checked.ok, "check failed:\n{}", checked.output);
}

#[test]
fn a_read_outside_the_package_is_still_denied() {
    let dir = workspace("escape");
    let outside = dir.with_file_name("gos-comptime-package-root-escape-outside.txt");
    std::fs::write(&outside, "outside").expect("write outside file");
    write(&dir, "project.toml", MANIFEST);
    write(
        &dir,
        "src/main.gos",
        "fn main() { println(\"{}\", probe::peek()) }\n",
    );
    write(
        &dir,
        "src/probe.gos",
        r#"use {std::env, std::fs}

pub fn peek() -> String {
    comptime { fs::read_to_string(env::package_root() + "/../gos-comptime-package-root-escape-outside.txt").unwrap() }
}
"#,
    );
    let checked = check(&dir, "src/main.gos");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_file(&outside);
    assert!(
        !checked.ok,
        "escaping the package must be refused:\n{}",
        checked.output
    );
    assert!(
        checked.output.contains("GX0010"),
        "expected a confinement denial, got:\n{}",
        checked.output
    );
}
