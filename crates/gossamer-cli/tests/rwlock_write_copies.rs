//! `RwLock::with_write` and the `sync::Map` writes built on it change the
//! guarded map in place: no write copies the map, however large it grows.

use std::path::{Path, PathBuf};
use std::process::Command;

fn gos_bin() -> PathBuf {
    PathBuf::from(std::env::var("CARGO_BIN_EXE_gos").expect("gos binary path"))
}

/// Counting through `with_write`, replacing struct values through
/// `with_write`, and `sync::Map` updates, sets, inserts, and reads between
/// them, in a loop, as a tail value, as `let _ =`, and as the tail of an `if`
/// branch or a `match` arm (a `MutexCell` update too); then four goroutines
/// updating one `sync::Map` at once, where a writer that left the table
/// shared after giving up the lock would make the next writer copy it; then a
/// `with_write` that panics after writing, whose write is rolled back.
const PROGRAM: &str = r#"use std::{env, sync, sync::MutexCell, sync::RwLock}

struct Entry {
    name: String
    data: Vec<i64>
}

fn bump(counts: RwLock<Map<String, i64>>, key: String) -> () {
    counts.with_write(|mut items| {
        items.inc(key)
        items
    })
}

fn boom(counts: RwLock<Map<String, i64>>) -> () {
    counts.with_write(|mut items| {
        items.inc("lost")
        if items.len() > 0 {
            panic("stop")
        }
        items
    })
}

fn hammer(shared: sync::Map<i64, i64>, rounds: i64) {
    for i in 0..rounds {
        let _ = shared.update(i % 50, |v| v + 1)
    }
}

fn main() {
    let rounds = env::args().first().and_then(|v| v.to_i64()).unwrap_or(10)
    let counts: RwLock<Map<String, i64>> = RwLock::new({})
    let cache: RwLock<Map<i64, Entry>> = RwLock::new({})
    let shared: sync::Map<i64, i64> = sync::Map::new()
    for i in 0..rounds {
        bump(counts, f"tail{i % 50}")
        counts.with_write(|mut items| {
            items.inc(f"loop{i % 50}")
            items
        })
        let fresh = Entry { name: f"entry{i}", data: #[i, i + 1] }
        cache.with_write(|mut items| {
            items[i % 50] = fresh
            items
        })
        shared.set(i % 50, i)
        let _ = shared.insert(i % 50 + 100, i)
        let _ = shared.update(i % 50, |v| v + 1)
        let _ = shared.get(i % 50)
        let _ = counts.with_write(|mut items| {
            items.inc(f"let{i % 50}")
            items
        })
    }
    let cells: MutexCell<Map<i64, Entry>> = MutexCell::new({})
    for i in 0..rounds {
        let fresh = Entry { name: f"branch{i}", data: #[i] }
        if i % 2 == 0 {
            cache.with_write(|mut items| {
                items[i % 50 + 50] = fresh
                items
            })
        } else {
            match i % 3 {
                0 => cells.update(|mut items| {
                    items[i % 50] = fresh
                    items
                })
                _ => cells.update(|mut items| {
                    items[i % 50 + 50] = fresh
                    items
                })
            }
        }
    }
    let workers = (0..4).map(|_| spawn(|| hammer(shared, rounds))).collect::<Vec<_>>()
    for worker in workers {
        worker.join().expect("worker failed")
    }
    let names = cache.with_read(|items| items.len())
    let failing = spawn(|| boom(counts))
    let _ = failing.join()
    let lost = counts.with_read(|items| items.contains_key("lost"))
    let held = cells.with(|items| items.len())
    println(f"{counts.with_read(|items| items.len())} {names} {shared.len()} {held} {lost}")
}
"#;

/// What the program prints after `rounds` rounds: the sizes of the counted
/// map, the struct cache, the `sync::Map`, and the `MutexCell` map.
fn expected(rounds: u32) -> String {
    let keys = rounds.min(50);
    let mut names = std::collections::HashSet::new();
    let mut held = std::collections::HashSet::new();
    for i in 0..rounds {
        names.insert(i % 50);
        if i % 2 == 0 {
            names.insert(i % 50 + 50);
        } else if i % 3 == 0 {
            held.insert(i % 50);
        } else {
            held.insert(i % 50 + 50);
        }
    }
    format!(
        "{} {} {} {} false",
        3 * keys,
        names.len(),
        2 * keys,
        held.len()
    )
}

/// The table copies and the leak ledger at exit of one run of `binary`.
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
    assert_eq!(stdout.trim(), expected(rounds));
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

fn writes_copy_no_table(release: bool) {
    let dir = std::env::temp_dir().join(format!(
        "gos-rwlock-write-copies-{}-{release}",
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
        (0, 0),
        "a write copied a table only the lock held (10 rounds, 2000 rounds)"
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
fn rwlock_and_sync_map_writes_copy_no_table_in_a_debug_build() {
    writes_copy_no_table(false);
}

#[test]
fn rwlock_and_sync_map_writes_copy_no_table_in_a_release_build() {
    writes_copy_no_table(true);
}

#[test]
fn rwlock_and_sync_map_writes_land_on_the_vm() {
    let dir = std::env::temp_dir().join(format!("gos-rwlock-write-vm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the program's folder");
    let source = dir.join("main.gos");
    std::fs::write(&source, PROGRAM).expect("write the program");
    for rounds in [10, 2000] {
        let output = Command::new(gos_bin())
            .arg("run")
            .arg(&source)
            .arg(rounds.to_string())
            .current_dir(&dir)
            .output()
            .expect("run gos run");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "gos run failed:\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(stdout.trim(), expected(rounds), "{rounds} rounds on the VM");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
