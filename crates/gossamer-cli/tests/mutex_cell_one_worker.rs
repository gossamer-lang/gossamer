//! A goroutine that parks inside a `MutexCell` update (a sleep, I/O, a
//! channel) lets the other goroutines on its worker run: a second updater
//! parks on the cell instead of blocking the thread the holder needs to
//! resume on. With one worker, twelve goroutines that each sleep inside an
//! update all finish on the bytecode VM, the JIT, and a native build.

#![allow(missing_docs)]

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use wait_timeout::ChildExt;

/// How long a run may take before it counts as stuck on the cell. The
/// program itself finishes in well under a second once its waiters park.
const LIVENESS_BOUND: Duration = Duration::from_mins(1);

const PROGRAM: &str = "use std::{errors, time}
use std::sync::MutexCell

struct Folders {
    open: i64
    names: Vec<String>
}

fn open_one(cell: MutexCell<Folders>, count: MutexCell<i64>, i: i64) -> Result<(), errors::Error> {
    cell.update(|mut f| {
        time::sleep(time::Duration::from_millis(2))
        f.open += 1
        f.names.push(f\"f{i}\")
        f
    })
    count.update(|n| {
        time::sleep(time::Duration::from_millis(1))
        n + 1
    })
    Ok(())
}

fn main() {
    let cell = MutexCell::new(Folders { open: 0, names: #[] })
    let count = MutexCell::new(0)
    let done = cohort {
        for i in 0..12 {
            spawn(|| open_one(cell, count, i))
        }
    }
    if done.is_err() { println(\"cohort failed\") }
    let f = cell.get()
    println(f\"{f.open} {f.names.len()} {count.get()}\")
}
";

fn gos() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_gos"))
}

/// Writes the program into a scratch directory of its own for `tier`.
fn program_file(tier: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gos-cell-park-{tier}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let file = dir.join("main.gos");
    std::fs::write(&file, PROGRAM).expect("write program");
    file
}

/// Runs `command` on one worker, failing the test if it does not finish.
fn run_on_one_worker(mut command: Command, tier: &str) -> Output {
    let mut child = command
        .env("GOSSAMER_MAX_PROCS", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start program");
    let finished = child
        .wait_timeout(LIVENESS_BOUND)
        .expect("wait for program")
        .is_some();
    if !finished {
        let _ = child.kill();
        let _ = child.wait();
        panic!("{tier}: a goroutine waiting on the cell held the only worker");
    }
    child.wait_with_output().expect("collect output")
}

fn assert_all_updated(tier: &str, args: &[&str], env: &[(&str, &str)]) {
    let file = program_file(tier);
    let mut command = Command::new(gos());
    command
        .arg("run")
        .args(args)
        .arg(&file)
        .envs(env.iter().copied());
    let output = run_on_one_worker(command, tier);
    if let Some(dir) = file.parent() {
        let _ = std::fs::remove_dir_all(dir);
    }
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "12 12 12",
        "{tier}: stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn cell_updaters_that_park_outnumbering_workers_finish_on_the_vm() {
    assert_all_updated("vm", &["--no-jit"], &[]);
}

#[test]
fn cell_updaters_that_park_outnumbering_workers_finish_under_the_jit() {
    assert_all_updated("jit", &[], &[("GOSSAMER_JIT_PROMOTE_ALL", "1")]);
}

#[test]
fn cell_updaters_that_park_outnumbering_workers_finish_in_a_native_build() {
    assert_all_updated("native", &["--native"], &[]);
}
