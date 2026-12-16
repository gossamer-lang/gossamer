//! `gos check` on programs using `sync::Map<K, V>`: its methods are typed by
//! its key and value types, an annotation names it in full, and a program
//! that prints the map itself is told the map has no text.

use std::path::PathBuf;
use std::process::Command;

/// The diagnostics `gos check` prints for `body` inside `fn main`, after
/// `use std::sync`.
fn check(name: &str, items: &str, body: &str) -> String {
    let dir =
        std::env::temp_dir().join(format!("gos-sync-map-checks-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the program's folder");
    let source = dir.join("main.gos");
    std::fs::write(
        &source,
        format!("use std::sync\n\n{items}\nfn main() {{\n{body}\n}}\n"),
    )
    .expect("write the program");
    let output = Command::new(PathBuf::from(env!("CARGO_BIN_EXE_gos")))
        .arg("check")
        .arg(&source)
        .output()
        .expect("run gos check");
    let _ = std::fs::remove_dir_all(&dir);
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn a_sync_map_answers_its_value_type() {
    let out = check(
        "value",
        "",
        "    let m = sync::Map::new()\n    let _ = m.insert(\"a\", \"b\")\n    let n: i64 = m.get(\"a\")\n    println(n)",
    );
    assert!(
        out.contains("error[GT0001]") && out.contains("found `Option<String>`"),
        "{out}"
    );
}

#[test]
fn a_typed_sync_map_checks_its_key_type() {
    let out = check(
        "key",
        "",
        "    let m: sync::Map<i64, String> = sync::Map::new()\n    let _ = m.insert(\"one\", \"x\")",
    );
    assert!(out.contains("error[GT0001]"), "{out}");
}

#[test]
fn a_sync_map_annotation_names_its_full_type() {
    let out = check(
        "annotation",
        "fn f(m: sync::Map) {\n    let e: bool = m\n}\n",
        "",
    );
    assert!(out.contains("found `sync::Map<String, String>`"), "{out}");
}

#[test]
fn printing_a_sync_map_names_the_map() {
    let out = check("print", "", "    println(\"{}\", sync::Map::new())");
    assert!(
        out.contains("error[GT0062]") && out.contains("`sync::Map` is a runtime handle"),
        "{out}"
    );
}

#[test]
fn an_imported_sync_map_keeps_the_bare_map_for_the_builtin() {
    let out = check(
        "imported",
        "use std::sync::Map as Registry\n\nfn fill(m: Registry) {\n    let _ = m.insert(\"k\", \"v\")\n}\n",
        "    let m = Registry::new()\n    fill(m)\n    let plain = { \"a\": 1 }\n    println(f\"{m.len()} {plain}\")",
    );
    assert!(out.contains("check: ok"), "{out}");
}
