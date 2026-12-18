//! `env::project_dir()` and project-wide comptime confinement.
//!
//! A comptime read is confined to the source doing the reading's
//! directory by default, which makes an asset beside the manifest
//! unreachable from a module. With the project root in force, a module
//! anywhere in the project reaches it through the metadata, a path that
//! escapes the project is still refused, and a vendored dependency is
//! confined to its own project rather than the consumer that vendored it.

use std::path::{Path, PathBuf};
use std::process::Command;

fn gos_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_gos"))
}

struct Ran {
    ok: bool,
    stdout: String,
    output: String,
}

fn run(dir: &Path, args: &[&str]) -> Ran {
    let out = Command::new(gos_binary())
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run gos");
    Ran {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        output: format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    }
}

fn check(dir: &Path, file: &str) -> Ran {
    run(dir, &["check", file])
}

fn workspace(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gos-comptime-project-dir-{tag}"));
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
    comptime { fs::read_to_string(env::project_dir().unwrap() + "/public/logo.txt").unwrap() }
}
"#,
    );
    // Both spellings of the entry: the manifest dir is relative when the
    // entry is, and origins are absolute.
    for entry in ["src/main.gos", "src/../src/main.gos"] {
        let checked = check(&dir, entry);
        assert!(checked.ok, "check failed for {entry}:\n{}", checked.output);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_folded_value_is_the_manifest_directory() {
    let dir = workspace("value");
    write(&dir, "project.toml", MANIFEST);
    write(
        &dir,
        "src/main.gos",
        "use std::env\nfn main() { println(\"{}\", comptime { env::project_dir().unwrap() }) }\n",
    );
    let ran = run(&dir, &["run", "src/main.gos"]);
    assert!(ran.ok, "run failed:\n{}", ran.output);
    let answered = std::fs::canonicalize(ran.stdout.trim()).expect("canonical answer");
    let expected = std::fs::canonicalize(&dir).expect("canonical project dir");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        answered, expected,
        "project_dir must be the manifest's directory"
    );
}

#[test]
fn a_read_outside_the_project_is_still_denied() {
    let dir = workspace("escape");
    let outside = dir.with_file_name("gos-comptime-project-dir-escape-outside.txt");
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
    comptime { fs::read_to_string(env::project_dir().unwrap() + "/../gos-comptime-project-dir-escape-outside.txt").unwrap() }
}
"#,
    );
    let checked = check(&dir, "src/main.gos");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_file(&outside);
    assert!(
        !checked.ok,
        "escaping the project must be refused:\n{}",
        checked.output
    );
    assert!(
        checked.output.contains("GX0010"),
        "expected a confinement denial, got:\n{}",
        checked.output
    );
}

/// A dependency vendored inside the consumer's tree, with its own
/// manifest, reading `path` at comptime.
fn write_vendored_dependency(dir: &Path, dep_read: &str) {
    write(
        dir,
        "project.toml",
        "[project]\nid = \"example.com/consumer\"\nversion = \"0.1.0\"\n\n\
         [dependencies]\n\"example.com/dep\" = { path = \"vendor/dep\" }\n",
    );
    write(
        dir,
        "vendor/dep/project.toml",
        "[project]\nid = \"example.com/dep\"\nversion = \"0.1.0\"\n\n[lib]\nname = \"dep\"\n",
    );
    write(dir, "vendor/dep/data.txt", "dep-data");
    write(dir, "secret.txt", "consumer-secret");
    write(
        dir,
        "vendor/dep/src/lib.gos",
        &format!(
            r#"use {{std::env, std::fs}}

pub fn read() -> String {{
    comptime {{ fs::read_to_string(env::project_dir().unwrap() + "{dep_read}").unwrap() }}
}}
"#
        ),
    );
    write(
        dir,
        "src/main.gos",
        "use dep\nfn main() { println(\"{}\", dep::read()) }\n",
    );
}

#[test]
fn a_vendored_dependency_reads_its_own_project() {
    let dir = workspace("vendor-own");
    write_vendored_dependency(&dir, "/data.txt");
    let checked = check(&dir, "src/main.gos");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        checked.ok,
        "the dependency must read its own file:\n{}",
        checked.output
    );
}

#[test]
fn a_vendored_dependency_cannot_read_the_consumer() {
    let dir = workspace("vendor-consumer");
    write_vendored_dependency(&dir, "/../../secret.txt");
    let checked = check(&dir, "src/main.gos");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        !checked.ok,
        "a dependency must not read the consumer's package:\n{}",
        checked.output
    );
    assert!(
        checked.output.contains("GX0010"),
        "expected a confinement denial, got:\n{}",
        checked.output
    );
}
