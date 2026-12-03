//! Goroutines meeting at a `sync::Barrier` park while they wait, so more
//! participants than scheduler workers still meet: with one worker, four
//! goroutines pass a two-party barrier on the bytecode VM, the JIT, and a
//! native build.

#![allow(missing_docs)]

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use wait_timeout::ChildExt;

/// How long a run may take before it counts as stuck at the barrier. The
/// program itself finishes in milliseconds once its waiters park.
const LIVENESS_BOUND: Duration = Duration::from_mins(1);

const PROGRAM: &str = "use std::sync

fn main() {
    let b = sync::Barrier::new(2)
    let _ = cohort {
        for i in 0..4 {
            spawn(|| { b.wait() })
        }
    }
    println(\"met\")
}
";

fn gos() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_gos"))
}

/// Writes the program into a scratch directory of its own for `tier`.
fn program_file(tier: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gos-barrier-{tier}-{}", std::process::id()));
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
        panic!("{tier}: a barrier waiter held the only worker");
    }
    child.wait_with_output().expect("collect output")
}

fn assert_met(tier: &str, args: &[&str], env: &[(&str, &str)]) {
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
        "met",
        "{tier}: stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn barrier_waiters_outnumbering_workers_meet_on_the_vm() {
    assert_met("vm", &["--no-jit"], &[]);
}

#[test]
fn barrier_waiters_outnumbering_workers_meet_under_the_jit() {
    assert_met("jit", &[], &[("GOSSAMER_JIT_PROMOTE_ALL", "1")]);
}

#[test]
fn barrier_waiters_outnumbering_workers_meet_in_a_native_build() {
    assert_met("native", &["--native"], &[]);
}
