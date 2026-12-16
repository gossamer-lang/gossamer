//! A `MutexCell::update` whose result is not used never copies the map,
//! however large the map grows.

use std::path::{Path, PathBuf};
use std::process::Command;

fn gos_bin() -> PathBuf {
    PathBuf::from(std::env::var("CARGO_BIN_EXE_gos").expect("gos binary path"))
}

/// Updates whose result is not used: as the last line of a `for` body, as a
/// statement with more after it, as `let _ =` in a `while` body, and
/// straight-line updates with a `with` between them. The snapshot taken at the
/// end still uses the cell's map, so the update after it copies once. Nothing
/// else copies.
const PROGRAM: &str = r#"use std::{env, sync::MutexCell}

fn main() {
    let rounds = env::args().first().and_then(|v| v.to_i64()).unwrap_or(10)
    let counts: MutexCell<Map<String, i64>> = MutexCell::new({})
    for i in 0..rounds {
        counts.update(|mut items| {
            items.inc(f"tail{i % 50}")
            items
        })
    }
    let mut seen = 0
    for i in 0..rounds {
        counts.update(|mut items| {
            items.inc(f"statement{i % 50}")
            items
        })
        seen += 1
    }
    let mut i = 0
    while i < rounds {
        let _ = counts.update(|mut items| {
            items.inc(f"ignored{i % 50}")
            items
        })
        i += 1
    }
    counts.update(|mut items| {
        items.inc("first")
        items
    })
    let size = counts.with(|items| items.len())
    counts.update(|mut items| {
        items.inc("second")
        items
    })
    let snapshot = counts.with(|items| items)
    counts.update(|mut items| {
        items.inc("after")
        items
    })
    println(f"{size} {snapshot.len()} {counts.with(|items| items.len())} {seen}")
}
"#;

/// The table copies and the live maps at exit of one run of `binary`.
fn run(binary: &Path, rounds: u32) -> (u64, String) {
    let output = Command::new(binary)
        .arg(rounds.to_string())
        .env("GOS_MAP_ALLOC_STATS", "1")
        .env("GOS_LEAK_LEDGER", "1")
        .output()
        .expect("run the program");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "the program failed:\n{stdout}\n{stderr}"
    );
    let keys = 3 * rounds.min(50);
    assert_eq!(
        stdout.trim(),
        format!("{} {} {} {rounds}", keys + 1, keys + 2, keys + 3)
    );
    let copies = stderr
        .lines()
        .find_map(|line| line.strip_prefix("MAP TABLE STATS: copies="))
        .and_then(|count| count.trim().parse().ok())
        .unwrap_or_else(|| panic!("no table stats in:\n{stderr}"));
    let ledger = stderr
        .lines()
        .find(|line| line.starts_with("LEAK LEDGER"))
        .unwrap_or_else(|| panic!("no leak ledger in:\n{stderr}"))
        .to_string();
    (copies, ledger)
}

fn copies_stay_flat(release: bool) {
    let dir = std::env::temp_dir().join(format!(
        "gos-mutex-cell-update-copies-{}-{release}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the program's folder");
    let source = dir.join("main.gos");
    std::fs::write(&source, PROGRAM).expect("write the program");
    let out = dir.join("out");
    let mut build = Command::new(gos_bin());
    build.arg("build").arg("--out-dir").arg(&out);
    if release {
        build.arg("--release");
    }
    let status = build
        .arg(&source)
        .current_dir(&dir)
        .output()
        .expect("run gos build");
    assert!(
        status.status.success(),
        "gos build failed:\n{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let binary = out.join("main");
    let (few, few_ledger) = run(&binary, 10);
    let (many, many_ledger) = run(&binary, 2000);
    assert_eq!(
        (few, many),
        (1, 1),
        "an update copied a table only the cell held (10 rounds, 2000 rounds)"
    );
    for ledger in [few_ledger, many_ledger] {
        assert!(
            ledger.contains(" map=0 "),
            "a map was left at exit: {ledger}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unread_update_answer_copies_no_table_in_a_debug_build() {
    copies_stay_flat(false);
}

#[test]
fn an_unread_update_answer_copies_no_table_in_a_release_build() {
    copies_stay_flat(true);
}
